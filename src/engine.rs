//! The store. What the lists, charts and issues need of every run held is in memory behind one lock. The spans themselves
//! are there only for the runs that reported last, as many as the memory allowed for them holds; those of older runs are
//! read back from the log when someone asks for them.

use crate::detect::{detect, Finding, Limits, DETECTORS};
use crate::model::{Call, Kind, Span, Summary};
use crate::pricing::{Price, Prices};
use crate::keys::{digest, generate, hex, same, sha256, ADMIN_PREFIX, PREFIX};
use crate::alerts::{self, Delivery, Outbox};
use crate::settings::{changes, key_name, person_name, write_atomically, Alerts, Audit, Entry, Retention, SavedKey, Settings, MOST_KEYS};
use crate::shelf::{hands, share_out, Place, Shelf};
use crate::wal::{Replay, Wal};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::broadcast;

/// One run as it is held.
pub struct Trace {
    /// In start order. `None` for a run whose spans are only in the log.
    pub spans: Option<Arc<Vec<Span>>>,
    pub summary: Summary,
    pub findings: Vec<Finding>,
    /// Whether the span everything else hangs from has arrived.
    pub rooted: bool,
    /// Whether any model call, tool call or retrieval was recorded, which is what runs are compared by.
    pub stepped: bool,
    /// Where in the log the spans are, in the order they arrived.
    places: Vec<Place>,
    /// About how many bytes the spans take up.
    weight: usize,
    /// Another one each time the run changes, and higher than any before it.
    version: u64,
}

impl Trace {
    /// Prices and judges a run. `spans` must be in start order and not empty.
    fn judge(mut spans: Vec<Span>, places: Vec<Place>, prices: &Prices, limits: &Limits) -> Self {
        let (findings, summary) = evaluate(&mut spans, prices, limits);
        Self {
            rooted: spans.iter().any(|span| span.parent_id.is_none()),
            stepped: spans.iter().any(|span| matches!(span.kind, Kind::Llm | Kind::Tool | Kind::Retrieval)),
            weight: spans.iter().map(Span::weight).sum(), version: 0, spans: Some(Arc::new(spans)), summary, findings, places,
        }
    }

    /// The same run without its spans.
    fn cold(self) -> Self {
        Self { spans: None, ..self }
    }
}

/// A run with its spans, wherever they came from.
pub struct Run {
    pub spans: Arc<Vec<Span>>,
    pub summary: Summary,
    pub findings: Vec<Finding>,
}

/// What it takes to get at the spans of a run later, without holding on to the store.
struct Ticket {
    id: String,
    spans: Option<Arc<Vec<Span>>>,
    places: Vec<Place>,
    version: u64,
}

impl Ticket {
    fn of(id: &str, trace: &Trace) -> Self {
        Self { id: id.to_string(), spans: trace.spans.clone(), places: if trace.spans.is_some() { Vec::new() } else { trace.places.clone() }, version: trace.version }
    }
}

/// One problem, however many traces it showed up on.
#[derive(Clone, Debug, Serialize)]
pub struct Issue {
    pub fingerprint: String,
    pub kind: &'static str,
    pub severity: u8,
    pub title: String,
    pub detail: String,
    pub service: String,
    pub first_seen_ns: u64,
    pub last_seen_ns: u64,
    /// How many distinct traces have it.
    pub count: usize,
    /// True once someone marked it resolved and it has not happened since.
    pub resolved: bool,
    /// The most recent traces with this problem, newest first.
    pub samples: Vec<String>,
    #[serde(skip)]
    traces: BTreeSet<(u64, String)>,
}

impl Issue {
    /// How many traces had this problem in each of `count` equal steps starting at `from`.
    pub fn trend(&self, from: u64, step: u64, count: usize) -> Vec<u32> {
        let mut out = vec![0; count];
        for (at, _) in self.traces.range((from, String::new())..) {
            let index = ((at - from) / step) as usize;
            if index < count {
                out[index] += 1;
            }
        }
        out
    }
}

#[derive(Default)]
pub struct Inner {
    pub traces: HashMap<String, Trace>,
    /// Trace ids by start time, for range scans.
    pub order: BTreeSet<(u64, String)>,
    pub issues: HashMap<String, Issue>,
    /// When each issue was marked resolved; an occurrence after that reopens it.
    resolved: HashMap<String, u64>,
    pub spans: usize,
    /// The runs whose spans are in memory, by version: the one that changed longest ago comes first.
    warm: BTreeMap<u64, String>,
    /// About how many bytes those spans take up.
    warm_bytes: usize,
    versions: u64,
}

impl Inner {
    /// How many runs have their spans in memory, and about how many bytes those take up.
    pub fn in_memory(&self) -> (usize, usize) {
        (self.warm.len(), self.warm_bytes)
    }
}

/// What the command line asked for. The Admin page's saved settings, where there are any, take precedence.
pub struct Config {
    pub dir: PathBuf,
    /// Oldest traces are dropped past this many. They stay on disk until pruned.
    pub max_traces: usize,
    /// How many bytes of spans to keep in memory, about. Older ones are read from the log when asked for.
    pub max_memory_bytes: usize,
    /// How large a segment of the log may grow.
    pub segment_bytes: u64,
    /// The log is pruned to this many bytes.
    pub max_disk_bytes: u64,
    pub limits: Limits,
}

/// Everything that can change while the server runs: the command line's values overlaid with the saved settings.
pub struct Tuning {
    pub prices: Prices,
    pub limits: Limits,
    pub max_traces: usize,
    pub max_disk_bytes: u64,
    /// Runs that started longer ago than this are dropped. `None` keeps them until another limit is reached.
    pub max_age_ns: Option<u64>,
    /// The digest of every saved ingest key, with the key's id.
    ingest: Vec<(String, [u8; 32])>,
    people: Vec<Person>,
    /// Where new critical issues are announced, if anywhere.
    alerts: Option<String>,
}

/// Someone with an admin key of their own.
#[derive(Clone, Debug, PartialEq)]
pub struct Person {
    pub id: String,
    pub name: String,
    pub digest: [u8; 32],
}

/// Why a change was not made: it does not go with how things stand, or it could not be saved.
#[derive(Debug, PartialEq)]
pub enum Refused {
    Conflict(String),
    Failed(String),
}

/// A new key as it is saved, and the key itself.
fn new_key(name: &str, prefix: &str) -> (SavedKey, String) {
    let secret = generate(prefix);
    let hash = sha256(secret.as_bytes());
    (SavedKey { id: hex(&hash[..6]), name: name.to_string(), hash: hex(&hash), hint: secret[secret.len() - 4..].to_string(), created_ms: now_ns() / 1_000_000 }, secret)
}

impl Tuning {
    fn new(config: &Config, settings: &Settings, prices: Prices) -> Self {
        Self {
            prices,
            limits: settings.detectors.clone().unwrap_or_else(|| config.limits.clone()),
            max_traces: settings.retention.max_runs.unwrap_or(config.max_traces),
            max_disk_bytes: settings.retention.max_disk_mb.map(|mb| mb.saturating_mul(1024 * 1024)).unwrap_or(config.max_disk_bytes),
            max_age_ns: settings.retention.max_age_hours.map(|hours| hours.saturating_mul(HOUR_NS)),
            ingest: settings.ingest_keys.iter().filter_map(|key| Some((key.id.clone(), digest(&key.hash)?))).collect(),
            people: settings.admin_keys.iter().filter_map(|key| Some(Person { id: key.id.clone(), name: key.name.clone(), digest: digest(&key.hash)? })).collect(),
            alerts: settings.alerts.as_ref().map(|alerts| alerts.url.clone()),
        }
    }
}

/// The file that holds the alerts not sent yet.
const WAITING: &str = "alerts-waiting.json";

const HOUR_NS: u64 = 3_600 * 1_000_000_000;

/// Spans and batches taken in during each of the last sixty seconds, and since the start.
struct Rate {
    seconds: [(u64, u32, u32); 60],
    spans: u64,
    batches: u64,
}

impl Default for Rate {
    fn default() -> Self {
        Self { seconds: [(0, 0, 0); 60], spans: 0, batches: 0 }
    }
}

impl Rate {
    fn record(&mut self, second: u64, spans: usize) {
        let slot = &mut self.seconds[(second % 60) as usize];
        if slot.0 != second {
            *slot = (second, 0, 0);
        }
        slot.1 = slot.1.saturating_add(spans as u32);
        slot.2 += 1;
        self.spans += spans as u64;
        self.batches += 1;
    }
    /// Spans and batches in the sixty seconds up to `second`.
    fn last_minute(&self, second: u64) -> (u64, u64) {
        self.seconds.iter().filter(|(at, ..)| at + 60 > second && *at <= second).fold((0, 0), |(s, b), slot| (s + slot.1 as u64, b + slot.2 as u64))
    }
}

/// What ingest has taken in: over the last minute, and since the server started.
#[derive(Serialize)]
pub struct Intake {
    pub spans_last_minute: u64,
    pub batches_last_minute: u64,
    pub spans_total: u64,
    pub batches_total: u64,
    /// Ingest requests turned away for a missing or wrong key since the start.
    pub refused_total: u64,
}

/// The runs a retention change or a prune would remove.
#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Removal {
    pub runs: usize,
    pub spans: usize,
    /// Start of the oldest and newest run among them, in Unix milliseconds.
    pub oldest_ms: Option<u64>,
    pub newest_ms: Option<u64>,
    pub agents: BTreeMap<String, usize>,
    pub runs_left: usize,
}

impl Removal {
    /// Counts one more run in. Runs are added oldest first.
    fn add(&mut self, inner: &Inner, id: &str) {
        let Some(trace) = inner.traces.get(id) else { return };
        let start_ms = trace.summary.start_ns / 1_000_000;
        self.runs += 1;
        self.spans += trace.summary.spans;
        self.oldest_ms.get_or_insert(start_ms);
        self.newest_ms = Some(start_ms);
        *self.agents.entry(trace.summary.service.clone()).or_default() += 1;
    }
}

/// A one-off prune: everything that started more than so many hours ago, or everything but the newest so many runs.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Prune {
    pub older_than_hours: Option<u64>,
    pub keep_newest: Option<usize>,
}

impl Prune {
    fn describe(&self) -> String {
        match (self.older_than_hours, self.keep_newest) {
            (Some(hours), _) => format!("runs older than {hours} h"),
            (_, Some(keep)) => format!("all but the newest {keep} runs"),
            _ => String::new(),
        }
    }
}

/// How one detector's count of flagged runs would move under proposed limits.
#[derive(Debug, PartialEq, Serialize)]
pub struct Flagged {
    pub id: &'static str,
    pub now: usize,
    pub proposed: usize,
}

#[derive(Debug, Serialize)]
pub struct DetectorPreview {
    pub hours: u64,
    pub runs: usize,
    pub detectors: Vec<Flagged>,
    /// Runs with at least one warning or critical finding, now and under the proposed limits.
    pub flagged_now: usize,
    pub flagged_proposed: usize,
    /// A few runs that would gain a finding and a few that would lose one, newest first.
    pub newly_flagged: Vec<String>,
    pub no_longer_flagged: Vec<String>,
}

/// What ingest notes down while a prune is under way. A prune removes what was held at the moment it began, and the
/// runs held are too many to copy down in that moment; with these notes they can be gone through while they change.
#[derive(Default)]
struct Late {
    /// The oldest run that stays. `None` when none does.
    first_kept: Option<(u64, String)>,
    /// Every run that got spans since, with when it started as of the beginning. `None` for one that was not held then.
    touched: HashMap<String, Option<u64>>,
    /// Those spans, where the run they belong to is being removed. They are not part of what goes.
    spans: HashMap<String, Vec<(Place, Span)>>,
}

impl Late {
    fn stays(&self, start_ns: u64, id: &str) -> bool {
        self.first_kept.as_ref().is_some_and(|(start, first)| (start_ns, id) >= (*start, first.as_str()))
    }
}

/// How many runs are taken out of memory at a time. Between turns ingest and the dashboard get theirs.
const TURN: usize = 100;

/// Lets whoever waits for a lock that was just released have it. Taking it again at once would often win.
fn step_aside() {
    std::thread::sleep(std::time::Duration::from_micros(200));
}

/// The least key that comes after `key` in the order of runs, where the next turn picks up.
fn after(key: &(u64, String)) -> (u64, String) {
    (key.0, format!("{}\0", key.1))
}

/// What a search for runs to compare another with came to.
pub struct Peers<R> {
    /// Runs of the same agent and workflow that are held, healthy or not.
    pub peers: usize,
    /// Of those, the healthy ones.
    pub healthy: usize,
    /// Healthy ones with no step recorded.
    pub unusable: usize,
    /// For each of the others, its id, when it started, and what was made of it. Nearest in time first.
    pub found: Vec<(String, u64, R)>,
}

pub struct Engine {
    pub inner: RwLock<Inner>,
    /// Whoever changes which spans a run has holds this, from the log to the memory.
    wal: Mutex<Wal>,
    shelf: Arc<Shelf>,
    /// Held while all runs are judged again: one pass at a time.
    judging: Mutex<()>,
    /// Held for the length of a prune: there is one at a time, and no segment may be deleted under it.
    sweeping: Mutex<()>,
    /// Set while a prune is under way. Only touched with `wal` held.
    late: Mutex<Option<Late>>,
    tuning: RwLock<Tuning>,
    /// The saved settings as they are on disk. Held for the length of every admin change, so two cannot interleave.
    settings: Mutex<Settings>,
    audit: Mutex<Audit>,
    rate: Mutex<Rate>,
    refused: AtomicU64,
    /// Why the log could not be looked after the last time that was tried.
    trouble: Mutex<Option<String>>,
    /// When each saved key last let a request in, in Unix milliseconds. Not kept across restarts.
    used: Mutex<HashMap<String, u64>>,
    /// New critical issues that have not been announced yet.
    outbox: Mutex<Outbox>,
    /// Which of the outbox's changes is on disk, and why the last one could not be written, if it could not.
    outbox_saved: Mutex<(u64, Option<String>)>,
    pub config: Config,
    pub events: broadcast::Sender<String>,
    pub replay: Replay,
    pub started: std::time::Instant,
    /// Held locked for as long as this store is open, so a second server cannot append to the same log.
    _lock: std::fs::File,
}

pub fn now_ns() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0)
}

/// The span that stands for the whole run. `spans` must not be empty.
pub fn root(spans: &[Span]) -> &Span {
    spans.iter().find(|s| s.parent_id.is_none()).or_else(|| {
        // No span without a parent is here, either because it has not arrived yet or because the agent was called
        // from a service that does not report to Vigil: take one whose parent is not in this trace.
        let ids: HashSet<&str> = spans.iter().map(|s| s.span_id.as_str()).collect();
        spans.iter().find(|s| s.parent_id.as_deref().map(|p| !ids.contains(p)).unwrap_or(true))
    }).unwrap_or(&spans[0])
}

/// The attributes that name the conversation a span belongs to: the GenAI conventions', OpenInference's and OpenLLMetry's.
const SESSION: [&str; 3] = ["gen_ai.conversation.id", "session.id", "traceloop.association.properties.session_id"];

fn summarise(spans: &[Span], findings: &[Finding]) -> Summary {
    let root = root(spans);
    let start_ns = spans.iter().map(|s| s.start_ns).min().unwrap_or(0);
    let end_ns = spans.iter().map(|s| s.end_ns).max().unwrap_or(start_ns);
    let mut models: Vec<String> = Vec::new();
    let mut calls = Vec::new();
    let (mut cost, mut unpriced) = (0.0, false);
    for span in spans.iter().filter(|s| s.kind == Kind::Llm) {
        let model = span.model.clone().unwrap_or_else(|| "unknown".into());
        if !models.contains(&model) {
            models.push(model.clone());
        }
        match span.cost {
            Some(c) => cost += c,
            None => unpriced |= span.input_tokens + span.output_tokens > 0,
        }
        calls.push(Call { model, input_tokens: span.input_tokens, output_tokens: span.output_tokens, cost: span.cost.unwrap_or(0.0), duration_us: span.duration_us(), error: span.error.is_some(), start_ns: span.start_ns });
    }
    Summary {
        trace_id: root.trace_id.clone(),
        name: root.name.clone(),
        service: root.service.clone(),
        start_ns,
        end_ns,
        duration_ms: (end_ns - start_ns) as f64 / 1e6,
        spans: spans.len(),
        llm_calls: calls.len(),
        tool_calls: spans.iter().filter(|s| s.kind == Kind::Tool).count(),
        // Only model calls count: an agent span often carries the total of the calls beneath it, which would double it.
        input_tokens: calls.iter().map(|c| c.input_tokens).sum(),
        output_tokens: calls.iter().map(|c| c.output_tokens).sum(),
        cost,
        unpriced,
        error: root.error.is_some(),
        error_message: root.error.clone(),
        models,
        session: spans.iter().find_map(|span| SESSION.iter().find_map(|key| span.attrs.get(*key))).filter(|id| !id.is_empty()).cloned(),
        severity: findings.iter().map(|f| f.severity).max().unwrap_or(0),
        findings: findings.len(),
        // The first of the worst, in the order the detectors list them.
        worst: findings.iter().rev().max_by_key(|f| f.severity).map(|f| f.kind),
        calls,
    }
}

/// Prices a run's model calls and runs the detectors over it. `spans` must be in start order and not empty.
fn evaluate(spans: &mut [Span], prices: &Prices, limits: &Limits) -> (Vec<Finding>, Summary) {
    price(spans, prices);
    let findings = findings(spans, limits);
    let summary = summarise(spans, &findings);
    (findings, summary)
}

fn price(spans: &mut [Span], prices: &Prices) {
    for span in spans {
        span.cost = span.model.as_deref().filter(|_| span.kind == Kind::Llm).and_then(|m| prices.cost(m, span.input_tokens, span.output_tokens, span.cached_tokens, span.cache_write_tokens));
    }
}

/// What the detectors make of a run whose spans are already priced.
fn findings(spans: &[Span], limits: &Limits) -> Vec<Finding> {
    // The detectors and the summary must agree on whether the run failed, so both ask the same span.
    let failed = root(spans).error.is_some();
    let cost: f64 = spans.iter().filter_map(|s| s.cost).sum();
    detect(spans, failed, cost, limits)
}

/// Adds a batch's spans to a run's. The same span sent twice (a retried export) replaces the first copy, in its place.
fn merge(held: &mut Vec<Span>, incoming: Vec<Span>) {
    let mut latest: HashMap<String, (usize, Span)> = HashMap::with_capacity(incoming.len());
    for (index, span) in incoming.into_iter().enumerate() {
        match latest.get_mut(&span.span_id) {
            Some((_, copy)) => *copy = span,
            None => { latest.insert(span.span_id.clone(), (index, span)); }
        }
    }
    for span in held.iter_mut() {
        if let Some((_, copy)) = latest.remove(&span.span_id) {
            *span = copy;
        }
    }
    let mut new: Vec<(usize, Span)> = latest.into_values().collect();
    new.sort_unstable_by_key(|(index, _)| *index);
    held.extend(new.into_iter().map(|(_, span)| span));
}

/// A run's spans in start order, put together from everything that was sent for it.
fn assemble(sent: Vec<Span>) -> Vec<Span> {
    let mut spans = Vec::new();
    merge(&mut spans, sent);
    spans.sort_by_key(|s| (s.start_ns, s.end_ns));
    spans
}

/// Adds the place of a span that arrived. Spans that arrived together are mostly in one record, which is noted once.
fn note_place(places: &mut Vec<Place>, place: Place) {
    if places.last() != Some(&place) {
        places.push(place);
    }
}

/// Puts a run into the issue of each finding it has.
fn file(issues: &mut HashMap<String, Issue>, id: &str, summary: &Summary, findings: &[Finding]) {
    let mut seen = HashSet::new();
    for finding in findings {
        if !seen.insert(finding.fingerprint.as_str()) {
            continue;
        }
        let issue = issues.entry(finding.fingerprint.clone()).or_insert_with(|| Issue {
            fingerprint: finding.fingerprint.clone(), kind: finding.kind, severity: finding.severity, title: finding.title.clone(), detail: finding.detail.clone(),
            service: summary.service.clone(), first_seen_ns: summary.start_ns, last_seen_ns: summary.start_ns, count: 0, resolved: false, samples: Vec::new(), traces: BTreeSet::new(),
        });
        issue.traces.insert((summary.start_ns, id.to_string()));
        if summary.start_ns >= issue.last_seen_ns {
            issue.title = finding.title.clone();
            issue.detail = finding.detail.clone();
        }
        issue.severity = issue.severity.max(finding.severity);
    }
}

/// How many of the oldest runs are over the limits: past `max_traces`, or started before `cutoff_ns`.
fn excess(inner: &Inner, max_traces: usize, cutoff_ns: Option<u64>) -> usize {
    let over = inner.order.len().saturating_sub(max_traces);
    let aged = cutoff_ns.map(|cutoff| inner.order.range(..(cutoff, String::new())).count()).unwrap_or(0);
    over.max(aged)
}

/// Sums up the runs that would go: the `count` oldest, and those with nothing in the log but in the segments `doomed`.
fn removal(inner: &Inner, count: usize, doomed: &HashSet<u32>) -> Removal {
    let mut out = Removal::default();
    let lost = |id: &String| inner.traces.get(id).is_some_and(|trace| trace.places.iter().all(|place| doomed.contains(&place.segment)));
    for (index, (_, id)) in inner.order.iter().enumerate().take(if doomed.is_empty() { count } else { usize::MAX }) {
        if index < count || lost(id) {
            out.add(inner, id);
        }
    }
    out.runs_left = inner.order.len() - out.runs;
    out
}

/// Drops the `count` oldest runs from memory. Returns them, so that the caller can free them once it holds no lock.
fn forget(inner: &mut Inner, count: usize) -> Vec<Trace> {
    let ids: Vec<String> = inner.order.iter().take(count).map(|(_, id)| id.clone()).collect();
    take_out(inner, &ids)
}

/// Takes runs out of memory, and brings the issues they were filed under up to date.
fn take_out(inner: &mut Inner, ids: &[String]) -> Vec<Trace> {
    let mut touched = HashSet::new();
    let out = ids.iter().filter_map(|id| {
        let trace = inner.traces.remove(id)?;
        detach(inner, id, &trace, &mut touched);
        Some(trace)
    }).collect();
    refresh_issues(inner, touched.iter().map(String::as_str));
    out
}

/// Takes a run that was just removed out of everything else that speaks of it. `touched` gets the issues it was in.
fn detach(inner: &mut Inner, id: &str, trace: &Trace, touched: &mut HashSet<String>) {
    let key = (trace.summary.start_ns, id.to_string());
    inner.order.remove(&key);
    inner.spans -= trace.summary.spans;
    if inner.warm.remove(&trace.version).is_some() {
        inner.warm_bytes -= trace.weight;
    }
    for finding in &trace.findings {
        if let Some(issue) = inner.issues.get_mut(&finding.fingerprint) {
            issue.traces.remove(&key);
            touched.insert(finding.fingerprint.clone());
        }
    }
}

/// Puts a run in, in the stead of what was held of it. The issues in `touched` are to be refreshed afterwards.
fn put(inner: &mut Inner, id: String, mut trace: Trace, touched: &mut HashSet<String>) {
    if let Some(old) = inner.traces.remove(&id) {
        detach(inner, &id, &old, touched);
    }
    inner.versions += 1;
    trace.version = inner.versions;
    if trace.spans.is_some() {
        inner.warm.insert(trace.version, id.clone());
        inner.warm_bytes += trace.weight;
    }
    inner.order.insert((trace.summary.start_ns, id.clone()));
    inner.spans += trace.summary.spans;
    file(&mut inner.issues, &id, &trace.summary, &trace.findings);
    touched.extend(trace.findings.iter().map(|finding| finding.fingerprint.clone()));
    inner.traces.insert(id, trace);
}

/// Lets go of the spans of the runs that changed longest ago until the rest fit in `budget` bytes. The latest run stays
/// whatever its size, since more of it is likely on the way. Returns what is to be freed once no lock is held.
fn cool_down(inner: &mut Inner, budget: usize) -> Vec<Arc<Vec<Span>>> {
    let mut out = Vec::new();
    while inner.warm_bytes > budget && inner.warm.len() > 1 {
        let Some((_, id)) = inner.warm.pop_first() else { break };
        if let Some(trace) = inner.traces.get_mut(&id) {
            inner.warm_bytes -= trace.weight;
            out.extend(trace.spans.take());
        }
    }
    out
}

/// Files every run under its issues from the start, oldest first, so that each issue ends up titled by its latest run,
/// as it would had the runs just arrived.
fn regroup(inner: &mut Inner) {
    let Inner { traces, issues, order, .. } = inner;
    issues.clear();
    for (_, id) in order.iter() {
        if let Some(trace) = traces.get(id) {
            file(issues, id, &trace.summary, &trace.findings);
        }
    }
    let all: Vec<String> = inner.issues.keys().cloned().collect();
    refresh_issues(inner, all.iter().map(String::as_str));
}

/// A run being put together while the log is read at the start.
#[derive(Default)]
struct Pending {
    spans: Vec<Span>,
    places: Vec<Place>,
    weight: usize,
    /// When it last got a span, as a count that goes up.
    turn: u64,
}

/// Reads the log into memory without ever holding more spans than there is room for. Runs are gathered in the order they
/// arrived; when room runs out, the one that has been quiet longest is judged and its spans let go. Should more of it
/// turn up later, it is judged again from the log at the end.
struct Loader<'a> {
    budget: usize,
    max_traces: usize,
    prices: &'a Prices,
    limits: &'a Limits,
    pending: HashMap<String, Pending>,
    quiet: BTreeMap<u64, String>,
    bytes: usize,
    turn: u64,
    judged: HashMap<String, Trace>,
    unfinished: HashSet<String>,
    /// Runs that are past the limit on how many are held, and can only be further past it once more of them is read.
    over: HashSet<String>,
}

impl<'a> Loader<'a> {
    fn new(budget: usize, max_traces: usize, prices: &'a Prices, limits: &'a Limits) -> Self {
        Self { budget, max_traces, prices, limits, pending: HashMap::new(), quiet: BTreeMap::new(), bytes: 0, turn: 0, judged: HashMap::new(), unfinished: HashSet::new(), over: HashSet::new() }
    }

    fn take(&mut self, place: Place, batch: Vec<Span>) {
        let first = self.turn + 1;
        for span in batch {
            if !self.over.is_empty() && self.over.contains(&span.trace_id) {
                continue;
            }
            if !self.judged.is_empty() {
                if let Some(trace) = self.judged.get_mut(&span.trace_id) {
                    note_place(&mut trace.places, place);
                    if !self.unfinished.contains(&span.trace_id) {
                        self.unfinished.insert(span.trace_id);
                    }
                    continue;
                }
            }
            if !self.pending.contains_key(&span.trace_id) {
                self.pending.insert(span.trace_id.clone(), Pending::default());
            }
            let Some(run) = self.pending.get_mut(&span.trace_id) else { continue };
            // Once for each batch is enough to know which runs are quiet.
            if run.turn < first {
                self.turn += 1;
                let id = self.quiet.remove(&run.turn).unwrap_or_else(|| span.trace_id.clone());
                run.turn = self.turn;
                self.quiet.insert(run.turn, id);
            }
            note_place(&mut run.places, place);
            let weight = span.weight();
            run.weight += weight;
            self.bytes += weight;
            run.spans.push(span);
        }
        while self.bytes > self.budget {
            let Some((_, id)) = self.quiet.pop_first() else { break };
            if let Some(run) = self.pending.remove(&id) {
                self.bytes -= run.weight;
                self.judged.insert(id, Trace::judge(assemble(run.spans), run.places, self.prices, self.limits).cold());
            }
        }
        if self.judged.len() + self.pending.len() > self.max_traces.saturating_mul(2) {
            self.drop_excess(0);
        }
    }

    /// Drops the oldest runs past the limit, and those that started before `cutoff`.
    fn drop_excess(&mut self, cutoff: u64) {
        let started = |spans: &[Span]| spans.iter().map(|span| span.start_ns).min().unwrap_or(0);
        let mut order: Vec<(u64, String)> = self.judged.iter().map(|(id, trace)| (trace.summary.start_ns, id.clone()))
            .chain(self.pending.iter().map(|(id, run)| (started(&run.spans), id.clone()))).collect();
        order.sort_unstable();
        let over = order.len().saturating_sub(self.max_traces).max(order.partition_point(|(start, _)| *start < cutoff));
        for (_, id) in order.into_iter().take(over) {
            self.judged.remove(&id);
            self.unfinished.remove(&id);
            if let Some(run) = self.pending.remove(&id) {
                self.bytes -= run.weight;
                self.quiet.remove(&run.turn);
            }
            self.over.insert(id);
        }
    }

    /// The runs read, oldest first.
    fn finish(mut self, shelf: &Shelf, cutoff: u64) -> std::io::Result<Vec<(String, Trace)>> {
        let again: Vec<(String, Vec<Place>)> = self.unfinished.drain().filter_map(|id| { let places = self.judged.remove(&id)?.places; Some((id, places)) }).collect();
        let (prices, limits) = (self.prices, self.limits);
        for trace in share_out(shelf, &again, |reader, (id, places)| {
            let spans = assemble(reader.spans(id, places)?);
            Ok::<_, std::io::Error>((!spans.is_empty()).then(|| (id.clone(), Trace::judge(spans, places.clone(), prices, limits).cold())))
        }) {
            self.judged.extend(trace?);
        }
        self.drop_excess(cutoff);
        let Self { judged, pending, .. } = self;
        let mut runs: Vec<(String, Trace)> = judged.into_iter().chain(pending.into_iter().map(|(id, run)| (id, Trace::judge(assemble(run.spans), run.places, prices, limits)))).collect();
        runs.sort_unstable_by(|a, b| (a.1.summary.start_ns, &a.0).cmp(&(b.1.summary.start_ns, &b.0)));
        Ok(runs)
    }
}

/// Brings the named issues up to date with the runs filed under them: count, first and last seen, samples, and
/// whether a resolution still holds. One with no runs left is removed. Only issues a change touched are named, so
/// taking in a run costs the same however many issues there are.
fn refresh_issues<'a>(inner: &mut Inner, prints: impl Iterator<Item = &'a str>) {
    let Inner { issues, resolved, .. } = inner;
    for print in prints {
        let Some(issue) = issues.get_mut(print) else { continue };
        if issue.traces.is_empty() {
            issues.remove(print);
            continue;
        }
        issue.count = issue.traces.len();
        issue.first_seen_ns = issue.traces.iter().next().map(|t| t.0).unwrap_or(0);
        issue.last_seen_ns = issue.traces.iter().next_back().map(|t| t.0).unwrap_or(0);
        issue.samples = issue.traces.iter().rev().take(20).map(|t| t.1.clone()).collect();
        issue.resolved = resolved.get(print).map(|at| issue.last_seen_ns <= *at).unwrap_or(false);
    }
}

/// Takes the data folder for this process. Two servers appending to one log would interleave their records and
/// each would hold runs the other never saw, so the second is refused. The lock goes when the process does, however it ends.
fn claim(dir: &std::path::Path) -> Result<std::fs::File, String> {
    let path = dir.join("lock");
    let open = || {
        // What agents were asked and what they answered is nobody else's business on a shared machine. A folder that
        // exists already keeps the permissions its owner gave it.
        let mut folder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut folder, 0o700);
        folder.recursive(true).create(dir)?;
        std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path)
    };
    let file = open().map_err(|e| format!("could not use the data folder {}: {e}", dir.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(format!("the data folder {} is in use by another Vigil. Stop that one first, or give this one its own folder with --data", dir.display())),
        // A file system that cannot lock (some network mounts) is no reason not to start.
        Err(std::fs::TryLockError::Error(_)) => Ok(file),
    }
}

impl Engine {
    /// Opens the data folder and goes through everything in the log.
    pub fn open(config: Config) -> Result<Self, String> {
        let lock = claim(&config.dir)?;
        let prices = Prices::load(&config.dir)?;
        let settings = Settings::load(&config.dir)?;
        let tuning = Tuning::new(&config, &settings, prices);
        let mut loader = Loader::new(config.max_memory_bytes, tuning.max_traces, &tuning.prices, &tuning.limits);
        // Segments decoded side by side are in memory all at once, as spans, which takes a few times what they take on disk.
        let hands = hands().min(config.max_memory_bytes / (config.segment_bytes as usize).saturating_mul(8).max(1));
        let (wal, replay) = Wal::open(&config.dir.join("log"), config.segment_bytes, hands, &mut |place, batch| loader.take(place, batch))
            .map_err(|e| format!("could not open the log in {}: {e}", config.dir.display()))?;
        let shelf = wal.shelf.clone();
        // The limits hold here too.
        let runs = loader.finish(&shelf, tuning.max_age_ns.map(|age| now_ns().saturating_sub(age)).unwrap_or(0))
            .map_err(|e| format!("could not read the log in {}: {e}", config.dir.display()))?;
        let mut inner = Inner::default();
        let resolved = config.dir.join("resolved.json");
        if let Ok(text) = std::fs::read_to_string(&resolved) {
            inner.resolved = serde_json::from_str(&text).unwrap_or_else(|error| {
                eprintln!("vigil: could not read {}, so every issue starts open: {error}", resolved.display());
                Default::default()
            });
        }
        let mut touched = HashSet::new();
        // Oldest first, so that each issue ends up titled by its latest run.
        for (id, trace) in runs {
            put(&mut inner, id, trace, &mut touched);
        }
        refresh_issues(&mut inner, touched.iter().map(String::as_str));
        let waiting = config.dir.join(WAITING);
        // Without an address there is nobody to tell, and what comes up before there is one is not news.
        let outbox = match std::fs::read_to_string(&waiting) {
            Ok(text) if settings.alerts.is_some() => Outbox::from_text(&text).unwrap_or_else(|error| {
                eprintln!("vigil: could not read {}, so alerts that were waiting in it are not sent: {error}", waiting.display());
                Outbox::default()
            }),
            _ => Outbox::default(),
        };
        let (events, _) = broadcast::channel(256);
        Ok(Self {
            inner: RwLock::new(inner), wal: Mutex::new(wal), shelf, judging: Mutex::new(()), sweeping: Mutex::new(()), late: Mutex::new(None), tuning: RwLock::new(tuning), settings: Mutex::new(settings),
            audit: Mutex::new(Audit::open(&config.dir)), rate: Mutex::new(Rate::default()), refused: AtomicU64::new(0), trouble: Mutex::new(None), used: Mutex::new(HashMap::new()), outbox: Mutex::new(outbox), outbox_saved: Mutex::new((0, None)), config, events, replay, started: std::time::Instant::now(), _lock: lock,
        })
    }

    /// A run and its spans, read from the log if need be. `None` when no such run is held, or when the last of it is just
    /// being removed.
    pub fn run(&self, id: &str) -> std::io::Result<Option<Run>> {
        let (ticket, summary, findings) = {
            let inner = self.inner.read().unwrap();
            let Some(trace) = inner.traces.get(id) else { return Ok(None) };
            (Ticket::of(id, trace), trace.summary.clone(), trace.findings.clone())
        };
        let spans = self.fetch(std::slice::from_ref(&ticket), |spans| spans).pop().unwrap_or_else(|| Ok(Default::default()))?;
        Ok((!spans.is_empty()).then_some(Run { spans, summary, findings }))
    }

    /// Hands the spans of each run to `work`, priced and in start order. Those in the log are read by several threads at
    /// once, each with one run in memory at a time. A run may have no spans left when a limit just caught up with it.
    fn fetch<R: Send>(&self, tickets: &[Ticket], work: impl Fn(Arc<Vec<Span>>) -> R + Sync) -> Vec<std::io::Result<R>> {
        let prices = self.prices();
        share_out(&self.shelf, tickets, |reader, ticket| {
            let spans = match &ticket.spans {
                Some(spans) => spans.clone(),
                None => {
                    let mut spans = assemble(reader.spans(&ticket.id, &ticket.places)?);
                    price(&mut spans, &prices);
                    Arc::new(spans)
                }
            };
            Ok(work(spans))
        })
    }

    /// Goes through the runs of the same agent doing the same job as `subject`, nearest in time first, and hands the spans
    /// and findings of the healthy ones to `work`, until `most` had any step to compare. See `compare::baseline`.
    pub fn peers<R: Send>(&self, subject: &Summary, scan: usize, most: usize, healthy: impl Fn(&Summary) -> bool, work: impl Fn(&[Span], &[Finding]) -> R + Sync) -> Peers<R> {
        let mut out = Peers { peers: 0, healthy: 0, unusable: 0, found: Vec::new() };
        let mut chosen = Vec::new();
        {
            let inner = self.inner.read().unwrap();
            let at = subject.start_ns;
            let key = (at, subject.trace_id.clone());
            let mut earlier = inner.order.range(..&key).rev().peekable();
            let mut later = inner.order.range(&key..).peekable();
            for _ in 0..scan {
                // Walk outwards from the run in both directions, always taking whichever neighbour is nearer in time.
                let next = match (earlier.peek(), later.peek()) {
                    (Some(e), Some(l)) => if at - e.0 <= l.0 - at { earlier.next() } else { later.next() },
                    (Some(_), None) => earlier.next(),
                    (None, Some(_)) => later.next(),
                    (None, None) => break,
                };
                let Some((start, id)) = next else { break };
                let Some(trace) = inner.traces.get(id) else { continue };
                if id == &subject.trace_id || trace.summary.service != subject.service || trace.summary.name != subject.name {
                    continue;
                }
                out.peers += 1;
                if !healthy(&trace.summary) {
                    continue;
                }
                out.healthy += 1;
                if !trace.stepped {
                    out.unusable += 1;
                    continue;
                }
                chosen.push((Ticket::of(id, trace), *start, trace.findings.clone()));
                if chosen.len() >= most {
                    break;
                }
            }
        }
        let prices = self.prices();
        out.found = share_out(&self.shelf, &chosen, |reader, (ticket, start, findings)| {
            let done = match &ticket.spans {
                Some(spans) => work(spans, findings),
                None => {
                    // One that cannot be read is no good as a baseline, and there are others.
                    let mut spans = reader.spans(&ticket.id, &ticket.places).map(assemble).ok().filter(|spans| !spans.is_empty())?;
                    price(&mut spans, &prices);
                    work(&spans, findings)
                }
            };
            Some((ticket.id.clone(), *start, done))
        }).into_iter().flatten().collect();
        out
    }

    /// Makes every further write to the log fail, as a full disk would.
    #[cfg(test)]
    pub fn break_log(&self) {
        self.wal.lock().unwrap().break_disk();
    }

    /// Stores a batch: onto disk first, then into memory. Returns how many spans were new.
    pub fn ingest(&self, spans: Vec<Span>) -> std::io::Result<usize> {
        if spans.is_empty() {
            return Ok(0);
        }
        let count = spans.len();
        // The log stays locked until the batch is in memory too, so a prune cannot begin in between: it would choose
        // what stays without the batch, and then take the batch out of the log.
        let mut wal = self.wal.lock().unwrap();
        let places = wal.append(&spans)?;
        let arrived: Vec<(Place, Span)> = places.into_iter().zip(spans).collect();
        self.note_late(&arrived);
        let read = self.read_for(&arrived);
        let added = self.apply(arrived, read);
        drop(wal);
        // Before the sender hears that its spans are safe, so that a server killed right after still announces them.
        self.save_outbox();
        self.rate.lock().unwrap().record(now_ns() / 1_000_000_000, count);
        Ok(added)
    }

    /// While a prune is under way, notes which runs a batch is about to change, and puts aside the spans of those that
    /// are being removed.
    fn note_late(&self, arrived: &[(Place, Span)]) {
        let mut late = self.late.lock().unwrap();
        let Some(late) = late.as_mut() else { return };
        let inner = self.inner.read().unwrap();
        for (place, span) in arrived {
            let start = match late.touched.get(&span.trace_id) {
                Some(start) => *start,
                None => {
                    let start = inner.traces.get(&span.trace_id).map(|trace| trace.summary.start_ns);
                    late.touched.insert(span.trace_id.clone(), start);
                    start
                }
            };
            if start.is_some_and(|start| !late.stays(start, &span.trace_id)) {
                late.spans.entry(span.trace_id.clone()).or_default().push((*place, span.clone()));
            }
        }
    }

    /// Reads back the spans of those runs a batch adds to that are only in the log. A run that cannot be read is left out.
    fn read_for(&self, arrived: &[(Place, Span)]) -> HashMap<String, Vec<Span>> {
        let mut cold: HashMap<&str, Vec<Place>> = HashMap::new();
        {
            let inner = self.inner.read().unwrap();
            let mut last = "";
            for (_, span) in arrived {
                if span.trace_id == last {
                    continue;
                }
                last = &span.trace_id;
                if let Some(trace) = inner.traces.get(last).filter(|trace| trace.spans.is_none()) {
                    cold.entry(last).or_insert_with(|| trace.places.clone());
                }
            }
        }
        let cold: Vec<(&str, Vec<Place>)> = cold.into_iter().collect();
        share_out(&self.shelf, &cold, |reader, (id, places)| reader.spans(id, places).map(|spans| (id.to_string(), assemble(spans)))).into_iter().filter_map(|read| {
            read.map_err(|error| eprintln!("vigil: could not read a run back from the log to add to it: {error}")).ok()
        }).collect()
    }

    /// Takes in spans that are in the log already. `read` has the spans held so far of the runs that are not in memory.
    fn apply(&self, arrived: Vec<(Place, Span)>, mut read: HashMap<String, Vec<Span>>) -> usize {
        let mut by_trace: BTreeMap<String, (Vec<Place>, Vec<Span>)> = BTreeMap::new();
        for (place, span) in arrived {
            let (places, spans) = by_trace.entry(span.trace_id.clone()).or_default();
            note_place(places, place);
            spans.push(span);
        }
        let mut added = 0;
        let mut changed = Vec::new();
        let mut touched: HashSet<String> = HashSet::new();
        // Issues this batch brings up that were not open before it, and whether they had been resolved.
        let mut raised: Vec<(String, bool)> = Vec::new();
        let mut inner = self.inner.write().unwrap();
        let tuning = self.tuning.read().unwrap();
        for (id, (new_places, incoming)) in by_trace {
            let (mut spans, mut places) = (Vec::new(), Vec::new());
            if let Some(trace) = inner.traces.get_mut(&id) {
                let held = trace.spans.take().map(Arc::unwrap_or_clone).or_else(|| read.remove(&id));
                let Some(held) = held else {
                    // Its spans are safe in the log, and are judged with the rest of the run when that can be read again.
                    new_places.into_iter().for_each(|place| note_place(&mut trace.places, place));
                    continue;
                };
                (spans, places) = (held, std::mem::take(&mut trace.places));
            }
            let before = spans.len();
            merge(&mut spans, incoming);
            added += spans.len() - before;
            spans.sort_by_key(|s| (s.start_ns, s.end_ns));
            new_places.into_iter().for_each(|place| note_place(&mut places, place));
            let trace = Trace::judge(spans, places, &tuning.prices, &tuning.limits);
            if tuning.alerts.is_some() {
                raised.extend(trace.findings.iter().filter(|f| f.severity >= 3).filter_map(|f| match inner.issues.get(&f.fingerprint) {
                    Some(issue) => issue.resolved.then(|| (f.fingerprint.clone(), true)),
                    None => Some((f.fingerprint.clone(), false)),
                }));
            }
            changed.push(serde_json::to_string(&trace.summary).unwrap_or_default());
            put(&mut inner, id, trace, &mut touched);
        }
        // Keep to the limits: the oldest traces go first, and so does anything older than the age limit.
        let over = excess(&inner, tuning.max_traces, tuning.max_age_ns.map(|age| now_ns().saturating_sub(age)));
        refresh_issues(&mut inner, touched.iter().map(String::as_str));
        let gone = (forget(&mut inner, over), cool_down(&mut inner, self.config.max_memory_bytes));
        raised.retain(|(print, _)| inner.issues.get(print).is_some_and(|issue| !issue.resolved));
        if !raised.is_empty() {
            let mut outbox = self.outbox.lock().unwrap();
            for (print, reopened) in raised {
                outbox.add(print, reopened, now_ns());
            }
        }
        drop(tuning);
        drop(inner);
        drop(gone);
        for line in changed.into_iter().take(50) {
            let _ = self.events.send(line);
        }
        added
    }

    /// Prices and judges every run held again, after the price table or the detectors changed, and regroups the issues.
    /// Runs are gone through in turns, several at once, while ingest and the dashboard go on. What arrives meanwhile is
    /// judged by the new settings already.
    fn judge_again(&self) {
        let _judging = self.judging.lock().unwrap();
        let (mut from, mut unread) = ((0, String::new()), 0);
        loop {
            let turn: Vec<(u64, String)> = self.inner.read().unwrap().order.range(from..).take(TURN * hands()).cloned().collect();
            let Some(last) = turn.last() else { break };
            from = after(last);
            let mut ids: Vec<String> = turn.into_iter().map(|(_, id)| id).collect();
            while !ids.is_empty() {
                ids = self.judge_turn(ids, &mut unread);
            }
            step_aside();
        }
        regroup(&mut self.inner.write().unwrap());
        if unread > 0 {
            eprintln!("vigil: {unread} run(s) could not be read back from the log, and keep the findings and costs they had");
        }
    }

    /// Judges some runs again. Returns those to come back to: their spans left memory while the others were read.
    fn judge_turn(&self, ids: Vec<String>, unread: &mut usize) -> Vec<String> {
        let cold: Vec<Ticket> = {
            let inner = self.inner.read().unwrap();
            ids.iter().filter_map(|id| inner.traces.get(id).filter(|trace| trace.spans.is_none()).map(|trace| Ticket::of(id, trace))).collect()
        };
        let (prices, limits) = (self.prices(), self.limits());
        let judged = share_out(&self.shelf, &cold, |reader, ticket| {
            let spans = reader.spans(&ticket.id, &ticket.places).map(assemble).ok().filter(|spans| !spans.is_empty())?;
            Some(Trace::judge(spans, ticket.places.clone(), &prices, &limits).cold())
        });
        let mut judged: HashMap<String, (u64, Option<Trace>)> = cold.into_iter().zip(judged).map(|(ticket, trace)| (ticket.id, (ticket.version, trace))).collect();
        let (mut again, mut touched) = (Vec::new(), HashSet::new());
        let mut inner = self.inner.write().unwrap();
        let tuning = self.tuning.read().unwrap();
        for id in ids {
            let Some(trace) = inner.traces.get_mut(&id) else { continue };
            if let Some(spans) = trace.spans.take() {
                let trace = Trace::judge(Arc::unwrap_or_clone(spans), std::mem::take(&mut trace.places), &tuning.prices, &tuning.limits);
                put(&mut inner, id, trace, &mut touched);
                continue;
            }
            match judged.remove(&id) {
                // It changed since, and was judged by the new settings when it did.
                Some((version, _)) if version != trace.version => {}
                Some((_, Some(trace))) => put(&mut inner, id, trace, &mut touched),
                Some((_, None)) => *unread += 1,
                None => again.push(id),
            }
        }
        refresh_issues(&mut inner, touched.iter().map(String::as_str));
        again
    }

    /// Brings the runs up to date with segments that were deleted to keep to a limit: a run with nothing left in the log
    /// goes, and one that lost a part is judged by what is left, as both would be after a restart.
    fn let_go(&self, lost: &HashSet<u32>) {
        let hit = |trace: &Trace| trace.places.iter().any(|place| lost.contains(&place.segment));
        let mut from = (0, String::new());
        loop {
            let (mut ids, mut last) = (Vec::new(), None);
            {
                let inner = self.inner.read().unwrap();
                for key in inner.order.range(from..).take(TURN * 20) {
                    last = Some(after(key));
                    if inner.traces.get(&key.1).is_some_and(hit) {
                        ids.push(key.1.clone());
                    }
                }
            }
            let Some(next) = last else { break };
            from = next;
            for ids in ids.chunks(TURN) {
                // With the log held no batch is halfway in.
                let _wal = self.wal.lock().unwrap();
                let (mut gone, mut cut) = (Vec::new(), Vec::new());
                {
                    let inner = self.inner.read().unwrap();
                    for (id, trace) in ids.iter().filter_map(|id| Some((id, inner.traces.get(id)?))) {
                        let places: Vec<Place> = trace.places.iter().filter(|place| !lost.contains(&place.segment)).copied().collect();
                        if places.is_empty() { gone.push(id.clone()); } else { cut.push((id.clone(), places)); }
                    }
                }
                let (prices, limits) = (self.prices(), self.limits());
                let left = share_out(&self.shelf, &cut, |reader, (id, places)| {
                    let spans = reader.spans(id, places).map(assemble).ok().filter(|spans| !spans.is_empty())?;
                    Some(Trace::judge(spans, places.clone(), &prices, &limits))
                });
                let mut touched = HashSet::new();
                let mut inner = self.inner.write().unwrap();
                let mut freed = take_out(&mut inner, &gone);
                for ((id, places), trace) in cut.into_iter().zip(left) {
                    let Some(held) = inner.traces.get_mut(&id) else { continue };
                    match trace {
                        Some(trace) if held.spans.is_some() => put(&mut inner, id, trace, &mut touched),
                        Some(trace) => put(&mut inner, id, trace.cold(), &mut touched),
                        None => held.places = places,
                    }
                }
                refresh_issues(&mut inner, touched.iter().map(String::as_str));
                drop(inner);
                freed.clear();
            }
            step_aside();
        }
    }

    /// Marks an issue resolved, or open again. Returns false when there is no such issue.
    pub fn resolve(&self, fingerprint: &str, resolved: bool) -> bool {
        // Held until the file is written: of two at once, the one that changed memory last must also be saved last.
        let _saving = self.settings.lock().unwrap();
        let mut inner = self.inner.write().unwrap();
        let Some(last_seen_ns) = inner.issues.get(fingerprint).map(|issue| issue.last_seen_ns) else { return false };
        if resolved {
            // An exporter whose clock runs ahead dates its runs after this moment. They are what was just resolved too.
            inner.resolved.insert(fingerprint.to_string(), now_ns().max(last_seen_ns));
        } else {
            inner.resolved.remove(fingerprint);
        }
        refresh_issues(&mut inner, std::iter::once(fingerprint));
        // A resolution from before the oldest run held can no longer apply to any run: forget it, or the file would grow
        // for as long as the server is used. One whose issue is merely switched off for now is kept.
        if let Some(oldest) = inner.order.first().map(|(start, _)| *start) {
            inner.resolved.retain(|_, at| *at >= oldest);
        }
        let text = serde_json::to_string(&inner.resolved).unwrap_or_default();
        drop(inner);
        // The change already holds in memory; if it cannot be saved it will not outlive a restart, and that should not pass unseen.
        let path = self.config.dir.join("resolved.json");
        if let Err(error) = write_atomically(&path, &text) {
            eprintln!("vigil: could not save resolved issues to {}: {error}", path.display());
        }
        true
    }

    /// Run regularly: makes appended data durable, drops runs past the age limit, and keeps the log within its limits.
    pub fn maintain(&self) {
        let (max_disk_bytes, max_traces, max_age_ns) = {
            let tuning = self.tuning.read().unwrap();
            (tuning.max_disk_bytes, tuning.max_traces, tuning.max_age_ns)
        };
        let cutoff_ns = max_age_ns.map(|age| now_ns().saturating_sub(age));
        // A lower limit can let go of a great many runs at once, so they leave in turns.
        if excess(&self.inner.read().unwrap(), max_traces, cutoff_ns) > 0 {
            loop {
                let mut inner = self.inner.write().unwrap();
                let over = inner.order.len().saturating_sub(max_traces);
                let aged = cutoff_ns.map_or(0, |cutoff| inner.order.range(..(cutoff, String::new())).take(TURN).count());
                let gone = forget(&mut inner, over.max(aged).min(TURN));
                drop(inner);
                if gone.is_empty() {
                    break;
                }
                drop(gone);
                step_aside();
            }
        }
        let mut trouble = self.sync().err().map(|error| format!("could not sync the log: {error}"));
        let before = max_age_ns.map(|age| std::time::SystemTime::now() - std::time::Duration::from_nanos(age));
        // While a prune is going through the segments none may be deleted under it. The next round sees to the limits.
        if let Ok(_sweeping) = self.sweeping.try_lock() {
            if let Err(error) = self.wal.lock().unwrap().prune(max_disk_bytes, before) {
                trouble.get_or_insert_with(|| format!("could not prune the log: {error}"));
            }
            let lost = self.shelf.take_lost();
            if !lost.is_empty() {
                self.let_go(&lost);
            }
        }
        // This runs several times a second. A disk in trouble is reported when that begins, changes and ends, not each time.
        let mut told = self.trouble.lock().unwrap();
        if *told != trouble {
            match &trouble {
                Some(trouble) => eprintln!("vigil: {trouble}"),
                None => eprintln!("vigil: the log can be synced and pruned again"),
            }
            *told = trouble;
        }
    }

    /// Makes what was appended durable. The disk may take its time over it, so ingest is not kept waiting.
    fn sync(&self) -> std::io::Result<()> {
        let flush = self.wal.lock().unwrap().sync_later()?;
        let result = flush.map_or(Ok(()), |flush| flush());
        if result.is_err() {
            self.wal.lock().unwrap().unsynced();
        }
        result
    }

    /// What is wrong with the log on disk, if anything.
    pub fn trouble(&self) -> Option<String> {
        self.trouble.lock().unwrap().clone()
    }

    /// Run regularly: announces the critical issues that have come up and still stand, in one message. Does nothing
    /// while alerts are off. A message that does not get through is tried again later, for as long as the issue is open.
    pub fn deliver_alerts(&self, now_ns: u64) {
        let Some(url) = self.tuning.read().unwrap().alerts.clone() else { return };
        let due = {
            let inner = self.inner.read().unwrap();
            let due = self.outbox.lock().unwrap().due(&inner, now_ns);
            due
        };
        if due.is_empty() {
            return self.save_outbox();
        }
        let (prints, issues): (Vec<String>, Vec<serde_json::Value>) = due.into_iter().unzip();
        let result = alerts::post(&url, &alerts::message(&issues));
        if let Err(error) = &result {
            eprintln!("vigil: could not announce {} new critical issue(s): {error}", prints.len());
        }
        // The address may have been changed while the old one was being tried; how that went no longer matters.
        if self.tuning.read().unwrap().alerts.as_ref() == Some(&url) {
            self.outbox.lock().unwrap().settle(&prints, result, now_ns);
        }
        self.save_outbox();
    }

    /// Writes down which issues wait to be announced, if that changed since the last time. One that cannot be written is
    /// still announced, unless the server stops first; it is tried again each second.
    fn save_outbox(&self) {
        let mut saved = self.outbox_saved.lock().unwrap();
        let (changes, text) = {
            let outbox = self.outbox.lock().unwrap();
            if outbox.changes == saved.0 {
                return;
            }
            (outbox.changes, outbox.to_text())
        };
        let path = self.config.dir.join(WAITING);
        match write_atomically(&path, &text) {
            Ok(()) => *saved = (changes, None),
            Err(error) => {
                let error = error.to_string();
                if saved.1.as_ref() != Some(&error) {
                    eprintln!("vigil: could not save the alerts that wait to be sent to {}: {error}", path.display());
                }
                saved.1 = Some(error);
            }
        }
    }

    /// The address alerts go to, how many issues wait to be announced, and how the last message went.
    pub fn alerts(&self) -> (Option<String>, usize, Option<Delivery>) {
        let url = self.tuning.read().unwrap().alerts.clone();
        let outbox = self.outbox.lock().unwrap();
        (url, outbox.waiting(), outbox.last.clone())
    }

    /// Saves where new critical issues are announced, or with `None` turns alerts off.
    pub fn set_alerts(&self, url: Option<&str>, by: Option<&str>) -> Result<(), String> {
        if let Some(url) = url {
            alerts::address(url)?;
        }
        let mut settings = self.settings.lock().unwrap();
        let next = Settings { alerts: url.map(|url| Alerts { url: url.to_string() }), ..settings.clone() };
        next.save(&self.config.dir)?;
        *settings = next;
        self.tuning.write().unwrap().alerts = url.map(str::to_string);
        self.outbox.lock().unwrap().clear();
        drop(settings);
        self.save_outbox();
        // The path of a webhook is often its secret, so the trail names only the host.
        self.record("alerts.update", url.map(|url| format!("new critical issues are announced to {}", alerts::host(url))).unwrap_or_else(|| "turned off".into()), by);
        Ok(())
    }

    pub fn disk(&self) -> (usize, u64) {
        self.wal.lock().unwrap().usage()
    }

    pub fn limits(&self) -> Limits {
        self.tuning.read().unwrap().limits.clone()
    }

    pub fn prices(&self) -> Prices {
        self.tuning.read().unwrap().prices.clone()
    }

    /// The retention in force, each limit spelled out whether it was saved or came from the command line.
    pub fn retention(&self) -> Retention {
        let tuning = self.tuning.read().unwrap();
        Retention { max_age_hours: tuning.max_age_ns.map(|ns| ns / HOUR_NS), max_runs: Some(tuning.max_traces), max_disk_mb: Some(tuning.max_disk_bytes / (1024 * 1024)) }
    }

    pub fn intake(&self) -> Intake {
        let rate = self.rate.lock().unwrap();
        let (spans_last_minute, batches_last_minute) = rate.last_minute(now_ns() / 1_000_000_000);
        Intake { spans_last_minute, batches_last_minute, spans_total: rate.spans, batches_total: rate.batches, refused_total: self.refused.load(Ordering::Relaxed) }
    }

    /// The settings as last saved from the Admin page.
    pub fn saved(&self) -> Settings {
        self.settings.lock().unwrap().clone()
    }

    /// Whether an ingest request may come in. With no saved key and no `--key`, ingest is open to anyone who can
    /// reach it. Otherwise the request must carry a key that is one of them: `given` is hashed and compared with
    /// every digest, all of them every time, so the time taken says nothing about which key was near.
    pub fn admits(&self, given: Option<&str>, flag: Option<&str>) -> bool {
        let tuning = self.tuning.read().unwrap();
        if tuning.ingest.is_empty() && flag.is_none() {
            return true;
        }
        let sent = sha256(given.unwrap_or("").as_bytes());
        let mut matched = flag.is_some_and(|flag| same(&sent, &sha256(flag.as_bytes())));
        let mut by = None;
        for (id, expected) in &tuning.ingest {
            if same(&sent, expected) {
                matched = true;
                by = Some(id.clone());
            }
        }
        drop(tuning);
        let matched = matched && given.is_some();
        match by {
            Some(id) if matched => { self.used.lock().unwrap().insert(id, now_ns() / 1_000_000); }
            _ if !matched => { self.refused.fetch_add(1, Ordering::Relaxed); }
            _ => {}
        }
        matched
    }

    /// The saved ingest keys, each with when it last let a request in since this server started.
    pub fn ingest_keys(&self) -> Vec<(SavedKey, Option<u64>)> {
        let keys = self.settings.lock().unwrap().ingest_keys.clone();
        self.with_use(keys)
    }

    fn with_use(&self, keys: Vec<SavedKey>) -> Vec<(SavedKey, Option<u64>)> {
        let used = self.used.lock().unwrap();
        keys.into_iter().map(|key| { let last = used.get(&key.id).copied(); (key, last) }).collect()
    }

    /// Makes an ingest key and saves its digest. The key itself is returned this once and kept nowhere.
    pub fn create_key(&self, name: &str, by: Option<&str>) -> Result<(SavedKey, String), String> {
        key_name(name)?;
        let mut settings = self.settings.lock().unwrap();
        if settings.ingest_keys.len() >= MOST_KEYS {
            return Err(format!("{MOST_KEYS} ingest keys exist already; revoke one first"));
        }
        let (key, secret) = new_key(name, PREFIX);
        let mut next = settings.clone();
        next.ingest_keys.push(key.clone());
        next.save(&self.config.dir)?;
        *settings = next;
        self.tuning.write().unwrap().ingest.push((key.id.clone(), sha256(secret.as_bytes())));
        let first = settings.ingest_keys.len() == 1;
        drop(settings);
        self.record("key.create", format!("{} (ends in {}){}", key.name, key.hint, if first { "; ingest now requires a key" } else { "" }), by);
        Ok((key, secret))
    }

    /// Revokes an ingest key: requests carrying it are refused from now on. `Ok(false)` when there is no such key.
    pub fn revoke_key(&self, id: &str, by: Option<&str>) -> Result<bool, String> {
        let mut settings = self.settings.lock().unwrap();
        let Some(key) = settings.ingest_keys.iter().find(|key| key.id == id).cloned() else { return Ok(false) };
        let mut next = settings.clone();
        next.ingest_keys.retain(|key| key.id != id);
        next.save(&self.config.dir)?;
        *settings = next;
        self.tuning.write().unwrap().ingest.retain(|(known, _)| known != id);
        self.used.lock().unwrap().remove(id);
        let last = settings.ingest_keys.is_empty();
        drop(settings);
        self.record("key.revoke", format!("{} (ends in {}){}", key.name, key.hint, if last { "; no saved keys are left" } else { "" }), by);
        Ok(true)
    }

    /// Everyone who has an admin key of their own.
    pub fn people(&self) -> Vec<Person> {
        self.tuning.read().unwrap().people.clone()
    }

    /// Takes note that a person's key was just used.
    pub fn seen(&self, id: &str) {
        self.used.lock().unwrap().insert(id.to_string(), now_ns() / 1_000_000);
    }

    /// The saved admin keys, each with when it was last used since this server started.
    pub fn admin_keys(&self) -> Vec<(SavedKey, Option<u64>)> {
        let keys = self.settings.lock().unwrap().admin_keys.clone();
        self.with_use(keys)
    }

    /// Makes an admin key for the person called `name`. The key itself is returned this once and kept nowhere.
    pub fn add_person(&self, name: &str, by: Option<&str>) -> Result<(SavedKey, String), Refused> {
        let mut settings = self.settings.lock().unwrap();
        person_name(name, settings.admin_keys.iter().map(|key| key.name.as_str())).map_err(Refused::Conflict)?;
        if settings.admin_keys.len() >= MOST_KEYS {
            return Err(Refused::Conflict(format!("{MOST_KEYS} admin keys exist already; revoke one first")));
        }
        let (key, secret) = new_key(name, ADMIN_PREFIX);
        let mut next = settings.clone();
        next.admin_keys.push(key.clone());
        next.save(&self.config.dir).map_err(Refused::Failed)?;
        *settings = next;
        self.tuning.write().unwrap().people.push(Person { id: key.id.clone(), name: key.name.clone(), digest: sha256(secret.as_bytes()) });
        drop(settings);
        self.record("admin.create", format!("{} (ends in {})", key.name, key.hint), by);
        Ok((key, secret))
    }

    /// Revokes a person's admin key, and with it every sign-in made with it. `Ok(None)` when there is no such key. With
    /// `keep_one` the last is not given up: it is all that stands between the admin API and the network.
    pub fn remove_person(&self, id: &str, keep_one: bool, by: Option<&str>) -> Result<Option<SavedKey>, Refused> {
        let mut settings = self.settings.lock().unwrap();
        let Some(key) = settings.admin_keys.iter().find(|key| key.id == id).cloned() else { return Ok(None) };
        if keep_one && settings.admin_keys.len() == 1 {
            return Err(Refused::Conflict("this is the only admin key, and the server can be reached from the network. Create another first, or start Vigil with VIGIL_ADMIN_KEY".into()));
        }
        let mut next = settings.clone();
        next.admin_keys.retain(|key| key.id != id);
        next.save(&self.config.dir).map_err(Refused::Failed)?;
        *settings = next;
        self.tuning.write().unwrap().people.retain(|person| person.id != id);
        self.used.lock().unwrap().remove(id);
        drop(settings);
        self.record("admin.revoke", format!("{} (ends in {})", key.name, key.hint), by);
        Ok(Some(key))
    }

    /// The most recent admin changes, newest first.
    pub fn audit(&self, limit: usize) -> Vec<Entry> {
        self.audit.lock().unwrap().latest(limit)
    }

    fn record(&self, action: &str, detail: String, by: Option<&str>) {
        self.audit.lock().unwrap().record(now_ns() / 1_000_000, action, detail, by);
    }

    /// Saves new detector limits and judges every run held by them. Nothing changes unless they pass the checks and reach the disk.
    pub fn set_detectors(&self, limits: Limits, by: Option<&str>) -> Result<(), String> {
        limits.validate()?;
        let mut settings = self.settings.lock().unwrap();
        let next = Settings { detectors: Some(limits.clone()), ..settings.clone() };
        next.save(&self.config.dir)?;
        *settings = next;
        let detail = changes(&std::mem::replace(&mut self.tuning.write().unwrap().limits, limits.clone()), &limits);
        drop(settings);
        self.record("detectors.update", detail, by);
        self.judge_again();
        Ok(())
    }

    /// What the detectors found in the runs of the last `hours`, and what they would have found under `proposed`.
    pub fn preview_detectors(&self, proposed: &Limits, hours: u64) -> Result<DetectorPreview, String> {
        proposed.validate()?;
        let limits = self.limits();
        let from = now_ns().saturating_sub(hours.saturating_mul(HOUR_NS));
        let mut out = DetectorPreview {
            hours, runs: 0, flagged_now: 0, flagged_proposed: 0, newly_flagged: Vec::new(), no_longer_flagged: Vec::new(),
            detectors: DETECTORS.iter().map(|d| Flagged { id: d.id, now: 0, proposed: 0 }).collect(),
        };
        let ids: Vec<String> = self.inner.read().unwrap().order.range((from, String::new())..).rev().map(|(_, id)| id.clone()).collect();
        // In turns, newest first: older runs are read from the log, and ingest would wait for all of it.
        for turn in ids.chunks(TURN * hands()) {
            let (tickets, held): (Vec<Ticket>, Vec<Vec<Finding>>) = {
                let inner = self.inner.read().unwrap();
                turn.iter().filter_map(|id| inner.traces.get(id).map(|trace| (Ticket::of(id, trace), trace.findings.clone()))).unzip()
            };
            let judged: Vec<Option<Vec<Finding>>> = if *proposed == limits { tickets.iter().map(|_| None).collect() } else {
                self.fetch(&tickets, |spans| (!spans.is_empty()).then(|| findings(&spans, proposed))).into_iter().map(|judged| judged.ok().flatten()).collect()
            };
            for ((ticket, held), judged) in tickets.iter().zip(&held).zip(&judged) {
                out.runs += 1;
                let after = judged.as_ref().unwrap_or(held);
                for (detector, tally) in DETECTORS.iter().zip(&mut out.detectors) {
                    tally.now += held.iter().any(|f| detector.kinds.contains(&f.kind)) as usize;
                    tally.proposed += after.iter().any(|f| detector.kinds.contains(&f.kind)) as usize;
                }
                let (was, will) = (held.iter().any(|f| f.severity >= 2), after.iter().any(|f| f.severity >= 2));
                out.flagged_now += was as usize;
                out.flagged_proposed += will as usize;
                if will && !was && out.newly_flagged.len() < 5 {
                    out.newly_flagged.push(ticket.id.clone());
                }
                if was && !will && out.no_longer_flagged.len() < 5 {
                    out.no_longer_flagged.push(ticket.id.clone());
                }
            }
            step_aside();
        }
        Ok(out)
    }

    /// Replaces the price table and prices every run held by the new one. The built-in table removes `prices.json`.
    pub fn set_prices(&self, prices: Prices, by: Option<&str>) -> Result<(), String> {
        let settings = self.settings.lock().unwrap();
        let path = self.config.dir.join("prices.json");
        prices.save(&self.config.dir).map_err(|e| format!("could not save {}: {e}", path.display()))?;
        let mut tuning = self.tuning.write().unwrap();
        let detail = if prices == Prices::builtin() { "back to the built-in table".to_string() } else { price_changes(&tuning.prices, &prices) };
        let action = if prices == Prices::builtin() { "prices.reset" } else { "prices.update" };
        tuning.prices = prices;
        drop((tuning, settings));
        self.record(action, detail, by);
        self.judge_again();
        Ok(())
    }

    /// Model names seen in the runs held that the price table has no price for, with how much they were used.
    pub fn unpriced(&self) -> BTreeMap<String, (u64, u64, u64)> {
        let prices = self.prices();
        // Each model with its use, or `None` when it has a price.
        let mut models: BTreeMap<String, Option<(u64, u64, u64)>> = BTreeMap::new();
        let mut from = (0, String::new());
        // In turns: this looks at every call held, and ingest would wait for all of it.
        loop {
            let inner = self.inner.read().unwrap();
            let mut last = None;
            for key in inner.order.range(from..).take(TURN * 10) {
                last = Some(key);
                for call in inner.traces.get(&key.1).into_iter().flat_map(|trace| &trace.summary.calls) {
                    if !models.contains_key(&call.model) {
                        models.insert(call.model.clone(), prices.cost(&call.model, 1, 1, 0, 0).is_none().then_some((0, 0, 0)));
                    }
                    if let Some(Some(used)) = models.get_mut(&call.model) {
                        *used = (used.0 + 1, used.1 + call.input_tokens, used.2 + call.output_tokens);
                    }
                }
            }
            let Some(last) = last else { break };
            from = after(last);
            drop(inner);
            step_aside();
        }
        models.into_iter().filter_map(|(model, used)| Some((model, used?))).collect()
    }

    /// Fills in the limits a request left out with those in force, and checks the result.
    fn whole(&self, retention: &Retention) -> Result<Retention, String> {
        retention.validate()?;
        let current = self.retention();
        Ok(Retention { max_age_hours: retention.max_age_hours, max_runs: retention.max_runs.or(current.max_runs), max_disk_mb: retention.max_disk_mb.or(current.max_disk_mb) })
    }

    /// What `proposed` would remove the moment it was saved: runs, and whole segments from the log.
    pub fn preview_retention(&self, proposed: &Retention) -> Result<(Removal, usize, u64), String> {
        let proposed = self.whole(proposed)?;
        let age = proposed.max_age_hours.map(|hours| hours.saturating_mul(HOUR_NS));
        let before = age.map(|age| std::time::SystemTime::now() - std::time::Duration::from_nanos(age));
        let doomed = self.wal.lock().unwrap().doomed(proposed.max_disk_mb.unwrap_or(u64::MAX).saturating_mul(1024 * 1024), before).map_err(|e| format!("could not read the log: {e}"))?;
        let removal = {
            let inner = self.inner.read().unwrap();
            let count = excess(&inner, proposed.max_runs.unwrap_or(usize::MAX), age.map(|age| now_ns().saturating_sub(age)));
            removal(&inner, count, &doomed.iter().map(|(number, _)| *number as u32).collect())
        };
        Ok((removal, doomed.len(), doomed.iter().map(|d| d.1).sum()))
    }

    /// Saves new retention limits and applies them at once.
    pub fn set_retention(&self, retention: &Retention, by: Option<&str>) -> Result<(), String> {
        let retention = self.whole(retention)?;
        let mut settings = self.settings.lock().unwrap();
        let next = Settings { retention: retention.clone(), ..settings.clone() };
        next.save(&self.config.dir)?;
        let detail = changes(&self.retention(), &retention);
        *settings = next;
        let prices = self.prices();
        *self.tuning.write().unwrap() = Tuning::new(&self.config, &settings, prices);
        drop(settings);
        self.maintain();
        self.record("retention.update", detail, by);
        Ok(())
    }

    fn prune_count(inner: &Inner, prune: &Prune) -> Result<usize, String> {
        match (prune.older_than_hours, prune.keep_newest) {
            (Some(hours), None) if (1..=87_600).contains(&hours) => Ok(excess(inner, usize::MAX, Some(now_ns().saturating_sub(hours * HOUR_NS)))),
            (None, Some(keep)) if keep >= 1 => Ok(excess(inner, keep, None)),
            (Some(_), None) => Err("older_than_hours must be between 1 and 87600".into()),
            (None, Some(_)) => Err("keep_newest must be at least 1".into()),
            _ => Err("give either older_than_hours or keep_newest".into()),
        }
    }

    /// Whether a prune asks for something that can be done.
    pub fn check_prune(&self, prune: &Prune) -> Result<(), String> {
        Self::prune_count(&Inner::default(), prune).map(|_| ())
    }

    /// The runs a prune would remove, without removing them.
    pub fn preview_prune(&self, prune: &Prune) -> Result<Removal, String> {
        let (going, runs_left) = {
            let inner = self.inner.read().unwrap();
            let count = Self::prune_count(&inner, prune)?;
            (inner.order.iter().take(count).map(|(_, id)| id.clone()).collect::<Vec<_>>(), inner.order.len() - count)
        };
        Ok(self.tally(&going, runs_left))
    }

    /// Sums up the runs named, in turns.
    fn tally(&self, ids: &[String], runs_left: usize) -> Removal {
        let mut out = Removal { runs_left, ..Removal::default() };
        for turn in ids.chunks(TURN * 20) {
            let inner = self.inner.read().unwrap();
            turn.iter().for_each(|id| out.add(&inner, id));
            drop(inner);
            step_aside();
        }
        out
    }

    /// Removes runs for good, from the log and from memory, while new ones go on arriving: those are written to a
    /// segment the prune does not touch. Returns what was removed and the log's size before and after.
    pub fn prune(&self, prune: &Prune, by: Option<&str>) -> Result<(Removal, u64, u64), String> {
        self.check_prune(prune)?;
        let _sweeping = self.sweeping.lock().unwrap();
        // Done beforehand so that there is next to nothing left to sync when the segment is closed, which ingest waits for.
        let _ = self.sync();
        let result = self.sweep(prune);
        let _wal = self.wal.lock().unwrap();
        *self.late.lock().unwrap() = None;
        drop(_wal);
        let (removed, before, after) = result?;
        self.record("retention.prune", format!("removed {} ({} runs, {} steps); the log went from {before} to {after} bytes", prune.describe(), removed.runs, removed.spans), by);
        Ok((removed, before, after))
    }

    /// The runs a prune that has begun removes, oldest first, and those it leaves.
    fn sort_out(&self) -> (Vec<String>, HashSet<String>) {
        let (mut going, mut staying) = (Vec::new(), HashSet::new());
        let mut from = (0, String::new());
        loop {
            let turn: Vec<(u64, String)> = self.inner.read().unwrap().order.range(from..).take(TURN * 10).cloned().collect();
            let Some(last) = turn.last() else { break };
            from = after(last);
            let late = self.late.lock().unwrap();
            let Some(late) = late.as_ref() else { break };
            for (start, id) in turn {
                if late.stays(start, &id) { staying.insert(id); } else { going.push(id); }
            }
            step_aside();
        }
        // Runs that changed meanwhile may have been missed or met in the wrong place: they go by where they were.
        let _wal = self.wal.lock().unwrap();
        let late = self.late.lock().unwrap();
        if let Some(late) = late.as_ref() {
            going.retain(|id| !late.touched.contains_key(id));
            for (id, start) in &late.touched {
                staying.remove(id);
                match start {
                    Some(start) if late.stays(*start, id) => { staying.insert(id.clone()); }
                    Some(_) => going.push(id.clone()),
                    None => {}
                }
            }
        }
        (going, staying)
    }

    fn sweep(&self, prune: &Prune) -> Result<(Removal, u64, u64), String> {
        // What goes is settled here, at the moment the closed segments and the new one part ways.
        let (sweep, before) = {
            let mut wal = self.wal.lock().unwrap();
            let before = wal.usage().1;
            let sweep = wal.sweep().map_err(|e| format!("could not start a new log segment, so nothing was removed: {e}"))?;
            let inner = self.inner.read().unwrap();
            let count = Self::prune_count(&inner, prune)?;
            *self.late.lock().unwrap() = Some(Late { first_kept: inner.order.iter().nth(count).cloned(), ..Late::default() });
            (sweep, before)
        };
        let (going, staying) = self.sort_out();
        let removed = self.tally(&going, staying.len());
        let failed = |e: std::io::Error| format!("could not rewrite the log, so nothing was removed: {e}");
        let plan = sweep.prepare(|id| staying.contains(id)).map_err(failed)?;
        sweep.commit(&plan).map_err(failed)?;
        sweep.carry_out(&plan).map_err(|e| format!("the log could not be replaced by the pruned one; that will be finished when Vigil next starts or prunes: {e}"))?;
        for turn in going.chunks(TURN) {
            // With the log held no batch is halfway in, so what was put aside is all that arrived for these runs.
            let wal = self.wal.lock().unwrap();
            let arrived: Vec<(Place, Span)> = match self.late.lock().unwrap().as_mut() {
                Some(late) => turn.iter().filter_map(|id| late.spans.remove(id)).flatten().collect(),
                None => Vec::new(),
            };
            let gone = take_out(&mut self.inner.write().unwrap(), turn);
            if !arrived.is_empty() {
                self.apply(arrived, HashMap::new());
            }
            drop(wal);
            drop(gone);
            step_aside();
        }
        Ok((removed, before, self.disk().1))
    }
}

/// Describes how one price table differs from another, row by row, for the audit trail.
fn price_changes(old: &Prices, new: &Prices) -> String {
    let show = |p: &Price| format!("${} in / ${} out{}{}", p.input, p.output, p.cache_read.map(|c| format!(" / ${c} cached")).unwrap_or_default(), p.cache_write.map(|c| format!(" / ${c} cache write")).unwrap_or_default());
    let mut out = Vec::new();
    for price in new.table() {
        match old.table().iter().find(|o| o.prefix == price.prefix) {
            None => out.push(format!("added {} at {}", price.prefix, show(price))),
            Some(was) if was != price => out.push(format!("{}: {} → {}", price.prefix, show(was), show(price))),
            _ => {}
        }
    }
    for price in old.table() {
        if !new.table().iter().any(|n| n.prefix == price.prefix) {
            out.push(format!("removed {}", price.prefix));
        }
    }
    if out.is_empty() { "saved with no change".into() } else { out.join(", ") }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::path::Path;

    pub fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("vigil-engine-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }
    pub fn config(dir: &Path) -> Config {
        Config { dir: dir.to_path_buf(), max_traces: 1_000, max_memory_bytes: 1 << 30, segment_bytes: crate::wal::SEGMENT_BYTES, max_disk_bytes: 1 << 30, limits: Limits::default() }
    }
    pub fn span(trace: &str, id: &str, parent: Option<&str>, kind: Kind, at: u64) -> Span {
        Span {
            trace_id: trace.into(), span_id: id.into(), parent_id: parent.map(str::to_string), name: id.into(), kind, service: "support-agent".into(),
            start_ns: at, end_ns: at + 1_000_000, error: None, model: None, input_tokens: 0, output_tokens: 0, cached_tokens: 0, cache_write_tokens: 0, tool: None, tool_args: None,
            finish: None, input: None, output: None, attrs: Default::default(), cost: None,
        }
    }
    fn chat(trace: &str, id: &str, at: u64) -> Span {
        Span { model: Some("claude-sonnet-5-6".into()), input_tokens: 1_000_000, output_tokens: 100_000, finish: Some("stop".into()), ..span(trace, id, Some("root"), Kind::Llm, at) }
    }

    #[test]
    fn a_trace_arriving_in_pieces_is_summarised_as_one() {
        let dir = scratch("pieces");
        let engine = Engine::open(config(&dir)).unwrap();
        engine.ingest(vec![chat("t1", "c1", 2_000)]).unwrap();
        engine.ingest(vec![span("t1", "root", None, Kind::Agent, 1_000), chat("t1", "c2", 3_000)]).unwrap();
        let inner = engine.inner.read().unwrap();
        let summary = &inner.traces["t1"].summary;
        assert_eq!((summary.spans, summary.llm_calls, summary.name.as_str()), (3, 2, "root"));
        assert_eq!(summary.start_ns, 1_000);
        // Two calls of 1M input at $2 and 100k output at $10 per million.
        assert!((summary.cost - 6.0).abs() < 1e-9, "cost was {}", summary.cost);
        assert_eq!(inner.order.len(), 1, "the trace is indexed once, under its final start time");
        assert_eq!(inner.order.iter().next().unwrap().0, 1_000);
        drop(inner);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_run_whose_finding_changes_as_more_of_it_arrives_moves_from_one_issue_to_the_other() {
        let dir = scratch("moves");
        let engine = Engine::open(config(&dir)).unwrap();
        engine.ingest(failing_tool("t1", 1_000)).unwrap();
        engine.ingest(failing_tool("t2", 2_000)).unwrap();
        let kinds = |engine: &Engine| { let inner = engine.inner.read().unwrap(); let mut all: Vec<(&str, usize)> = inner.issues.values().map(|i| (i.kind, i.count)).collect(); all.sort_unstable(); all };
        assert_eq!(kinds(&engine), [("tool_swallowed", 2)]);
        // The end of t1 arrives late and says the run failed after all: the tool error was not swallowed.
        engine.ingest(vec![Span { error: Some("gave up".into()), ..span("t1", "root", None, Kind::Agent, 1_000) }]).unwrap();
        assert_eq!(kinds(&engine), [("tool_error", 1), ("tool_swallowed", 1)]);
        engine.ingest(vec![Span { error: Some("gave up".into()), ..span("t2", "root", None, Kind::Agent, 2_000) }]).unwrap();
        assert_eq!(kinds(&engine), [("tool_error", 2)], "an issue with no runs left is gone");
        let inner = engine.inner.read().unwrap();
        let issue = inner.issues.values().next().unwrap();
        assert_eq!((issue.first_seen_ns, issue.last_seen_ns, issue.samples.as_slice()), (1_000, 2_000, &["t2".to_string(), "t1".to_string()][..]));
        drop(inner);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_data_folder_is_used_by_one_store_at_a_time() {
        let dir = scratch("claimed");
        let first = Engine::open(config(&dir)).unwrap();
        first.ingest(vec![chat("t1", "c1", 1)]).unwrap();
        let error = Engine::open(config(&dir)).err().expect("a second store on the same folder");
        assert!(error.contains("in use by another Vigil") && error.contains("--data"), "{error}");
        drop(first);
        assert_eq!(Engine::open(config(&dir)).unwrap().inner.read().unwrap().traces.len(), 1, "free again once the first has stopped");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tokens_an_agent_span_repeats_as_a_total_are_not_counted_twice() {
        let dir = scratch("totals");
        let engine = Engine::open(config(&dir)).unwrap();
        // The agent span reports the usage of the two calls beneath it, as several frameworks do.
        let root = Span { input_tokens: 2_000_000, output_tokens: 200_000, ..span("t1", "root", None, Kind::Agent, 1_000) };
        engine.ingest(vec![root, chat("t1", "c1", 2_000), chat("t1", "c2", 3_000)]).unwrap();
        let inner = engine.inner.read().unwrap();
        let summary = &inner.traces["t1"].summary;
        assert_eq!((summary.input_tokens, summary.output_tokens), (2_000_000, 200_000));
        drop(inner);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_same_span_sent_twice_is_counted_once() {
        let dir = scratch("twice");
        let engine = Engine::open(config(&dir)).unwrap();
        assert_eq!(engine.ingest(vec![chat("t1", "c1", 1)]).unwrap(), 1);
        assert_eq!(engine.ingest(vec![chat("t1", "c1", 1)]).unwrap(), 0);
        let inner = engine.inner.read().unwrap();
        assert_eq!((inner.spans, inner.traces["t1"].summary.llm_calls), (1, 1));
        drop(inner);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn merging_a_batch_replaces_spans_in_place_and_keeps_the_order_of_the_new_ones() {
        let named = |id: &str, name: &str| Span { name: name.into(), ..span("t1", id, None, Kind::Other, 5) };
        let mut held = vec![named("a", "a1"), named("b", "b1")];
        merge(&mut held, vec![named("d", "d1"), named("a", "a2"), named("c", "c1"), named("d", "d2")]);
        assert_eq!(held.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["a2", "b1", "d2", "c1"]);
    }

    #[test]
    fn everything_survives_a_restart() {
        let dir = scratch("restart");
        {
            let engine = Engine::open(config(&dir)).unwrap();
            engine.ingest(vec![span("t1", "root", None, Kind::Agent, 10), chat("t1", "c1", 20)]).unwrap();
            engine.ingest(vec![span("t2", "root", None, Kind::Agent, 30)]).unwrap();
            engine.maintain();
        }
        let engine = Engine::open(config(&dir)).unwrap();
        let inner = engine.inner.read().unwrap();
        assert_eq!((inner.traces.len(), inner.spans), (2, 3));
        assert!(inner.traces["t1"].summary.cost > 0.0, "costs are worked out again on load");
        assert_eq!(engine.replay.spans, 3);
        drop(inner);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn failing_tool(trace: &str, at: u64) -> Vec<Span> {
        let mut tool = span(trace, "tool", Some("root"), Kind::Tool, at + 1);
        tool.tool = Some("lookup_order".into());
        tool.error = Some(format!("order {at} not found"));
        vec![span(trace, "root", None, Kind::Agent, at), tool]
    }

    #[test]
    fn one_problem_on_many_traces_is_one_issue_and_resolving_it_sticks_until_it_recurs() {
        let dir = scratch("issues");
        let engine = Engine::open(config(&dir)).unwrap();
        let recent = now_ns() - 60_000_000_000;
        engine.ingest(failing_tool("t1", recent)).unwrap();
        engine.ingest(failing_tool("t2", recent + 5)).unwrap();
        let fingerprint = {
            let inner = engine.inner.read().unwrap();
            assert_eq!(inner.issues.len(), 1);
            let issue = inner.issues.values().next().unwrap();
            assert_eq!((issue.count, issue.kind, issue.resolved), (2, "tool_swallowed", false));
            assert_eq!(issue.samples, ["t2", "t1"]);
            issue.fingerprint.clone()
        };
        assert!(engine.resolve(&fingerprint, true));
        assert!(engine.inner.read().unwrap().issues[&fingerprint].resolved);
        // It happens again, later than the moment it was resolved: the issue is open once more.
        engine.ingest(failing_tool("t3", now_ns() + 60_000_000_000)).unwrap();
        let inner = engine.inner.read().unwrap();
        assert_eq!((inner.issues[&fingerprint].count, inner.issues[&fingerprint].resolved), (3, false));
        drop(inner);
        assert!(!engine.resolve("no-such-issue", true));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_issue_from_an_exporter_whose_clock_runs_ahead_can_be_resolved() {
        let dir = scratch("ahead");
        let engine = Engine::open(config(&dir)).unwrap();
        let ahead = now_ns() + 120_000_000_000;
        engine.ingest(failing_tool("t1", ahead)).unwrap();
        let fingerprint = engine.inner.read().unwrap().issues.keys().next().unwrap().clone();
        assert!(engine.resolve(&fingerprint, true));
        assert!(engine.inner.read().unwrap().issues[&fingerprint].resolved);
        engine.ingest(failing_tool("t2", ahead + 1)).unwrap();
        assert!(!engine.inner.read().unwrap().issues[&fingerprint].resolved, "a later run with it still reopens it");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn resolutions_no_run_held_could_fall_under_are_forgotten_and_the_rest_are_kept() {
        let dir = scratch("stale");
        let engine = Engine::open(Config { max_traces: 3, ..config(&dir) }).unwrap();
        let fail = |trace: &str, tool: &str, at: u64| {
            let mut spans = failing_tool(trace, at);
            spans[1].tool = Some(tool.into());
            engine.ingest(spans).unwrap();
        };
        let print = |tool: &str| engine.inner.read().unwrap().issues.values().find(|i| i.title.starts_with(tool)).map(|i| i.fingerprint.clone()).unwrap();
        let saved = || -> Vec<String> { let text = std::fs::read_to_string(dir.join("resolved.json")).unwrap(); serde_json::from_str::<HashMap<String, u64>>(&text).unwrap().into_keys().collect() };
        let start = now_ns() + 1_000_000_000_000;
        fail("t1", "old_tool", start);
        let old = print("old_tool");
        engine.resolve(&old, true);
        // Newer runs push the old one out, and with it the last run its resolution was about.
        for (i, tool) in ["a_tool", "b_tool", "c_tool"].iter().enumerate() {
            fail(&format!("n{i}"), tool, start + 10 + i as u64);
        }
        let kept = print("b_tool");
        engine.resolve(&kept, true);
        assert_eq!(saved(), [kept.clone()]);
        // With its detector off an issue is not there to be seen, but the resolution is still needed when it comes back.
        engine.set_detectors(Limits { tool_errors_enabled: false, slow_tool_ms: 1, ..Limits::default() }, None).unwrap();
        engine.ingest(vec![Span { tool: Some("crawl".into()), ..span("n1", "slow", Some("root"), Kind::Tool, start + 20) }]).unwrap();
        engine.resolve(&print("crawl"), true);
        engine.set_detectors(Limits::default(), None).unwrap();
        assert!(engine.inner.read().unwrap().issues[&kept].resolved);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_finding_that_goes_away_when_more_spans_arrive_leaves_no_issue_behind() {
        let dir = scratch("retract");
        let engine = Engine::open(config(&dir)).unwrap();
        engine.ingest(failing_tool("t1", 100)).unwrap();
        assert_eq!(engine.inner.read().unwrap().issues.values().next().unwrap().kind, "tool_swallowed");
        // The retry arrives late: the same tool, succeeding.
        let mut retry = span("t1", "tool2", Some("root"), Kind::Tool, 200);
        retry.tool = Some("lookup_order".into());
        engine.ingest(vec![retry]).unwrap();
        let inner = engine.inner.read().unwrap();
        let kinds: Vec<&str> = inner.issues.values().map(|i| i.kind).collect();
        assert_eq!(kinds, ["tool_retry"], "the swallowed-failure issue must be withdrawn");
        drop(inner);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failed_run_whose_root_has_a_parent_elsewhere_is_not_taken_for_a_success() {
        let dir = scratch("remote");
        let engine = Engine::open(config(&dir)).unwrap();
        // The agent was called by a service that does not report here, so its top span names a parent Vigil never sees.
        let mut spans = failing_tool("t1", 100);
        spans[0].parent_id = Some("caller".into());
        spans[0].error = Some("gave up".into());
        engine.ingest(spans).unwrap();
        let inner = engine.inner.read().unwrap();
        let trace = &inner.traces["t1"];
        assert!(trace.summary.error);
        let kinds: Vec<&str> = trace.findings.iter().map(|f| f.kind).collect();
        assert_eq!(kinds, ["tool_error"], "the run did report its failure, so nothing was swallowed");
        drop(inner);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn memory_is_bounded_and_the_oldest_traces_go_first() {
        let dir = scratch("bound");
        let engine = Engine::open(Config { max_traces: 3, ..config(&dir) }).unwrap();
        for i in 0..5u64 {
            engine.ingest(vec![span(&format!("t{i}"), "root", None, Kind::Agent, i * 10 + 1)]).unwrap();
        }
        let inner = engine.inner.read().unwrap();
        let mut left: Vec<&String> = inner.traces.keys().collect();
        left.sort();
        assert_eq!(left, ["t2", "t3", "t4"]);
        assert_eq!((inner.order.len(), inner.spans), (3, 3));
        drop(inner);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A run of one agent whose root started at `at`, with whatever steps are given.
    fn run(trace: &str, at: u64, mut steps: Vec<Span>) -> Vec<Span> {
        let mut spans = vec![span(trace, "root", None, Kind::Agent, at)];
        spans.append(&mut steps);
        spans
    }
    fn search(trace: &str, id: &str, at: u64) -> Span {
        Span { tool: Some("search".into()), tool_args: Some("{\"q\":\"refund\"}".into()), ..span(trace, id, Some("root"), Kind::Tool, at) }
    }
    fn kinds(engine: &Engine, trace: &str) -> Vec<&'static str> {
        engine.inner.read().unwrap().traces[trace].findings.iter().map(|f| f.kind).collect()
    }
    fn issue_kinds(engine: &Engine) -> Vec<&'static str> {
        let mut kinds: Vec<&str> = engine.inner.read().unwrap().issues.values().map(|i| i.kind).collect();
        kinds.sort_unstable();
        kinds
    }

    #[test]
    fn saved_detector_limits_rejudge_the_runs_held_and_survive_a_restart() {
        let dir = scratch("detectors");
        let now = now_ns();
        {
            let engine = Engine::open(config(&dir)).unwrap();
            engine.ingest(run("twice", now - 5_000_000_000, vec![search("twice", "a", now - 4_000_000_000), search("twice", "b", now - 3_000_000_000)])).unwrap();
            engine.ingest(failing_tool("broken", now - 2_000_000_000)).unwrap();
            assert!(kinds(&engine, "twice").is_empty(), "two identical calls are under the default limit of three");
            assert_eq!(issue_kinds(&engine), ["tool_swallowed"]);

            // Before saving: what the last day would have looked like with a loop at two calls and tool failures off.
            let proposed = Limits { loop_repeats: 2, tool_errors_enabled: false, ..Limits::default() };
            let preview = engine.preview_detectors(&proposed, 24).unwrap();
            assert_eq!((preview.runs, preview.flagged_now, preview.flagged_proposed), (2, 1, 1));
            let moved: Vec<(&str, usize, usize)> = preview.detectors.iter().filter(|d| d.now != d.proposed).map(|d| (d.id, d.now, d.proposed)).collect();
            assert_eq!(moved, [("loop", 0, 1), ("tool_errors", 1, 0)]);
            assert_eq!((preview.newly_flagged, preview.no_longer_flagged), (vec!["twice".to_string()], vec!["broken".to_string()]));
            assert!(kinds(&engine, "twice").is_empty(), "a preview changes nothing");
            assert!(!dir.join("settings.json").exists());

            engine.set_detectors(proposed.clone(), None).unwrap();
            assert_eq!(kinds(&engine, "twice"), ["loop"]);
            assert!(kinds(&engine, "broken").is_empty());
            assert_eq!(issue_kinds(&engine), ["loop"], "the issues follow the findings");
            let inner = engine.inner.read().unwrap();
            assert_eq!((inner.traces["twice"].summary.severity, inner.traces["broken"].summary.findings), (3, 0));
            drop(inner);
            // A run that arrives afterwards is judged by the saved limits too.
            engine.ingest(run("later", now - 1_000_000_000, vec![search("later", "a", now - 900_000_000), search("later", "b", now - 800_000_000)])).unwrap();
            assert_eq!(kinds(&engine, "later"), ["loop"]);

            // Limits that make no sense are refused and leave everything as it was.
            assert!(engine.set_detectors(Limits { loop_repeats: 1, ..Limits::default() }, None).unwrap_err().contains("loop_repeats"));
            assert_eq!(engine.limits(), proposed);
            engine.maintain();
        }
        let engine = Engine::open(config(&dir)).unwrap();
        assert_eq!(engine.limits(), Limits { loop_repeats: 2, tool_errors_enabled: false, ..Limits::default() });
        assert_eq!((kinds(&engine, "twice"), kinds(&engine, "later")), (vec!["loop"], vec!["loop"]));
        assert_eq!(issue_kinds(&engine), ["loop"]);
        let trail = engine.audit(10);
        assert_eq!(trail.len(), 1, "the refused change left no entry");
        assert_eq!((trail[0].action.as_str(), trail[0].detail.as_str()), ("detectors.update", "loop_repeats: 3 → 2, tool_errors_enabled: on → off"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_price_override_changes_what_runs_cost_and_a_reset_restores_it() {
        let dir = scratch("reprice");
        let now = now_ns();
        let cost = |engine: &Engine, trace: &str| engine.inner.read().unwrap().traces[trace].summary.cost;
        {
            let engine = Engine::open(config(&dir)).unwrap();
            // 100k tokens in and 10k out on claude-fable-5: $1.00 + $0.50 at the built-in prices, over the $1 limit.
            let call = |trace: &str, model: &str, at: u64| Span { model: Some(model.into()), input_tokens: 100_000, output_tokens: 10_000, ..chat(trace, "c1", at) };
            engine.ingest(run("priced", now - 5_000_000_000, vec![call("priced", "claude-fable-5-1", now - 4_000_000_000)])).unwrap();
            let local = call("local", "local-llama-3", now - 2_000_000_000);
            engine.ingest(run("local", now - 3_000_000_000, vec![local])).unwrap();
            assert!((cost(&engine, "priced") - 1.5).abs() < 1e-9);
            assert_eq!(kinds(&engine, "priced"), ["cost"]);
            assert!(engine.inner.read().unwrap().traces["local"].summary.unpriced);
            assert_eq!(engine.unpriced().into_iter().collect::<Vec<_>>(), [("local-llama-3".to_string(), (1, 100_000, 10_000))]);

            // Cut the price of one model to a fifth and give the unpriced one a price.
            let mut table = Prices::builtin().table().to_vec();
            for price in table.iter_mut().filter(|p| p.prefix == "claude-fable-5") {
                (price.input, price.output) = (2.0, 10.0);
            }
            table.push(Price { prefix: "local-".into(), input: 0.25, output: 0.5, cache_read: None, cache_write: None });
            engine.set_prices(Prices::from_table(table).unwrap(), None).unwrap();
            assert!((cost(&engine, "priced") - 0.3).abs() < 1e-9, "cost was {}", cost(&engine, "priced"));
            assert!(kinds(&engine, "priced").is_empty(), "under the new price the run is no longer over the cost limit");
            assert!(issue_kinds(&engine).is_empty());
            assert!((cost(&engine, "local") - 0.03).abs() < 1e-9);
            let inner = engine.inner.read().unwrap();
            assert!(!inner.traces["local"].summary.unpriced);
            assert_eq!(inner.traces["local"].spans.iter().flat_map(|spans| spans.iter()).find(|s| s.kind == Kind::Llm).unwrap().cost.map(|c| (c * 1e6).round()), Some(30_000.0));
            drop(inner);
            assert!(engine.unpriced().is_empty());
            engine.maintain();
        }
        {
            // The override is the data folder's prices.json, so it holds after a restart.
            let engine = Engine::open(config(&dir)).unwrap();
            assert!((cost(&engine, "priced") - 0.3).abs() < 1e-9);
            assert!((cost(&engine, "local") - 0.03).abs() < 1e-9);
            engine.set_prices(Prices::builtin(), None).unwrap();
            assert!(!dir.join("prices.json").exists());
            assert!((cost(&engine, "priced") - 1.5).abs() < 1e-9);
            assert_eq!(kinds(&engine, "priced"), ["cost"]);
            assert!(engine.inner.read().unwrap().traces["local"].summary.unpriced);
            let trail = engine.audit(10);
            assert_eq!(trail.iter().map(|e| e.action.as_str()).collect::<Vec<_>>(), ["prices.reset", "prices.update"]);
            assert_eq!(trail[1].detail, "claude-fable-5: $10 in / $50 out → $2 in / $10 out, added local- at $0.25 in / $0.5 out");
        }
        assert!((cost(&Engine::open(config(&dir)).unwrap(), "priced") - 1.5).abs() < 1e-9);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn retention_limits_apply_at_once_and_survive_a_restart() {
        let dir = scratch("retention");
        let now = now_ns();
        let ids = |engine: &Engine| engine.inner.read().unwrap().order.iter().map(|(_, id)| id.clone()).collect::<Vec<_>>();
        {
            let engine = Engine::open(config(&dir)).unwrap();
            for (id, hours_ago) in [("h30", 30), ("h20", 20), ("h10", 10), ("h2", 2), ("h1", 1)] {
                engine.ingest(failing_tool(id, now - hours_ago * HOUR_NS - 60_000_000_000)).unwrap();
            }
            assert_eq!(engine.retention(), Retention { max_age_hours: None, max_runs: Some(1_000), max_disk_mb: Some(1_024) });

            // What a twelve-hour limit would remove, before saving it.
            let twelve = Retention { max_age_hours: Some(12), ..Retention::default() };
            let (removal, segments, bytes) = engine.preview_retention(&twelve).unwrap();
            assert_eq!((removal.runs, removal.spans, removal.runs_left), (2, 4, 3));
            assert_eq!(removal.agents.get("support-agent"), Some(&2));
            assert!(removal.oldest_ms < removal.newest_ms);
            assert_eq!((segments, bytes), (0, 0), "the only segment is the one being written");
            assert_eq!(ids(&engine).len(), 5, "a preview removes nothing");

            engine.set_retention(&twelve, None).unwrap();
            assert_eq!(ids(&engine), ["h10", "h2", "h1"]);
            assert_eq!(engine.inner.read().unwrap().issues.values().next().unwrap().count, 3, "issues stop counting runs that are gone");
            // A run that arrives already too old is not kept.
            engine.ingest(failing_tool("stale", now - 40 * HOUR_NS)).unwrap();
            assert_eq!(ids(&engine).len(), 3);

            let two = Retention { max_age_hours: Some(12), max_runs: Some(2), max_disk_mb: None };
            assert_eq!(engine.preview_retention(&two).unwrap().0.runs, 1);
            engine.set_retention(&two, None).unwrap();
            assert_eq!(ids(&engine), ["h2", "h1"]);
            assert_eq!(engine.retention(), Retention { max_age_hours: Some(12), max_runs: Some(2), max_disk_mb: Some(1_024) });

            assert!(engine.set_retention(&Retention { max_runs: Some(0), ..Retention::default() }, None).unwrap_err().contains("max_runs"));
            assert!(engine.preview_retention(&Retention { max_age_hours: Some(0), ..Retention::default() }).is_err());
            engine.maintain();
        }
        // The log still holds all six runs; the saved limits decide which come back.
        let engine = Engine::open(Config { max_traces: 500, ..config(&dir) }).unwrap();
        assert_eq!(engine.replay.spans, 12);
        assert_eq!(ids(&engine), ["h2", "h1"]);
        assert_eq!(engine.retention().max_runs, Some(2), "the saved limit, not the command line's 500");
        // Lifting the age limit is saved as well.
        engine.set_retention(&Retention { max_age_hours: None, max_runs: Some(2), max_disk_mb: Some(64) }, None).unwrap();
        drop(engine);
        assert_eq!(Engine::open(config(&dir)).unwrap().retention(), Retention { max_age_hours: None, max_runs: Some(2), max_disk_mb: Some(64) });
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_prune_takes_runs_out_of_the_log_for_good() {
        let dir = scratch("prune");
        let now = now_ns();
        {
            let engine = Engine::open(config(&dir)).unwrap();
            for (id, hours_ago) in [("h30", 30), ("h20", 20), ("h10", 10), ("h2", 2)] {
                let big = Span { output: Some("x".repeat(4_000)), ..chat(id, "c1", now - hours_ago * HOUR_NS + 1) };
                engine.ingest(run(id, now - hours_ago * HOUR_NS, vec![big])).unwrap();
            }
            for bad in [Prune::default(), Prune { older_than_hours: Some(1), keep_newest: Some(1) }, Prune { older_than_hours: Some(0), ..Prune::default() }, Prune { keep_newest: Some(0), ..Prune::default() }] {
                assert!(engine.preview_prune(&bad).is_err() && engine.prune(&bad, None).is_err(), "{bad:?}");
            }
            let older = Prune { older_than_hours: Some(15), ..Prune::default() };
            let preview = engine.preview_prune(&older).unwrap();
            assert_eq!((preview.runs, preview.spans, preview.runs_left), (2, 4, 2));
            assert_eq!(engine.inner.read().unwrap().traces.len(), 4, "a preview removes nothing");

            let (removed, before, after) = engine.prune(&older, None).unwrap();
            assert_eq!(removed, preview);
            assert!(after < before * 2 / 3, "the log shrank from {before} to {after}");
            let inner = engine.inner.read().unwrap();
            assert_eq!((inner.traces.len(), inner.spans), (2, 4));
            assert!(inner.traces.contains_key("h10") && inner.traces.contains_key("h2"));
            drop(inner);
            // The log goes on taking runs after it was rewritten.
            engine.ingest(run("new", now - 1_000_000, vec![])).unwrap();
            assert_eq!(engine.audit(1)[0].action, "retention.prune");
            engine.maintain();
        }
        {
            let engine = Engine::open(config(&dir)).unwrap();
            assert_eq!(engine.replay.spans, 5, "the pruned runs are not on disk any more");
            let (removed, _, _) = engine.prune(&Prune { keep_newest: Some(1), ..Prune::default() }, None).unwrap();
            assert_eq!((removed.runs, removed.runs_left), (2, 1));
            assert!((engine.inner.read().unwrap().traces["new"].summary.cost - 0.0).abs() < 1e-12);
        }
        let engine = Engine::open(config(&dir)).unwrap();
        assert_eq!((engine.replay.spans, engine.inner.read().unwrap().traces.len()), (1, 1));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_batch_for_a_run_being_pruned_begins_that_run_anew() {
        let dir = scratch("prune-late");
        let now = now_ns();
        let old = now - 30 * HOUR_NS;
        {
            let engine = Engine::open(config(&dir)).unwrap();
            engine.ingest(run("old", old, vec![chat("old", "c1", old + 1)])).unwrap();
            engine.ingest(run("kept", now - HOUR_NS, vec![])).unwrap();
            // The prune has chosen, and is busy with the closed segments, when these arrive.
            let sweep = engine.wal.lock().unwrap().sweep().unwrap();
            *engine.late.lock().unwrap() = Some(Late { first_kept: Some((now - HOUR_NS, "kept".into())), ..Late::default() });
            engine.ingest(vec![chat("old", "c2", old + 2)]).unwrap();
            engine.ingest(run("kept", now - HOUR_NS, vec![chat("kept", "c3", now - HOUR_NS + 1)])).unwrap();
            engine.ingest(run("new", old - 5, vec![])).unwrap();
            engine.ingest(vec![span("kept", "early", None, Kind::Other, old - 9)]).unwrap();
            let (going, staying) = engine.sort_out();
            assert_eq!((going, staying), (vec!["old".to_string()], HashSet::from(["kept".to_string()])), "a run goes by where it was when the prune began");
            let late = engine.late.lock().unwrap().take().unwrap();
            assert_eq!(late.spans.keys().collect::<Vec<_>>(), ["old"], "only what belongs to a run that is going is put aside");
            drop(sweep);
        }
        std::fs::remove_dir_all(&dir).unwrap();

        // The same from the outside: a run goes on reporting while it is pruned over and over, and what memory holds
        // in the end is what the log holds.
        {
            let engine = Engine::open(config(&dir)).unwrap();
            engine.ingest(run("kept", now - HOUR_NS, vec![])).unwrap();
            std::thread::scope(|scope| {
                let sender = scope.spawn(|| for i in 0..400 {
                    engine.ingest(vec![chat("old", &format!("c{i}"), old + i)]).unwrap();
                });
                while !sender.is_finished() {
                    engine.prune(&Prune { older_than_hours: Some(15), ..Prune::default() }, None).unwrap();
                }
            });
            let held = |engine: &Engine| {
                let inner = engine.inner.read().unwrap();
                let mut ids: Vec<(String, String)> = inner.traces.values().flat_map(|t| t.spans.iter().flat_map(|spans| spans.iter()).map(|s| (s.trace_id.clone(), s.span_id.clone()))).collect();
                ids.sort();
                assert_eq!((ids.len(), inner.traces.len()), (inner.spans, inner.order.len()));
                ids
            };
            let before = held(&engine);
            drop(engine);
            assert_eq!(held(&Engine::open(config(&dir)).unwrap()), before);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ingest_does_not_wait_for_a_prune_of_a_large_log() {
        use std::time::Instant;
        let dir = scratch("prune-flat");
        let now = now_ns();
        let engine = Engine::open(Config { max_traces: 1_000_000, ..config(&dir) }).unwrap();
        // About 130 MB in several segments, every one with runs that go and runs that stay.
        let text = "x".repeat(8_000);
        for batch in 0..160u64 {
            let spans = (0..100u64).map(|i| {
                let (id, hours) = (format!("{batch}-{i}"), if i % 2 == 0 { 30 } else { 2 });
                Span { output: Some(text.clone()), ..span(&id, "root", None, Kind::Agent, now - hours * HOUR_NS + batch * 100 + i) }
            }).collect();
            engine.ingest(spans).unwrap();
        }
        assert!(engine.disk().0 >= 4);
        let (mut waits, mut took) = (Vec::new(), std::time::Duration::ZERO);
        std::thread::scope(|scope| {
            let prune = scope.spawn(|| {
                let start = Instant::now();
                let (removed, before, after) = engine.prune(&Prune { older_than_hours: Some(15), ..Prune::default() }, None).unwrap();
                // A few of the new ones may have arrived before it began.
                assert!(removed.runs == 8_000 && removed.runs_left >= 8_000, "{removed:?}");
                assert!(after < before * 2 / 3);
                start.elapsed()
            });
            while !prune.is_finished() {
                let start = Instant::now();
                engine.ingest(vec![span(&format!("new-{}", waits.len()), "root", None, Kind::Agent, now)]).unwrap();
                waits.push(start.elapsed());
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            took = prune.join().unwrap();
        });
        let slowest = waits.iter().max().unwrap();
        assert!(waits.len() >= 20, "only {} batches got in during a prune of {took:?}", waits.len());
        assert!(*slowest < took / 4, "a batch waited {slowest:?} during a prune of {took:?}");
        drop(engine);
        assert_eq!(Engine::open(Config { max_traces: 1_000_000, ..config(&dir) }).unwrap().inner.read().unwrap().traces.len(), 8_000 + waits.len());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn intake_counts_what_arrived_in_the_last_minute() {
        let mut rate = Rate::default();
        rate.record(1_000, 5);
        rate.record(1_000, 2);
        rate.record(1_030, 4);
        assert_eq!(rate.last_minute(1_030), (11, 3));
        assert_eq!(rate.last_minute(1_059), (11, 3));
        assert_eq!(rate.last_minute(1_060), (4, 1), "a second that is a minute old has dropped out");
        // The slot of second 1,000 is reused sixty seconds later and must not carry the old count along.
        rate.record(1_060, 1);
        assert_eq!(rate.last_minute(1_060), (5, 2));
        assert_eq!((rate.spans, rate.batches), (12, 4));
    }

    #[test]
    fn ingest_is_open_until_a_key_exists_and_a_revoked_key_stops_working() {
        let dir = scratch("keys");
        let (first, second) = {
            let engine = Engine::open(config(&dir)).unwrap();
            assert!(engine.admits(None, None) && engine.admits(Some("anything"), None), "with no keys, ingest is open");
            assert!(engine.create_key("", None).is_err() && engine.create_key(&"n".repeat(61), None).is_err());
            let (first, first_secret) = engine.create_key("production exporter", None).unwrap();
            let (_, second_secret) = engine.create_key("staging", None).unwrap();
            assert_ne!(first_secret, second_secret);
            assert_eq!(first.hint, first_secret[first_secret.len() - 4..]);
            let saved = std::fs::read_to_string(dir.join("settings.json")).unwrap();
            assert!(saved.contains(&first.hash) && !saved.contains(&first_secret), "only the hash is saved");
            assert!(!engine.audit(10).iter().any(|e| e.detail.contains(&first_secret) || e.detail.contains(&first.hash)));

            assert!(engine.admits(Some(&first_secret), None) && engine.admits(Some(&second_secret), None));
            assert!(!engine.admits(None, None) && !engine.admits(Some(""), None) && !engine.admits(Some("guess"), None));
            assert!(!engine.admits(Some(&first_secret[..first_secret.len() - 1]), None));
            assert!(!engine.admits(Some(&first.hash), None), "the stored hash is not a key");
            assert_eq!(engine.intake().refused_total, 5);
            let listed = engine.ingest_keys();
            assert_eq!(listed.iter().map(|(key, used)| (key.name.as_str(), used.is_some())).collect::<Vec<_>>(), [("production exporter", true), ("staging", true)]);

            assert_eq!(engine.revoke_key(&first.id, None), Ok(true));
            assert_eq!(engine.revoke_key(&first.id, None), Ok(false));
            assert!(!engine.admits(Some(&first_secret), None) && engine.admits(Some(&second_secret), None));
            (first_secret, second_secret)
        };
        {
            // Keys hold across a restart, and a key from the command line works beside them.
            let engine = Engine::open(config(&dir)).unwrap();
            assert!(!engine.admits(Some(&first), None) && engine.admits(Some(&second), None) && !engine.admits(None, None));
            assert!(engine.admits(Some("from-the-flag"), Some("from-the-flag")) && engine.admits(Some(&second), Some("from-the-flag")));
            assert!(!engine.admits(Some("from-the-fla"), Some("from-the-flag")));
            let id = engine.ingest_keys()[0].0.id.clone();
            assert_eq!(engine.revoke_key(&id, None), Ok(true));
            assert!(engine.admits(None, None), "with the last key revoked, ingest is open again");
            assert!(!engine.admits(None, Some("from-the-flag")), "unless the command line asked for a key");
            assert_eq!(engine.audit(10).iter().map(|e| e.action.as_str()).collect::<Vec<_>>(), ["key.revoke", "key.revoke", "key.create", "key.create"]);
            assert!(engine.audit(1)[0].detail.ends_with("no saved keys are left"));
        }
        assert!(Engine::open(config(&dir)).unwrap().ingest_keys().is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn resolutions_made_at_the_same_time_are_all_in_the_file() {
        let dir = scratch("together");
        let engine = Engine::open(config(&dir)).unwrap();
        for n in 0..24 {
            engine.ingest(vec![Span { error: Some("down".into()), tool: Some(format!("tool{}", char::from(b'a' + n))), ..span(&format!("t{n}"), "1", None, Kind::Tool, now_ns()) }]).unwrap();
        }
        let prints: Vec<String> = engine.inner.read().unwrap().issues.keys().cloned().collect();
        assert!(prints.len() >= 24);
        std::thread::scope(|scope| for print in &prints {
            let engine = &engine;
            scope.spawn(move || assert!(engine.resolve(print, true)));
        });
        let saved: HashMap<String, u64> = serde_json::from_str(&std::fs::read_to_string(dir.join("resolved.json")).unwrap()).unwrap();
        assert_eq!(saved.len(), prints.len());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_new_data_folder_is_closed_to_other_users_and_an_existing_one_is_left_as_it_is() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |dir: &Path| std::fs::metadata(dir).unwrap().permissions().mode() & 0o777;
        let dir = scratch("private");
        drop(Engine::open(config(&dir)).unwrap());
        assert_eq!(mode(&dir), 0o700);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o750)).unwrap();
        drop(Engine::open(config(&dir)).unwrap());
        assert_eq!(mode(&dir), 0o750);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn trouble_with_the_log_is_remembered_while_it_lasts() {
        let dir = scratch("trouble");
        let engine = Engine::open(config(&dir)).unwrap();
        engine.maintain();
        assert_eq!(engine.trouble(), None);
        engine.break_log();
        engine.maintain();
        assert!(engine.trouble().unwrap().contains("could not sync the log"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_run_s_summary_names_the_worst_of_what_was_found_on_it() {
        let dir = scratch("worst");
        let engine = Engine::open(config(&dir)).unwrap();
        let slow = Span { tool: Some("crawl".into()), end_ns: 60_000_000_000, ..span("t1", "slow", Some("root"), Kind::Tool, 1_000) };
        engine.ingest(vec![span("t1", "root", None, Kind::Agent, 1_000), slow.clone()]).unwrap();
        let worst = |engine: &Engine| { let inner = engine.inner.read().unwrap(); let s = &inner.traces["t1"].summary; (s.worst, s.findings) };
        assert_eq!(worst(&engine), (Some("slow_tool"), 1));
        engine.ingest(vec![Span { tool: Some("mail".into()), error: Some("down".into()), ..span("t1", "bad", Some("root"), Kind::Tool, 2_000) }]).unwrap();
        assert_eq!(worst(&engine), (Some("tool_swallowed"), 2));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Everything that can be asked of a store: each run with its steps, and each issue.
    fn everything(engine: &Engine) -> serde_json::Value {
        let (ids, issues) = {
            let inner = engine.inner.read().unwrap();
            assert_eq!(inner.spans, inner.traces.values().map(|trace| trace.summary.spans).sum::<usize>());
            assert_eq!((inner.order.len(), inner.warm.len()), (inner.traces.len(), inner.traces.values().filter(|trace| trace.spans.is_some()).count()));
            assert_eq!(inner.warm_bytes, inner.warm.values().map(|id| inner.traces[id].weight).sum::<usize>());
            let ids: Vec<String> = inner.order.iter().map(|(_, id)| id.clone()).collect();
            (ids, inner.issues.iter().map(|(print, issue)| (print.clone(), serde_json::to_value(issue).unwrap())).collect::<BTreeMap<_, _>>())
        };
        let runs: Vec<_> = ids.iter().map(|id| {
            let run = engine.run(id).unwrap().unwrap();
            serde_json::json!({ "summary": run.summary, "calls": run.summary.calls, "findings": run.findings, "spans": *run.spans })
        }).collect();
        serde_json::json!({ "runs": runs, "issues": issues })
    }

    /// Two stores that are told the same: one with room for everything in memory, one with room for next to nothing.
    fn roomy_and_tight(label: &str) -> [Config; 2] {
        [("roomy", 1 << 30), ("tight", 20_000)].map(|(which, max_memory_bytes)| Config { max_memory_bytes, segment_bytes: 40_000, ..config(&scratch(&format!("{label}-{which}"))) })
    }
    fn again(config: &Config) -> Config {
        Config { dir: config.dir.clone(), limits: config.limits.clone(), ..*config }
    }

    #[test]
    fn a_store_with_little_memory_gives_the_same_answers_as_one_with_plenty() {
        let configs = roomy_and_tight("same");
        let now = now_ns();
        let mut engines = configs.each_ref().map(|config| Engine::open(again(config)).unwrap());
        let same = |engines: &[Engine; 2], when: &str| {
            let (roomy, tight) = (everything(&engines[0]), everything(&engines[1]));
            assert_eq!(roomy["issues"], tight["issues"], "{when}");
            assert!(roomy["runs"] == tight["runs"], "{when}");
            let (held, warm) = { let inner = engines[1].inner.read().unwrap(); (inner.traces.len(), inner.in_memory()) };
            assert!(warm.0 < held / 3 && warm.1 <= 20_000, "{when}: {warm:?} of {held} runs in memory");
            roomy["runs"].as_array().unwrap().len()
        };
        // Runs that arrive in three pieces among those of others, the last long after the first and some sent twice, in
        // batches that hold parts of several runs.
        let text = "what the customer said ".repeat(8);
        let piece = |n: u64, part: u64| -> Vec<Span> {
            let (id, at) = (format!("run{n:03}"), now - (200 - n) * 60_000_000_000);
            let called = |step: u64| Span { tool: Some(format!("tool{}", n % 3)), tool_args: Some(format!("{{\"n\":{}}}", if n % 5 == 0 { 0 } else { step })), input: Some(text.clone()), ..span(&id, &format!("s{step}"), Some("root"), Kind::Tool, at + step * 1_000) };
            match part {
                0 => vec![called(1), chat(&id, "c1", at + 1_500), called(2)],
                1 => vec![called(3), Span { error: (n % 7 == 0).then(|| "upstream down".into()), ..called(4) }, called(2)],
                _ => vec![span(&id, "root", None, Kind::Agent, at)],
            }
        };
        let send = |engines: &[Engine; 2], from: u64, to: u64| for n in from..to + 40 {
            let batch: Vec<Span> = [(n, 0), (n.wrapping_sub(3), 1), (n.wrapping_sub(40), 2)].into_iter().filter(|(n, _)| (from..to).contains(n)).flat_map(|(n, part)| piece(n, part)).collect();
            let added = engines.each_ref().map(|engine| if batch.is_empty() { 0 } else { engine.ingest(batch.clone()).unwrap() });
            assert_eq!(added[0], added[1], "batch {n}");
        };
        send(&engines, 0, 100);
        assert_eq!(same(&engines, "after ingest"), 100);
        let reopen = |engines: [Engine; 2]| { drop(engines); configs.each_ref().map(|config| Engine::open(again(config)).unwrap()) };
        engines = reopen(engines);
        assert_eq!(same(&engines, "after a restart"), 100);

        for engine in &engines {
            engine.set_detectors(Limits { loop_repeats: 2, context_tokens: 100_000, ..Limits::default() }, None).unwrap();
        }
        same(&engines, "after new detector limits");
        let stricter = Limits { loop_repeats: 4, context_tokens: 2_000_000, ..Limits::default() };
        let previews = engines.each_ref().map(|engine| serde_json::to_value(engine.preview_detectors(&stricter, 24).unwrap()).unwrap());
        assert_eq!(previews[0], previews[1]);
        assert!(previews[0]["detectors"].as_array().unwrap().iter().any(|row| row["now"] != row["proposed"]), "{}", previews[0]);
        for engine in &engines {
            engine.set_prices(Prices::from_table(vec![Price { prefix: "claude-sonnet".into(), input: 1.0, output: 2.0, cache_read: None, cache_write: None }]).unwrap(), None).unwrap();
        }
        same(&engines, "after a new price table");

        // A prune rewrites segments under the runs that stay; what comes in later joins them.
        let removed = engines.each_ref().map(|engine| engine.prune(&Prune { keep_newest: Some(70), ..Prune::default() }, None).unwrap().0);
        assert_eq!((removed[0].runs, &removed[0]), (30, &removed[1]));
        assert_eq!(same(&engines, "after a prune"), 70);
        for n in 40..45 {
            let late = vec![Span { error: Some("too late".into()), ..span(&format!("run{n:03}"), "late", Some("root"), Kind::Tool, now) }];
            engines.iter().for_each(|engine| { engine.ingest(late.clone()).unwrap(); });
        }
        send(&engines, 100, 130);
        engines.iter().for_each(|engine| { engine.prune(&Prune { keep_newest: Some(80), ..Prune::default() }, None).unwrap(); });
        assert_eq!(same(&engines, "after a second prune"), 80);
        engines = reopen(engines);
        assert_eq!(same(&engines, "after a prune and a restart"), 80);

        drop(engines);
        configs.iter().for_each(|config| std::fs::remove_dir_all(&config.dir).unwrap());
    }

    #[test]
    fn runs_leave_with_the_segments_that_hold_them_and_one_cut_in_two_is_judged_by_what_is_left() {
        let configs = roomy_and_tight("lost");
        for config in &configs {
            let now = now_ns();
            let engine = Engine::open(Config { max_disk_bytes: 1 << 20, ..again(config) }).unwrap();
            // One long run begins before the others and ends after them.
            engine.ingest(vec![span("long", "root", None, Kind::Agent, now - 10), chat("long", "first", now - 9)]).unwrap();
            let text = "x".repeat(4_000);
            for n in 0..400 {
                engine.ingest(vec![Span { output: Some(text.clone()), ..span(&format!("run{n:03}"), "root", None, Kind::Agent, now + n) }]).unwrap();
            }
            engine.ingest(vec![chat("long", "last", now - 8)]).unwrap();
            let limits = Retention { max_disk_mb: Some(1), ..Retention::default() };
            let (preview, segments, _) = engine.preview_retention(&limits).unwrap();
            assert!(segments > 0 && preview.runs > 100 && preview.oldest_ms.is_some(), "{preview:?}");
            engine.maintain();
            let held = everything(&engine);
            let runs = held["runs"].as_array().unwrap();
            assert_eq!((runs.len(), preview.runs_left), (401 - preview.runs, 401 - preview.runs), "what the preview said is what happened");
            let long = runs.iter().find(|run| run["summary"]["trace_id"] == "long").expect("part of it is left");
            assert_eq!((long["summary"]["spans"].as_u64(), long["summary"]["llm_calls"].as_u64(), long["spans"][0]["span_id"].as_str()), (Some(1), Some(1), Some("last")));
            assert!(engine.run("run000").unwrap().is_none() && engine.run("run399").unwrap().is_some());
            drop(engine);
            assert!(everything(&Engine::open(again(config)).unwrap()) == held, "a restart finds the same");
            std::fs::remove_dir_all(&config.dir).unwrap();
        }
    }

    #[test]
    fn runs_are_read_judged_added_to_and_pruned_at_the_same_time_without_any_going_missing() {
        let [_, config] = roomy_and_tight("busy");
        let engine = Engine::open(again(&config)).unwrap();
        let now = now_ns();
        let step = |n: u64, part: u64| Span { input: Some("y".repeat(300)), ..span(&format!("run{n:03}"), &format!("s{part}"), (part > 0).then_some("s0"), Kind::Tool, now + n * 1_000 + part) };
        for n in 0..120 {
            engine.ingest(vec![step(n, 0)]).unwrap();
        }
        std::thread::scope(|scope| {
            let sender = scope.spawn(|| for part in 1..6 {
                (0..120).for_each(|n| { engine.ingest(vec![step(n, part)]).unwrap(); });
            });
            scope.spawn(|| for repeats in [2, 3, 4, 5] {
                engine.set_detectors(Limits { loop_repeats: repeats, ..Limits::default() }, None).unwrap();
            });
            scope.spawn(|| for _ in 0..4 {
                engine.prune(&Prune { older_than_hours: Some(1), ..Prune::default() }, None).unwrap();
                engine.prune(&Prune { keep_newest: Some(119), ..Prune::default() }, None).unwrap();
            });
            while !sender.is_finished() {
                for n in (1..120).step_by(7) {
                    let run = engine.run(&format!("run{n:03}")).unwrap().unwrap();
                    assert_eq!(run.spans.len(), run.summary.spans);
                }
            }
        });
        let held = everything(&engine);
        for run in held["runs"].as_array().unwrap().iter().filter(|run| run["summary"]["trace_id"] != "run000") {
            assert_eq!(run["spans"].as_array().unwrap().len(), 6, "{}", run["summary"]);
        }
        drop(engine);
        assert!(everything(&Engine::open(again(&config)).unwrap())["runs"] == held["runs"]);
        std::fs::remove_dir_all(&config.dir).unwrap();
    }
}
