//! The store: every trace in memory behind one lock, backed by the log on disk.

use crate::detect::{detect, Finding, Limits};
use crate::model::{Call, Kind, Span, Summary};
use crate::pricing::Prices;
use crate::wal::{Replay, Wal};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};
use tokio::sync::broadcast;

pub struct Trace {
    pub spans: Vec<Span>,
    pub summary: Summary,
    pub findings: Vec<Finding>,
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
}

pub struct Config {
    pub dir: PathBuf,
    /// Oldest traces are dropped from memory past this many. They stay on disk until pruned.
    pub max_traces: usize,
    /// The log is pruned to this many bytes.
    pub max_disk_bytes: u64,
    pub limits: Limits,
}

pub struct Engine {
    pub inner: RwLock<Inner>,
    wal: Mutex<Wal>,
    pub prices: Prices,
    pub config: Config,
    pub events: broadcast::Sender<String>,
    pub replay: Replay,
    pub started: std::time::Instant,
}

pub fn now_ns() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0)
}

/// The span that stands for the whole run. `spans` must not be empty.
fn root(spans: &[Span]) -> &Span {
    spans.iter().find(|s| s.parent_id.is_none()).or_else(|| {
        // No span without a parent is here, either because it has not arrived yet or because the agent was called
        // from a service that does not report to Vigil: take one whose parent is not in this trace.
        let ids: HashSet<&str> = spans.iter().map(|s| s.span_id.as_str()).collect();
        spans.iter().find(|s| s.parent_id.as_deref().map(|p| !ids.contains(p)).unwrap_or(true))
    }).unwrap_or(&spans[0])
}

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
        input_tokens: spans.iter().map(|s| s.input_tokens).sum(),
        output_tokens: spans.iter().map(|s| s.output_tokens).sum(),
        cost,
        unpriced,
        error: root.error.is_some(),
        error_message: root.error.clone(),
        models,
        severity: findings.iter().map(|f| f.severity).max().unwrap_or(0),
        findings: findings.len(),
        calls,
    }
}

impl Engine {
    /// Opens the data folder and loads everything in the log back into memory.
    pub fn open(config: Config) -> Result<Self, String> {
        let prices = Prices::load(&config.dir)?;
        let mut loaded: Vec<Vec<Span>> = Vec::new();
        let (wal, replay) = Wal::open(&config.dir.join("log"), |batch| loaded.push(batch)).map_err(|e| format!("could not open the log in {}: {e}", config.dir.display()))?;
        let mut inner = Inner::default();
        let resolved = config.dir.join("resolved.json");
        if let Ok(text) = std::fs::read_to_string(&resolved) {
            inner.resolved = serde_json::from_str(&text).unwrap_or_else(|error| {
                eprintln!("vigil: could not read {}, so every issue starts open: {error}", resolved.display());
                Default::default()
            });
        }
        let (events, _) = broadcast::channel(256);
        let engine = Self { inner: RwLock::new(inner), wal: Mutex::new(wal), prices, config, events, replay, started: std::time::Instant::now() };
        for batch in loaded {
            engine.apply(batch, false);
        }
        Ok(engine)
    }

    /// Stores a batch: onto disk first, then into memory. Returns how many spans were new.
    pub fn ingest(&self, spans: Vec<Span>) -> std::io::Result<usize> {
        if spans.is_empty() {
            return Ok(0);
        }
        self.wal.lock().unwrap().append(&spans)?;
        Ok(self.apply(spans, true))
    }

    fn apply(&self, spans: Vec<Span>, announce: bool) -> usize {
        let mut by_trace: BTreeMap<String, Vec<Span>> = BTreeMap::new();
        for mut span in spans {
            span.cost = span.model.as_deref().filter(|_| span.kind == Kind::Llm).and_then(|m| self.prices.cost(m, span.input_tokens, span.output_tokens, span.cached_tokens));
            by_trace.entry(span.trace_id.clone()).or_default().push(span);
        }
        let mut added = 0;
        let mut changed = Vec::new();
        let mut inner = self.inner.write().unwrap();
        for (id, incoming) in by_trace {
            let (mut spans, old_key, old_prints) = match inner.traces.remove(&id) {
                Some(trace) => {
                    let prints: Vec<String> = trace.findings.iter().map(|f| f.fingerprint.clone()).collect();
                    (trace.spans, Some((trace.summary.start_ns, id.clone())), prints)
                }
                None => (Vec::new(), None, Vec::new()),
            };
            let before = spans.len();
            for span in incoming {
                // The same span sent twice (a retried export) replaces the first copy.
                match spans.iter_mut().find(|s| s.span_id == span.span_id) {
                    Some(existing) => *existing = span,
                    None => spans.push(span),
                }
            }
            added += spans.len() - before;
            inner.spans += spans.len() - before;
            spans.sort_by_key(|s| (s.start_ns, s.end_ns));
            // The detectors and the summary must agree on whether the run failed, so both ask the same span.
            let failed = root(&spans).error.is_some();
            let cost: f64 = spans.iter().filter_map(|s| s.cost).sum();
            let findings = detect(&spans, failed, cost, &self.config.limits);
            let summary = summarise(&spans, &findings);

            if let Some(key) = old_key {
                inner.order.remove(&key);
            }
            inner.order.insert((summary.start_ns, id.clone()));
            // Issues: take this trace out of any it no longer has, and put it into those it has now.
            for print in &old_prints {
                if let Some(issue) = inner.issues.get_mut(print) {
                    issue.traces.retain(|(_, trace)| trace != &id);
                }
            }
            let mut seen = HashSet::new();
            for finding in &findings {
                if !seen.insert(finding.fingerprint.clone()) {
                    continue;
                }
                let issue = inner.issues.entry(finding.fingerprint.clone()).or_insert_with(|| Issue {
                    fingerprint: finding.fingerprint.clone(), kind: finding.kind, severity: finding.severity, title: finding.title.clone(), detail: finding.detail.clone(),
                    service: summary.service.clone(), first_seen_ns: summary.start_ns, last_seen_ns: summary.start_ns, count: 0, resolved: false, samples: Vec::new(), traces: BTreeSet::new(),
                });
                issue.traces.insert((summary.start_ns, id.clone()));
                if summary.start_ns >= issue.last_seen_ns {
                    issue.title = finding.title.clone();
                    issue.detail = finding.detail.clone();
                }
                issue.severity = issue.severity.max(finding.severity);
            }
            if announce {
                changed.push(serde_json::to_string(&summary).unwrap_or_default());
            }
            inner.traces.insert(id, Trace { spans, summary, findings });
        }
        // Keep memory bounded: the oldest traces go first.
        while inner.traces.len() > self.config.max_traces {
            let Some(key) = inner.order.iter().next().cloned() else { break };
            inner.order.remove(&key);
            if let Some(trace) = inner.traces.remove(&key.1) {
                inner.spans -= trace.spans.len();
                for finding in &trace.findings {
                    if let Some(issue) = inner.issues.get_mut(&finding.fingerprint) {
                        issue.traces.remove(&key);
                    }
                }
            }
        }
        Self::refresh_issues(&mut inner);
        drop(inner);
        for line in changed.into_iter().take(50) {
            let _ = self.events.send(line);
        }
        added
    }

    fn refresh_issues(inner: &mut Inner) {
        let Inner { issues, resolved, .. } = inner;
        issues.retain(|_, issue| !issue.traces.is_empty());
        for issue in issues.values_mut() {
            issue.count = issue.traces.len();
            issue.first_seen_ns = issue.traces.iter().next().map(|t| t.0).unwrap_or(0);
            issue.last_seen_ns = issue.traces.iter().next_back().map(|t| t.0).unwrap_or(0);
            issue.samples = issue.traces.iter().rev().take(20).map(|t| t.1.clone()).collect();
            issue.resolved = resolved.get(&issue.fingerprint).map(|at| issue.last_seen_ns <= *at).unwrap_or(false);
        }
    }

    /// Marks an issue resolved, or open again. Returns false when there is no such issue.
    pub fn resolve(&self, fingerprint: &str, resolved: bool) -> bool {
        let mut inner = self.inner.write().unwrap();
        if !inner.issues.contains_key(fingerprint) {
            return false;
        }
        if resolved {
            inner.resolved.insert(fingerprint.to_string(), now_ns());
        } else {
            inner.resolved.remove(fingerprint);
        }
        Self::refresh_issues(&mut inner);
        let text = serde_json::to_string(&inner.resolved).unwrap_or_default();
        drop(inner);
        // The change already holds in memory; if it cannot be saved it will not outlive a restart, and that should not pass unseen.
        let path = self.config.dir.join("resolved.json");
        if let Err(error) = write_atomically(&path, &text) {
            eprintln!("vigil: could not save resolved issues to {}: {error}", path.display());
        }
        true
    }

    /// Run regularly: makes appended data durable and keeps the log within its size limit.
    pub fn maintain(&self) {
        let mut wal = self.wal.lock().unwrap();
        if let Err(error) = wal.sync() {
            eprintln!("vigil: could not sync the log: {error}");
        }
        if let Err(error) = wal.prune(self.config.max_disk_bytes) {
            eprintln!("vigil: could not prune the log: {error}");
        }
    }

    pub fn disk(&self) -> (usize, u64) {
        self.wal.lock().unwrap().usage()
    }
}

fn write_atomically(path: &Path, text: &str) -> std::io::Result<()> {
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, text)?;
    std::fs::rename(temporary, path)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("vigil-engine-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }
    pub fn config(dir: &Path) -> Config {
        Config { dir: dir.to_path_buf(), max_traces: 1_000, max_disk_bytes: 1 << 30, limits: Limits::default() }
    }
    pub fn span(trace: &str, id: &str, parent: Option<&str>, kind: Kind, at: u64) -> Span {
        Span {
            trace_id: trace.into(), span_id: id.into(), parent_id: parent.map(str::to_string), name: id.into(), kind, service: "support-agent".into(),
            start_ns: at, end_ns: at + 1_000_000, error: None, model: None, input_tokens: 0, output_tokens: 0, cached_tokens: 0, tool: None, tool_args: None,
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
}
