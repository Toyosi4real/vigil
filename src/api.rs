//! The HTTP surface: OTLP ingest, the query API the dashboard reads, a live event stream, and the dashboard itself.

use crate::compare;
use crate::engine::{now_ns, Engine, Inner, Issue, Run, Trace};
use crate::hist::Histogram;
use crate::inflate::{self, Trouble};
use crate::model::Summary;
use crate::otlp;
use crate::protobuf;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::sync::Arc;
use tokio_stream::wrappers::{BroadcastStream, WatchStream};
use tokio_stream::{Stream, StreamExt};

pub struct App {
    pub engine: Arc<Engine>,
    /// The key given with `--key`. Ingest accepts it beside the keys made on the Admin page.
    pub key: Option<String>,
    pub demo: bool,
    /// The digest of the admin key, when the server was started with one. Admin routes then require it, or the admin
    /// key of a person who has one.
    pub admin: Option<[u8; 32]>,
    /// Whether the server listens on an address other machines can reach.
    pub exposed: bool,
    /// Who may look at the dashboard and its API: everyone, unless read keys were given.
    pub read: crate::signin::Readers,
    /// Turns true when the server is shutting down, so that open event streams end and let it.
    pub stop: tokio::sync::watch::Receiver<bool>,
}

type Shared = State<Arc<App>>;
type Params = Query<HashMap<String, String>>;

pub fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/v1/traces", post(ingest))
        .route("/api/overview", get(overview))
        .route("/api/traces", get(traces))
        .route("/api/traces/{id}", get(trace))
        .route("/api/compare/{id}", get(compare_runs))
        .route("/api/issues", get(issues))
        .route("/api/issues/resolve", post(resolve))
        .route("/api/meta", get(meta))
        .route("/api/stream", get(stream))
        .route("/metrics", get(metrics))
        .route("/api/sign-in", post(crate::signin::sign_in))
        .route("/api/sign-out", post(crate::signin::sign_out))
        .merge(crate::admin::routes(app.clone()))
        .route("/", get(|| async { asset("text/html; charset=utf-8", include_str!("../ui/index.html")) }))
        .route("/app.js", get(|| async { asset("text/javascript; charset=utf-8", include_str!("../ui/app.js")) }))
        .route("/theme.js", get(|| async { asset("text/javascript; charset=utf-8", include_str!("../ui/theme.js")) }))
        .route("/style.css", get(|| async { asset("text/css; charset=utf-8", include_str!("../ui/style.css")) }))
        .route("/sign-in.js", get(|| async { asset("text/javascript; charset=utf-8", include_str!("../ui/sign-in.js")) }))
        .layer(DefaultBodyLimit::max(MOST_SENT))
        .layer(axum::middleware::from_fn_with_state(app.clone(), crate::signin::guard))
        .layer(axum::middleware::from_fn(explain))
        .layer(axum::middleware::map_response(harden))
        .with_state(app)
}

/// Puts refusals that come from the router, before any of the functions below was reached, into the same JSON as the
/// rest: no such address, a method an address does not take, a body too large or not what it should be.
async fn explain(request: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let (method, path) = (request.method().clone(), request.uri().path().to_string());
    let response = next.run(request).await;
    let status = response.status();
    let told = response.headers().get(header::CONTENT_TYPE).is_some_and(|kind| kind == "application/json");
    if told || !(status.is_client_error() || status.is_server_error()) || !(path.starts_with("/api/") || path.starts_with("/v1/")) {
        return response;
    }
    let (parts, body) = response.into_parts();
    let message = match status {
        // An exporter given only the server's address sends these too, and logs the refusal each time.
        StatusCode::NOT_FOUND if matches!(path.as_str(), "/v1/metrics" | "/v1/logs") => {
            let what = &path[4..];
            format!("Vigil takes traces only. Set OTEL_{}_EXPORTER=none to stop sending {what}, or give OTEL_EXPORTER_OTLP_TRACES_ENDPOINT instead of OTEL_EXPORTER_OTLP_ENDPOINT.", what.to_uppercase())
        }
        StatusCode::NOT_FOUND => format!("there is nothing at {path}"),
        StatusCode::METHOD_NOT_ALLOWED => format!("{path} does not take {method}"),
        StatusCode::PAYLOAD_TOO_LARGE => too_large(),
        _ => axum::body::to_bytes(body, 4_096).await.ok().map(|said| String::from_utf8_lossy(&said).into_owned()).filter(|said| !said.is_empty()).unwrap_or_else(|| status.to_string()),
    };
    let mut answer = problem(status, message);
    if let Some(allow) = parts.headers.get(header::ALLOW) {
        answer.headers_mut().insert(header::ALLOW, allow.clone());
    }
    answer
}

/// What the dashboard may load and where it may be shown: its own files and nothing else, in no other site's frame.
/// Trace text is untrusted and is only ever inserted as text; this is the second line behind that. Framing matters
/// because the Admin page acts on a click.
const CONTENT_POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

async fn harden(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_SECURITY_POLICY, header::HeaderValue::from_static(CONTENT_POLICY));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, header::HeaderValue::from_static("nosniff"));
    headers.insert(header::X_FRAME_OPTIONS, header::HeaderValue::from_static("DENY"));
    headers.insert(header::REFERRER_POLICY, header::HeaderValue::from_static("no-referrer"));
    response
}

pub fn asset(kind: &'static str, body: &'static str) -> Response {
    ([(header::CONTENT_TYPE, kind), (header::CACHE_CONTROL, "no-cache")], body).into_response()
}

pub fn problem(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

/// `15m`, `6h`, `7d` and the like, as nanoseconds. Anything unreadable is an hour.
pub fn span_of(text: Option<&String>) -> u64 {
    let text = text.map(String::as_str).unwrap_or("1h");
    // Split before the last character, not the last byte: the text comes straight from the query string.
    let Some((cut, _)) = text.char_indices().next_back() else { return 3_600 * 1_000_000_000 };
    let (digits, unit) = text.split_at(cut);
    let amount: u64 = digits.parse().unwrap_or(1).clamp(1, 10_000);
    let seconds = match unit {
        "m" => 60,
        "h" => 3_600,
        "d" => 86_400,
        _ => return 3_600 * 1_000_000_000,
    };
    amount * seconds * 1_000_000_000
}

/// The token of an `Authorization: Bearer <token>` header. The scheme's name is matched whatever its case, as HTTP
/// defines it, since some exporters and proxies write `bearer`.
pub fn bearer(headers: &HeaderMap) -> Option<&str> {
    let (scheme, token) = headers.get(header::AUTHORIZATION)?.to_str().ok()?.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim_start_matches(' '))
}

/// The most bytes a request may send, and the most a compressed one may unpack to.
pub const MOST_SENT: usize = 16 * 1024 * 1024;
const MOST_UNPACKED: usize = 64 * 1024 * 1024;

/// What is said of a request that sends more.
pub fn too_large() -> String {
    format!("the request is larger than {} MB. Send smaller batches, or compress them with gzip.", MOST_SENT >> 20)
}

/// Why a batch was not taken. Each way in puts it in its own protocol's terms.
#[derive(Debug)]
pub enum Refusal {
    /// It carried no ingest key, or a wrong one.
    Key,
    TooLarge(String),
    /// Compressed in a way Vigil does not read.
    Encoding(String),
    /// Not what it says it is. Sending it again would not help.
    Unreadable(String),
    /// The batch is fine and Vigil could not keep it. The exporter should send it again.
    Later(String),
}

impl Refusal {
    pub fn message(self) -> String {
        match self {
            Refusal::Key => "missing or wrong ingest key".into(),
            Refusal::TooLarge(message) | Refusal::Encoding(message) | Refusal::Unreadable(message) | Refusal::Later(message) => message,
        }
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let status = match self {
            Refusal::Key => StatusCode::UNAUTHORIZED,
            Refusal::TooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,
            Refusal::Encoding(_) => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Refusal::Unreadable(_) => StatusCode::BAD_REQUEST,
            // Of the answers that say so, this is one an OTLP exporter waits and tries again after; on any other it drops the batch.
            Refusal::Later(_) => return ([(header::RETRY_AFTER, "5")], problem(StatusCode::SERVICE_UNAVAILABLE, self.message())).into_response(),
        };
        problem(status, self.message())
    }
}

/// Lets a batch in by its headers. A key is wanted once one exists: given with --key, or made on the Admin page. Until
/// then ingest is open.
pub fn admit(app: &App, headers: &HeaderMap) -> Result<(), Refusal> {
    let given = bearer(headers).or_else(|| headers.get("x-vigil-key").and_then(|v| v.to_str().ok()));
    if app.engine.admits(given, app.key.as_deref()) { Ok(()) } else { Err(Refusal::Key) }
}

/// Undoes the compression named in `header`.
pub fn unpack<'a>(headers: &HeaderMap, header: &str, body: &'a [u8]) -> Result<Cow<'a, [u8]>, Refusal> {
    let encoding = headers.get(header).and_then(|v| v.to_str().ok()).unwrap_or("identity").trim().to_ascii_lowercase();
    match encoding.as_str() {
        "identity" | "" => Ok(Cow::Borrowed(body)),
        "gzip" | "x-gzip" | "deflate" => match tokio::task::block_in_place(|| if encoding == "deflate" { inflate::zlib(body, MOST_UNPACKED) } else { inflate::gzip(body, MOST_UNPACKED) }) {
            Ok(unpacked) => Ok(Cow::Owned(unpacked)),
            Err(Trouble::TooLarge) => Err(Refusal::TooLarge(format!("the body unpacks to more than {} MB. Send smaller batches.", MOST_UNPACKED >> 20))),
            Err(Trouble::Damaged(why)) => Err(Refusal::Unreadable(format!("the {encoding} body could not be unpacked: {why}"))),
        },
        _ => Err(Refusal::Encoding(format!("Vigil reads gzip, deflate and uncompressed requests, not {encoding}. Set OTEL_EXPORTER_OTLP_COMPRESSION=gzip on the exporter."))),
    }
}

pub fn read_protobuf(body: &[u8]) -> Result<Value, Refusal> {
    protobuf::request(body).map_err(|error| Refusal::Unreadable(format!("the body is not an OTLP trace export in protobuf: {error}")))
}

/// Stores the spans of an export, and says how many had to be left out.
pub fn keep(app: &App, export: &Value) -> Result<usize, Refusal> {
    let (spans, skipped) = otlp::parse(export).map_err(Refusal::Unreadable)?;
    tokio::task::block_in_place(|| app.engine.ingest(spans)).map_err(|error| Refusal::Later(format!("could not write to the log: {error}")))?;
    Ok(skipped)
}

/// Why spans were left out of a batch that was taken.
pub const LEFT_OUT: &str = "spans without a trace id, a span id or a start time were skipped";

async fn ingest(State(app): Shared, headers: HeaderMap, body: Bytes) -> Result<Response, Refusal> {
    admit(&app, &headers)?;
    let body = unpack(&headers, "content-encoding", &body)?;
    let protobuf = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).is_some_and(|kind| kind.contains("protobuf"));
    let export = if protobuf { read_protobuf(&body)? } else { serde_json::from_slice(&body).map_err(|error| Refusal::Unreadable(format!("the body is not JSON: {error}")))? };
    let skipped = keep(&app, &export)?;
    // The OTLP success body, in the encoding of the request; rejected spans are reported the way the protocol defines.
    Ok(if protobuf {
        ([(header::CONTENT_TYPE, "application/x-protobuf")], protobuf::response(skipped, LEFT_OUT)).into_response()
    } else if skipped == 0 {
        Json(json!({})).into_response()
    } else {
        Json(json!({ "partialSuccess": { "rejectedSpans": skipped, "errorMessage": LEFT_OUT } })).into_response()
    })
}

#[derive(Default)]
struct Tally {
    traces: u64,
    errors: u64,
    flagged: u64,
    cost: f64,
    tokens_in: u64,
    tokens_out: u64,
    llm_calls: u64,
    latency: Histogram,
}

impl Tally {
    fn add(&mut self, s: &Summary) {
        self.traces += 1;
        self.errors += s.error as u64;
        self.flagged += (s.severity >= 2) as u64;
        self.cost += s.cost;
        self.tokens_in += s.input_tokens;
        self.tokens_out += s.output_tokens;
        self.llm_calls += s.llm_calls as u64;
        self.latency.record((s.duration_ms * 1_000.0) as u64);
    }
    /// Folds another tally into this one; histograms merge exactly, so percentiles stay right.
    fn absorb(&mut self, other: &Tally) {
        self.traces += other.traces;
        self.errors += other.errors;
        self.flagged += other.flagged;
        self.cost += other.cost;
        self.tokens_in += other.tokens_in;
        self.tokens_out += other.tokens_out;
        self.llm_calls += other.llm_calls;
        self.latency.merge(&other.latency);
    }
    fn json(&self) -> Value {
        json!({
            "traces": self.traces, "errors": self.errors, "flagged": self.flagged, "cost": self.cost,
            "tokens_in": self.tokens_in, "tokens_out": self.tokens_out, "llm_calls": self.llm_calls,
            "error_rate": if self.traces == 0 { 0.0 } else { self.errors as f64 / self.traces as f64 },
            "p50_ms": self.latency.quantile(0.5) as f64 / 1_000.0, "p95_ms": self.latency.quantile(0.95) as f64 / 1_000.0,
        })
    }
}

fn matches_service(summary: &Summary, params: &HashMap<String, String>) -> bool {
    params.get("service").filter(|s| !s.is_empty()).map(|s| &summary.service == s).unwrap_or(true)
}

/// The search box: `needle`, already lower-cased, anywhere in the run's name, id, agent, conversation, error, models or the titles
/// of what was found on it (which name the tool or model at fault), whatever their case.
fn matches_text(trace: &Trace, needle: &str) -> bool {
    let summary = &trace.summary;
    summary.name.to_lowercase().contains(needle)
        || summary.trace_id.contains(needle)
        || summary.service.to_lowercase().contains(needle)
        || summary.session.as_deref().is_some_and(|id| id.to_lowercase().contains(needle))
        || summary.error_message.as_deref().map(|m| m.to_lowercase().contains(needle)).unwrap_or(false)
        || summary.models.iter().any(|model| model.to_lowercase().contains(needle))
        || trace.findings.iter().any(|finding| finding.title.to_lowercase().contains(needle))
}

async fn overview(State(app): Shared, Query(params): Params) -> Json<Value> {
    let range = span_of(params.get("range"));
    let now = now_ns();
    let from = now.saturating_sub(range);
    let buckets = 60usize;
    let step = (range / buckets as u64).max(1);
    let inner = app.engine.inner.read().unwrap();

    let mut current = Tally::default();
    let mut previous = Tally::default();
    let mut series: Vec<Tally> = (0..buckets).map(|_| Tally::default()).collect();
    #[derive(Default)]
    struct Model { calls: u64, errors: u64, tokens_in: u64, tokens_out: u64, cost: f64, latency: Histogram }
    let mut models: BTreeMap<String, Model> = BTreeMap::new();
    let mut services: BTreeMap<String, Tally> = BTreeMap::new();

    for (start, id) in inner.order.range((from.saturating_sub(range), String::new())..) {
        let Some(trace) = inner.traces.get(id) else { continue };
        let summary = &trace.summary;
        if !matches_service(summary, &params) {
            continue;
        }
        if *start < from {
            previous.add(summary);
            continue;
        }
        series[(((start - from) / step) as usize).min(buckets - 1)].add(summary);
        services.entry(summary.service.clone()).or_default().add(summary);
        for call in &summary.calls {
            let model = models.entry(call.model.clone()).or_default();
            model.calls += 1;
            model.errors += call.error as u64;
            model.tokens_in += call.input_tokens;
            model.tokens_out += call.output_tokens;
            model.cost += call.cost;
            model.latency.record(call.duration_us);
        }
    }
    // The headline figures are the buckets added together.
    for bucket in &series {
        current.absorb(bucket);
    }
    let mut open: Vec<&Issue> = inner.issues.values().filter(|i| !i.resolved && i.last_seen_ns >= from && matches_issue(i, &params)).collect();
    open.sort_by(|a, b| b.severity.cmp(&a.severity).then(b.count.cmp(&a.count)));

    let mut kpis = current.json();
    kpis["previous"] = previous.json();
    let prices = app.engine.prices();
    Json(json!({
        "from_ns": from.to_string(), "step_ns": step.to_string(), "now_ns": now.to_string(), "kpis": kpis,
        "series": series.iter().enumerate().map(|(i, t)| { let mut v = t.json(); v["t"] = json!(((from + i as u64 * step) / 1_000_000) as u64); v }).collect::<Vec<_>>(),
        "models": models.iter().map(|(name, m)| json!({ "model": name, "calls": m.calls, "errors": m.errors, "tokens_in": m.tokens_in, "tokens_out": m.tokens_out, "cost": m.cost,
            "priced": prices.cost(name, 1, 1, 0, 0).is_some(),
            "p50_ms": m.latency.quantile(0.5) as f64 / 1_000.0, "p95_ms": m.latency.quantile(0.95) as f64 / 1_000.0 })).collect::<Vec<_>>(),
        "services": services.iter().map(|(name, t)| { let mut v = t.json(); v["service"] = json!(name); v }).collect::<Vec<_>>(),
        "open_issues": open.len(),
        "issues": open.iter().take(5).map(|i| issue_json(i, now)).collect::<Vec<_>>(),
    }))
}

fn matches_issue(issue: &Issue, params: &HashMap<String, String>) -> bool {
    params.get("service").filter(|s| !s.is_empty()).map(|s| &issue.service == s).unwrap_or(true)
}

fn issue_json(issue: &Issue, now: u64) -> Value {
    let mut value = serde_json::to_value(issue).unwrap_or_default();
    // Nanosecond stamps do not fit a JavaScript number, so they travel as milliseconds.
    value["first_seen_ms"] = json!(issue.first_seen_ns / 1_000_000);
    value["last_seen_ms"] = json!(issue.last_seen_ns / 1_000_000);
    value["trend"] = json!(issue.trend(now.saturating_sub(24 * 3_600 * 1_000_000_000), 3_600 * 1_000_000_000, 24));
    value.as_object_mut().map(|o| { o.remove("first_seen_ns"); o.remove("last_seen_ns"); });
    value
}

fn summary_json(summary: &Summary) -> Value {
    let mut value = serde_json::to_value(summary).unwrap_or_default();
    value["start_ms"] = json!(summary.start_ns / 1_000_000);
    value.as_object_mut().map(|o| { o.remove("start_ns"); o.remove("end_ns"); });
    value
}

async fn traces(State(app): Shared, Query(params): Params) -> Response {
    let now = now_ns();
    let from = now.saturating_sub(span_of(params.get("range")));
    let limit = params.get("limit").and_then(|v| v.parse().ok()).unwrap_or(100usize).clamp(1, 500);
    // Where the last page ended. A start time alone cannot say that: several runs may have started in the same millisecond.
    let by: Option<fn(&Summary) -> f64> = match params.get("sort").map(String::as_str) {
        Some("duration") => Some(|s| s.duration_ms),
        Some("tokens") => Some(|s| (s.input_tokens + s.output_tokens) as f64),
        Some("cost") => Some(|s| s.cost),
        None | Some("" | "started") => None,
        Some(_) => return problem(StatusCode::BAD_REQUEST, "`sort` must be started, duration, tokens or cost"),
    };
    if let Some(by) = by {
        return largest(&app.engine.inner.read().unwrap(), &params, from, limit, by);
    }
    let after: Option<(u64, String)> = match params.get("cursor").filter(|c| !c.is_empty()) {
        Some(text) => match text.split_once('-').and_then(|(start, id)| Some((start.parse().ok()?, id.to_string()))) {
            Some(key) => Some(key),
            None => return problem(StatusCode::BAD_REQUEST, "`cursor` must be the `next` of an earlier answer"),
        },
        None => None,
    };
    let before = params.get("before").and_then(|v| v.parse::<u64>().ok()).map(|ms| ms.saturating_mul(1_000_000)).unwrap_or(u64::MAX);
    let passes = filter(&params);
    let inner = app.engine.inner.read().unwrap();
    let mut rows = Vec::new();
    let mut matched = 0usize;
    let mut last = None;
    let end = after.into_iter().chain([(before, String::new())]).min().unwrap_or_default();
    for key in inner.order.range((from.min(end.0), String::new())..end).rev() {
        let (start, id) = key;
        if *start < from {
            break;
        }
        let Some(trace) = inner.traces.get(id) else { continue };
        if !passes(trace) {
            continue;
        }
        matched += 1;
        if rows.len() < limit {
            rows.push(summary_json(&trace.summary));
            last = Some(key);
        } else if matched > limit + 2_000 {
            break; // enough to say "more than"
        }
    }
    let next = last.filter(|_| matched > limit).map(|(start, id)| format!("{start}-{id}"));
    page(&inner, &params, json!({ "traces": rows, "matched": matched, "more": matched > limit, "next": next }))
}

/// The filters of the list of runs, as one test.
fn filter(params: &HashMap<String, String>) -> impl Fn(&Trace) -> bool + '_ {
    let needle = params.get("q").map(|q| q.trim().to_lowercase()).filter(|q| !q.is_empty());
    let model = params.get("model").filter(|m| !m.is_empty());
    let status = params.get("status").map(String::as_str).unwrap_or("all");
    let min_ms = params.get("min_ms").and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
    let issue = params.get("issue").filter(|i| !i.is_empty());
    move |trace| {
        let s = &trace.summary;
        matches_service(s, params)
            && model.map(|m| s.models.contains(m)).unwrap_or(true)
            && s.duration_ms >= min_ms
            && match status { "error" => s.error, "flagged" => s.severity >= 2, "ok" => !s.error && s.severity < 2, _ => true }
            && issue.map(|print| trace.findings.iter().any(|f| &f.fingerprint == print)).unwrap_or(true)
            && needle.as_ref().map(|q| matches_text(trace, q)).unwrap_or(true)
    }
}

/// The runs since `from` that pass the filters, largest first by one of their figures and newest first among equals.
/// The cursor counts the runs already given.
fn largest(inner: &Inner, params: &HashMap<String, String>, from: u64, limit: usize, by: fn(&Summary) -> f64) -> Response {
    let skip = match params.get("cursor").filter(|c| !c.is_empty()).map(|c| c.parse::<usize>()) {
        Some(Ok(skip)) => skip,
        Some(Err(_)) => return problem(StatusCode::BAD_REQUEST, "`cursor` must be the `next` of an earlier answer"),
        None => 0,
    };
    let passes = filter(params);
    let mut found: Vec<&Summary> = inner.order.range((from, String::new())..).rev().filter_map(|(_, id)| inner.traces.get(id)).filter(|trace| passes(trace)).map(|trace| &trace.summary).collect();
    found.sort_by(|a, b| by(b).total_cmp(&by(a)));
    let rows: Vec<Value> = found.iter().skip(skip).take(limit).map(|s| summary_json(s)).collect();
    let end = skip + rows.len();
    let more = end < found.len();
    page(inner, params, json!({ "traces": rows, "matched": found.len(), "more": more, "next": more.then(|| end.to_string()) }))
}

fn page(inner: &Inner, params: &HashMap<String, String>, mut answer: Value) -> Response {
    if let Some(print) = params.get("issue").filter(|i| !i.is_empty()) {
        // Which issue the list is of, or null when no run held has it any more.
        answer["issue"] = inner.issues.get(print).map(|i| json!({ "title": i.title, "severity": i.severity, "service": i.service, "resolved": i.resolved, "count": i.count })).unwrap_or(Value::Null);
    }
    Json(answer).into_response()
}

/// A run with its spans. That may take a read from the disk, which the thread is told about.
fn held(engine: &Engine, id: &str, missing: &str) -> Result<Run, Box<Response>> {
    match tokio::task::block_in_place(|| engine.run(id)) {
        Ok(Some(run)) => Ok(run),
        Ok(None) => Err(Box::new(problem(StatusCode::NOT_FOUND, missing))),
        Err(error) => Err(Box::new(problem(StatusCode::INTERNAL_SERVER_ERROR, format!("this run could not be read back from the log: {error}")))),
    }
}

async fn trace(State(app): Shared, Path(id): Path<String>) -> Response {
    let trace = match held(&app.engine, &id.to_lowercase(), "no trace with that id is held") {
        Ok(trace) => trace,
        Err(response) => return *response,
    };
    let origin = trace.summary.start_ns;
    let spans: Vec<Value> = trace.spans.iter().map(|span| {
        let mut value = serde_json::to_value(span).unwrap_or_default();
        // Offsets from the start of the trace in microseconds: small enough for the browser to hold exactly.
        value["offset_us"] = json!((span.start_ns.saturating_sub(origin)) / 1_000);
        value["duration_us"] = json!(span.duration_us());
        value.as_object_mut().map(|o| { o.remove("start_ns"); o.remove("end_ns"); });
        value
    }).collect();
    Json(json!({ "summary": summary_json(&trace.summary), "spans": spans, "findings": trace.findings })).into_response()
}

/// A label's value as Prometheus wants it quoted. Agents name themselves, so anything may be in there.
fn label(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n")
}

/// The state of the server and of each agent's last hour, in the text format Prometheus and its like collect.
async fn metrics(State(app): Shared) -> Response {
    use std::fmt::Write;
    let engine = &app.engine;
    let mut out = String::new();
    let mut family = |name: &str, kind: &str, help: &str, values: Vec<(String, f64)>| {
        let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} {kind}");
        for (labels, value) in values {
            let _ = writeln!(out, "{name}{labels} {value}");
        }
    };
    let (intake, (_, bytes)) = (engine.intake(), engine.disk());
    let plain = |value: f64| vec![(String::new(), value)];
    family("vigil_spans_received_total", "counter", "Spans taken in since the start.", plain(intake.spans_total as f64));
    family("vigil_batches_received_total", "counter", "Export requests taken in since the start.", plain(intake.batches_total as f64));
    family("vigil_requests_refused_total", "counter", "Export requests turned away for a missing or wrong key since the start.", plain(intake.refused_total as f64));
    family("vigil_log_bytes", "gauge", "Size of the log on disk.", plain(bytes as f64));
    family("vigil_log_ok", "gauge", "1 while the log can be written and looked after, 0 when it cannot.", plain(engine.trouble().is_none() as u8 as f64));
    let inner = engine.inner.read().unwrap();
    family("vigil_runs_held", "gauge", "Runs held.", plain(inner.traces.len() as f64));
    family("vigil_spans_held", "gauge", "Spans of the runs held.", plain(inner.spans as f64));
    let (warm, warm_bytes) = inner.in_memory();
    family("vigil_runs_in_memory", "gauge", "Runs whose spans are in memory. Those of the others are read from the log when asked for.", plain(warm as f64));
    family("vigil_span_memory_bytes", "gauge", "About how much memory those spans take up.", plain(warm_bytes as f64));
    let mut open = [0u32; 4];
    for issue in inner.issues.values().filter(|issue| !issue.resolved) {
        open[(issue.severity as usize).min(3)] += 1;
    }
    family("vigil_open_issues", "gauge", "Issues not marked resolved.", [(1, "note"), (2, "warning"), (3, "critical")].map(|(n, word)| (format!("{{severity=\"{word}\"}}"), open[n] as f64)).to_vec());
    let mut agents: BTreeMap<&str, Tally> = BTreeMap::new();
    for (_, id) in inner.order.range((now_ns().saturating_sub(3_600 * 1_000_000_000), String::new())..) {
        if let Some(trace) = inner.traces.get(id) {
            agents.entry(&trace.summary.service).or_default().add(&trace.summary);
        }
    }
    let each = |value: fn(&Tally) -> f64| agents.iter().map(|(name, tally)| (format!("{{agent=\"{}\"}}", label(name)), value(tally))).collect::<Vec<_>>();
    family("vigil_agent_runs_last_hour", "gauge", "Runs started in the last hour.", each(|t| t.traces as f64));
    family("vigil_agent_failed_runs_last_hour", "gauge", "Runs started in the last hour that ended in an error.", each(|t| t.errors as f64));
    family("vigil_agent_flagged_runs_last_hour", "gauge", "Runs started in the last hour with a warning or critical finding.", each(|t| t.flagged as f64));
    family("vigil_agent_cost_dollars_last_hour", "gauge", "What the runs started in the last hour cost, as far as their models have a price.", each(|t| t.cost));
    family("vigil_agent_run_p95_seconds_last_hour", "gauge", "How long the slowest 5% of the runs started in the last hour took at least.", each(|t| t.latency.quantile(0.95) as f64 / 1e6));
    drop(inner);
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")], out).into_response()
}

/// One side of a comparison: the run's summary and its steps.
fn side(trace: &Run, steps: &[compare::Step]) -> Value {
    json!({ "summary": summary_json(&trace.summary), "steps": steps, "healthy": compare::is_healthy(&trace.summary) })
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// "Where did it go wrong?": lines a run up against the most comparable healthy run of the same agent, or against
/// the run named in `with`, and reports the first step at which they part ways.
async fn compare_runs(State(app): Shared, Path(id): Path<String>, Query(params): Params) -> Response {
    let id = id.to_lowercase();
    let picked = params.get("with").filter(|w| !w.is_empty()).map(|w| w.to_lowercase());
    if picked.as_deref() == Some(id.as_str()) {
        return problem(StatusCode::BAD_REQUEST, "a run cannot be compared with itself");
    }
    let subject = match held(&app.engine, &id, "no trace with that id is held") {
        Ok(subject) => subject,
        Err(response) => return *response,
    };
    let subject = &subject;
    let mut notes: Vec<String> = Vec::new();
    let mut a = compare::steps(&subject.spans, &subject.findings);
    let chosen = if picked.is_some() { "picked" } else { "auto" };
    let unrecorded = |which: &str, trace: &Run| format!(
        "{which} has no model call, tool call or retrieval recorded ({} held, none marked as one), so there are no steps to line up. Vigil tells them apart by gen_ai.operation.name, or openinference.span.kind, on each span.",
        plural(trace.spans.len(), "span is", "spans are"));
    if a.is_empty() {
        return Json(json!({ "status": "not_enough", "chosen": chosen, "message": unrecorded("This run", subject), "subject": side(subject, &a) })).into_response();
    }
    if a.len() > compare::MAX_STEPS {
        notes.push(format!("This run has {} steps; only the first {} are compared.", a.len(), compare::MAX_STEPS));
        a.truncate(compare::MAX_STEPS);
    }

    let mut selection = json!(null);
    let mut alternatives: Vec<Value> = Vec::new();
    let other = match &picked {
        Some(other_id) => held(&app.engine, other_id, "no trace with the id given in `with` is held"),
        None => {
            let choice = tokio::task::block_in_place(|| compare::baseline(&app.engine, &subject.summary, &a));
            let Some(best) = choice.ranked.first() else {
                let s = &subject.summary;
                let message = if choice.peers == 0 {
                    format!("No other run of {} doing the same job ({}) is held, so there is nothing to compare this one with.", s.service, s.name)
                } else if choice.healthy == 0 {
                    format!("{} of {} doing the same job, and none of them is healthy, so there is no good run to compare this one with. Any two runs can still be compared by id.", plural(choice.peers, "other run is held", "other runs are held"), s.service)
                } else {
                    format!("{} of {} held, but none has a model or tool call recorded, so there are no steps to line up.", plural(choice.healthy, "healthy run is", "healthy runs are"), s.service)
                };
                return Json(json!({ "status": "no_baseline", "chosen": chosen, "message": message, "subject": side(subject, &a), "selection": { "peers": choice.peers, "healthy": choice.healthy, "unusable": choice.unusable } })).into_response();
            };
            selection = json!({ "peers": choice.peers, "healthy": choice.healthy, "unusable": choice.unusable, "considered": choice.ranked.len(),
                "shared_prefix": best.shared_prefix, "apart_ms": best.apart_ms, "earlier": best.start_ns <= subject.summary.start_ns });
            alternatives = choice.ranked.iter().take(8).map(|c| { let mut v = serde_json::to_value(c).unwrap_or_default(); v["start_ms"] = json!(c.start_ns / 1_000_000); v }).collect();
            held(&app.engine, &best.trace_id, "the run chosen to compare with was removed a moment ago. Try again")
        }
    };
    let other = match other {
        Ok(other) => other,
        Err(response) => return *response,
    };
    let other = &other;
    let mut b = compare::steps(&other.spans, &other.findings);
    if b.is_empty() {
        return Json(json!({ "status": "not_enough", "chosen": chosen, "message": unrecorded("The run to compare with", other), "subject": side(subject, &a), "baseline": side(other, &b) })).into_response();
    }
    if b.len() > compare::MAX_STEPS {
        notes.push(format!("The run compared with has {} steps; only the first {} are compared.", b.len(), compare::MAX_STEPS));
        b.truncate(compare::MAX_STEPS);
    }
    let healthy = compare::is_healthy(&other.summary);
    if picked.is_some() {
        if other.summary.service != subject.summary.service {
            notes.push(format!("These runs come from different agents ({} and {}), so expect them to differ throughout.", subject.summary.service, other.summary.service));
        }
        if !healthy {
            notes.push("The run compared with has a problem of its own, so a difference is not necessarily where this run went wrong.".into());
        }
    }
    if a.iter().chain(&b).any(|s| s.kind == crate::model::Kind::Tool && s.args.is_none()) {
        notes.push("Some tool calls were recorded without their arguments, so a repeated call cannot be told from a new one there.".into());
    }
    if subject.summary.unpriced || other.summary.unpriced {
        notes.push("At least one model here has no price in the table, so the cost difference leaves its calls out.".into());
    }

    let rows = compare::rows(&a, &b);
    let name = if healthy { "the healthy run" } else { "the other run" };
    let divergence = compare::divergence(&rows).map(|at| {
        let (from_a, from_b) = compare::from_row(&rows, at);
        json!({
            "row": at, "kind": rows[at].kind, "why": rows[at].why, "headline": compare::explain(&rows[at], &a, &b, name),
            "after": { "subject": compare::tail(&a, from_a.unwrap_or(a.len())), "baseline": compare::tail(&b, from_b.unwrap_or(b.len())) },
        })
    });
    // Where the two spent the most different amount of time on the same step: the answer when nothing else differs.
    let widest = rows.iter().enumerate()
        .filter_map(|(at, row)| Some((at, a[row.a?].duration_us, b[row.b?].duration_us)))
        .max_by_key(|(_, x, y)| x.abs_diff(*y))
        .map(|(at, x, y)| json!({ "row": at, "subject_us": x, "baseline_us": y }));
    Json(json!({
        "status": "ok", "chosen": chosen, "subject": side(subject, &a), "baseline": side(other, &b), "rows": rows,
        "same": rows.iter().filter(|r| r.kind == "same").count(), "divergence": divergence, "widest": widest,
        "selection": selection, "alternatives": alternatives, "notes": notes,
    })).into_response()
}

async fn issues(State(app): Shared, Query(params): Params) -> Json<Value> {
    let now = now_ns();
    let status = params.get("status").map(String::as_str).unwrap_or("open");
    let inner = app.engine.inner.read().unwrap();
    // Both counts are of the agent asked for, like the list: a tab saying 12 above a list of 3 helps no one.
    let of_agent = || inner.issues.values().filter(|i| matches_issue(i, &params));
    let mut list: Vec<&Issue> = of_agent().filter(|i| match status { "open" => !i.resolved, "resolved" => i.resolved, _ => true }).collect();
    list.sort_by(|a, b| b.severity.cmp(&a.severity).then(b.last_seen_ns.cmp(&a.last_seen_ns)));
    let (open, resolved) = of_agent().fold((0, 0), |(o, r), i| if i.resolved { (o, r + 1) } else { (o + 1, r) });
    Json(json!({ "issues": list.iter().map(|i| issue_json(i, now)).collect::<Vec<_>>(), "open": open, "resolved": resolved }))
}

async fn resolve(State(app): Shared, Json(body): Json<Value>) -> Response {
    let Some(fingerprint) = body.get("fingerprint").and_then(Value::as_str) else {
        return problem(StatusCode::BAD_REQUEST, "expected {\"fingerprint\": \"…\", \"resolved\": true}");
    };
    let resolved = body.get("resolved").and_then(Value::as_bool).unwrap_or(true);
    let engine = app.engine.clone();
    let fingerprint = fingerprint.to_string();
    if tokio::task::block_in_place(move || engine.resolve(&fingerprint, resolved)) {
        Json(json!({ "ok": true })).into_response()
    } else {
        problem(StatusCode::NOT_FOUND, "no such issue")
    }
}

async fn meta(State(app): Shared) -> Json<Value> {
    let (segments, bytes) = app.engine.disk();
    let inner = app.engine.inner.read().unwrap();
    let mut services: Vec<&str> = Vec::new();
    let mut models: Vec<&str> = Vec::new();
    for trace in inner.traces.values() {
        if !services.contains(&trace.summary.service.as_str()) {
            services.push(&trace.summary.service);
        }
        for model in &trace.summary.models {
            if !models.contains(&model.as_str()) {
                models.push(model);
            }
        }
    }
    services.sort_unstable();
    models.sort_unstable();
    let limits = app.engine.limits();
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"), "demo": app.demo, "read_key": !app.read.open(), "services": services, "models": models,
        "traces": inner.traces.len(), "in_memory": inner.in_memory().0, "spans": inner.spans, "segments": segments, "disk_bytes": bytes,
        "uptime_s": app.engine.started.elapsed().as_secs(),
        "log_trouble": app.engine.trouble(),
        "recovered": { "spans": app.engine.replay.spans, "torn_bytes": app.engine.replay.torn_bytes, "damaged_segments": app.engine.replay.damaged_segments },
        "limits": { "loop_repeats": limits.loop_repeats, "slow_tool_ms": limits.slow_tool_ms, "cost_usd": limits.cost_usd, "model_calls": limits.model_calls, "context_tokens": limits.context_tokens },
    }))
}

async fn stream(State(app): Shared) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    // A reader that falls behind skips ahead instead of holding everyone else back.
    let lines = BroadcastStream::new(app.engine.events.subscribe()).filter_map(|message| message.ok().map(Some));
    // A stream never ends by itself, and a graceful shutdown waits for every open response: end it when the server stops.
    let stopped = WatchStream::new(app.stop.clone()).filter_map(|stopping| stopping.then_some(None));
    let events = lines.merge(stopped).map_while(|line| line.map(|line| Ok(Event::default().event("trace").data(line))));
    Sse::new(events).keep_alive(KeepAlive::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::tests::ask;

    #[test]
    fn ranges_are_read_as_nanoseconds() {
        assert_eq!(span_of(Some(&"15m".to_string())), 15 * 60 * 1_000_000_000);
        assert_eq!(span_of(Some(&"7d".to_string())), 7 * 86_400 * 1_000_000_000);
        assert_eq!(span_of(Some(&"nonsense".to_string())), 3_600 * 1_000_000_000);
        assert_eq!(span_of(None), 3_600 * 1_000_000_000);
    }

    #[test]
    fn a_range_that_is_empty_or_not_ascii_falls_back_to_an_hour() {
        for text in ["", "é", "24é", "日"] {
            assert_eq!(span_of(Some(&text.to_string())), 3_600 * 1_000_000_000, "{text:?}");
        }
    }

    #[test]
    fn search_finds_a_run_by_name_agent_error_model_or_finding_whatever_the_case() {
        use crate::engine::tests::{config, scratch, span};
        use crate::model::{Kind, Span};
        let dir = scratch("search");
        let engine = Engine::open(config(&dir)).unwrap();
        let root = Span { name: "Refund Flow".into(), service: "Billing-Agent".into(), error: Some("Upstream Timed Out".into()), ..span("t1", "root", None, Kind::Agent, 1_000) };
        let call = Span { model: Some("Claude-Haiku-5-5".into()), ..span("t1", "call", Some("root"), Kind::Llm, 2_000) };
        let tool = Span { tool: Some("Charge_Card".into()), error: Some("declined".into()), ..span("t1", "tool", Some("root"), Kind::Tool, 3_000) };
        engine.ingest(vec![root, call, tool]).unwrap();
        let inner = engine.inner.read().unwrap();
        let trace = &inner.traces["t1"];
        // The last two: a model the run called, and the tool named in what was found on it.
        for needle in ["refund", "billing-agent", "timed out", "t1", "haiku", "charge_card failed"] {
            assert!(matches_text(trace, needle), "{needle:?} should match");
        }
        assert!(!matches_text(trace, "checkout"));
        drop(inner);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn issues_are_listed_and_counted_for_the_agent_asked_for() {
        use crate::admin::tests::{call, serve};
        use crate::engine::tests::span;
        use crate::model::{Kind, Span};
        let (base, dir, engine) = serve("counts", None, None).await;
        for (id, service, tool) in [("a", "support-agent", "lookup"), ("b", "support-agent", "refund"), ("c", "billing-agent", "invoice")] {
            let failed = Span { service: service.into(), tool: Some(tool.into()), error: Some("down".into()), ..span(id, "tool", Some("root"), Kind::Tool, now_ns()) };
            engine.ingest(vec![Span { service: service.into(), ..span(id, "root", None, Kind::Agent, now_ns() - 1_000) }, failed]).unwrap();
        }
        let refund = { let inner = engine.inner.read().unwrap(); inner.issues.values().find(|i| i.title.contains("refund")).unwrap().fingerprint.clone() };
        assert_eq!(call("POST", format!("{base}/api/issues/resolve"), &[], Some(json!({ "fingerprint": refund }))).await.0, 200);
        for (query, listed, open, resolved) in [("", 2, 2, 1), ("?service=support-agent", 1, 1, 1), ("?service=billing-agent", 1, 1, 0), ("?status=all&service=support-agent", 2, 1, 1)] {
            let (_, answer) = call("GET", format!("{base}/api/issues{query}"), &[], None).await;
            assert_eq!((answer["issues"].as_array().unwrap().len(), answer["open"].as_u64(), answer["resolved"].as_u64()), (listed, Some(open), Some(resolved)), "{query}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn paging_with_the_cursor_visits_every_run_once_even_when_many_started_together() {
        use crate::admin::tests::{call, serve};
        let (base, dir, engine) = serve("paging", None, None).await;
        // Seven runs, five of which started in the same millisecond and two of those in the same nanosecond.
        let at = (now_ns() / 1_000_000 - 5_000) * 1_000_000;
        for (id, start) in [("a", at), ("b", at), ("c", at + 1), ("d", at + 2), ("e", at + 999_999), ("f", at - 1), ("g", at + 1_000_000)] {
            engine.ingest(vec![crate::engine::tests::span(id, "root", None, crate::model::Kind::Agent, start)]).unwrap();
        }
        let (mut seen, mut cursor) = (Vec::new(), String::new());
        loop {
            let (status, page) = call("GET", format!("{base}/api/traces?range=1h&limit=2&cursor={cursor}"), &[], None).await;
            assert_eq!(status, 200);
            seen.extend(page["traces"].as_array().unwrap().iter().map(|t| t["trace_id"].as_str().unwrap().to_string()));
            assert_eq!(page["more"].as_bool().unwrap(), page["next"].is_string(), "there is a cursor exactly while there is more");
            match page["next"].as_str() { Some(next) => cursor = next.to_string(), None => break }
        }
        assert_eq!(seen, ["g", "e", "d", "c", "b", "a", "f"]);
        for bad in ["x", "12", "soon-a"] {
            let (status, answer) = call("GET", format!("{base}/api/traces?cursor={bad}"), &[], None).await;
            assert!(status == 400 && answer["error"].as_str().unwrap().contains("`next`"), "{bad}: {status} {answer}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_open_event_stream_does_not_hold_up_shutdown() {
        use std::io::{Read, Write};
        let dir = std::env::temp_dir().join(format!("vigil-stop-{}-{}", std::process::id(), now_ns()));
        let engine = Arc::new(Engine::open(crate::engine::Config { dir: dir.clone(), max_traces: 10, max_memory_bytes: 1 << 30, segment_bytes: crate::wal::SEGMENT_BYTES, max_disk_bytes: 1 << 20, limits: Default::default() }).unwrap());
        let (stopping, stop) = tokio::sync::watch::channel(false);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Arc::new(App { engine, key: None, demo: false, admin: None, exposed: false, read: Default::default(), stop: stop.clone() });
        let mut asked = stop;
        let server = tokio::spawn(async move { axum::serve(listener, router(app)).with_graceful_shutdown(async move { let _ = asked.wait_for(|s| *s).await; }).await.unwrap() });

        // A dashboard tab: connected to the stream and waiting for events that may never come.
        let mut tab = tokio::task::spawn_blocking(move || {
            let mut socket = std::net::TcpStream::connect(address).unwrap();
            socket.write_all(b"GET /api/stream HTTP/1.1\r\nhost: vigil\r\n\r\n").unwrap();
            let mut head = [0u8; 12];
            socket.read_exact(&mut head).unwrap();
            assert_eq!(&head, b"HTTP/1.1 200");
            socket
        })
        .await
        .unwrap();

        stopping.send(true).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), server).await.expect("the server should stop while a stream is open").unwrap();
        // The tab is told the stream is over rather than left hanging.
        let rest = tokio::task::spawn_blocking(move || { let mut rest = Vec::new(); tab.read_to_end(&mut rest).map(|_| rest) }).await.unwrap();
        assert!(rest.is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two runs of one agent, one of them with a tool that failed: asked over HTTP where the bad one went wrong.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_is_compared_with_a_healthy_one_over_http_and_says_so_when_it_cannot_be() {
        use crate::engine::tests::span;
        use crate::model::{Kind, Span};
        let dir = std::env::temp_dir().join(format!("vigil-compare-{}-{}", std::process::id(), now_ns()));
        let engine = Arc::new(Engine::open(crate::engine::Config { dir: dir.clone(), max_traces: 100, max_memory_bytes: 1 << 30, segment_bytes: crate::wal::SEGMENT_BYTES, max_disk_bytes: 1 << 20, limits: Default::default() }).unwrap());
        let run = |trace: &str, service: &str, at: u64, tools: &[&str], broken: bool| {
            let mut spans = vec![Span { service: service.into(), name: "invoke_agent".into(), end_ns: at + 900_000_000, ..span(trace, "root", None, Kind::Agent, at) }];
            for (i, name) in tools.iter().enumerate() {
                let mut call = Span { tool: Some(name.to_string()), tool_args: Some(format!("{{\"order\":{i}}}")), ..span(trace, &format!("tool{i}"), Some("root"), Kind::Tool, at + 1_000 + i as u64 * 2_000_000) };
                call.error = (broken && i == 1).then(|| "connection refused".to_string());
                spans.push(call);
            }
            spans
        };
        let now = now_ns();
        engine.ingest(run("bad", "support-agent", now - 5_000_000_000, &["lookup_order", "issue_refund", "send_email"], true)).unwrap();
        engine.ingest(run("good", "support-agent", now - 9_000_000_000, &["lookup_order", "issue_refund", "send_email"], false)).unwrap();
        engine.ingest(run("short", "support-agent", now - 7_000_000_000, &["lookup_order"], false)).unwrap();
        engine.ingest(run("alone", "billing-agent", now - 6_000_000_000, &["get_invoice", "apply_credit"], true)).unwrap();
        engine.ingest(vec![span("bare", "root", None, Kind::Agent, now - 4_000_000_000)]).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Arc::new(App { engine, key: None, demo: false, admin: None, exposed: false, read: Default::default(), stop: tokio::sync::watch::channel(false).1 });
        tokio::spawn(async move { axum::serve(listener, router(app)).await.unwrap() });
        let get = |path: &str| {
            let url = format!("{base}{path}");
            async move {
                tokio::task::spawn_blocking(move || {
                    let (status, _, body) = ask("GET", &url, &[], b"");
                    (status, serde_json::from_slice::<Value>(&body).unwrap())
                })
                .await
                .unwrap()
            }
        };

        // Left to choose, Vigil takes the healthy run that made the same calls over the nearer one that did not.
        let (code, found) = get("/api/compare/bad").await;
        assert_eq!((code, found["status"].as_str(), found["chosen"].as_str()), (200, Some("ok"), Some("auto")));
        assert_eq!(found["baseline"]["summary"]["trace_id"], "good");
        assert_eq!(found["baseline"]["healthy"], true);
        assert_eq!((found["selection"]["healthy"].as_u64(), found["selection"]["shared_prefix"].as_u64()), (Some(2), Some(3)));
        assert_eq!(found["selection"]["earlier"], true);
        assert_eq!(found["alternatives"].as_array().unwrap().len(), 2);
        let divergence = &found["divergence"];
        assert_eq!((divergence["row"].as_u64(), divergence["kind"].as_str(), divergence["why"].as_str()), (Some(1), Some("differs"), Some("outcome")));
        assert_eq!(divergence["headline"], "The call to issue_refund failed (connection refused) here. In the healthy run the same step succeeded.");
        assert_eq!((divergence["after"]["subject"]["failed"].as_u64(), divergence["after"]["baseline"]["failed"].as_u64()), (Some(1), Some(0)));
        let rows = found["rows"].as_array().unwrap();
        assert_eq!(rows.iter().map(|r| r["kind"].as_str().unwrap()).collect::<Vec<_>>(), ["same", "differs", "same"]);
        let failed = &found["subject"]["steps"][rows[1]["a"].as_u64().unwrap() as usize];
        assert_eq!((failed["name"].as_str(), failed["outcome"].as_str(), failed["args"].as_str()), (Some("issue_refund"), Some("failed"), Some("{\"order\":1}")));

        // Any two runs can be compared by naming the second; a shorter one leaves the rest as extra steps.
        let (code, picked) = get("/api/compare/bad?with=SHORT").await;
        assert_eq!((code, picked["chosen"].as_str()), (200, Some("picked")));
        assert_eq!(picked["rows"].as_array().unwrap().iter().map(|r| r["kind"].as_str().unwrap()).collect::<Vec<_>>(), ["same", "extra", "extra"]);
        let (_, crossed) = get("/api/compare/bad?with=alone").await;
        assert!(crossed["notes"].as_array().unwrap().iter().any(|n| n.as_str().unwrap().contains("different agents")));
        assert!(crossed["notes"].as_array().unwrap().iter().any(|n| n.as_str().unwrap().contains("problem of its own")));

        // And it says so plainly when there is nothing to compare with, or nothing recorded to compare.
        let (code, lonely) = get("/api/compare/alone").await;
        assert_eq!((code, lonely["status"].as_str()), (200, Some("no_baseline")));
        assert!(lonely["message"].as_str().unwrap().starts_with("No other run of billing-agent"));
        assert!(lonely.get("rows").is_none());
        let (_, bare) = get("/api/compare/bare").await;
        assert_eq!(bare["status"], "not_enough");
        assert!(bare["message"].as_str().unwrap().contains("1 span is held"));
        let (_, against_bare) = get("/api/compare/bad?with=bare").await;
        assert_eq!(against_bare["status"], "not_enough");
        assert_eq!(get("/api/compare/bad?with=bad").await.0, 400);
        assert_eq!(get("/api/compare/bad?with=nowhere").await.0, 404);
        assert_eq!(get("/api/compare/nowhere").await.0, 404);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Starts the real server on a free port and talks to it over HTTP, the way an exporter and a browser would.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_trace_sent_over_http_can_be_read_back_and_survives_a_restart() {
        use crate::engine::{now_ns, Config};
        let dir = std::env::temp_dir().join(format!("vigil-api-{}-{}", std::process::id(), now_ns()));
        let config = || Config { dir: dir.clone(), max_traces: 1_000, max_memory_bytes: 1 << 30, segment_bytes: crate::wal::SEGMENT_BYTES, max_disk_bytes: 1 << 30, limits: Default::default() };
        let serve = |engine: Arc<Engine>| crate::admin::tests::listen(engine, None, Some("secret"));
        let get = |url: String| async move { tokio::task::spawn_blocking(move || serde_json::from_slice::<Value>(&ask("GET", &url, &[], b"").2).unwrap()).await.unwrap() };

        let engine = Arc::new(Engine::open(config()).unwrap());
        let base = serve(engine.clone()).await;
        // A run in which the same tool is called four times with the same arguments, ending a second ago.
        let mut rng = crate::demo::Rng::new(11);
        let end = now_ns() - 1_000_000_000;
        let request = loop {
            let candidate = crate::demo::trace(&mut rng, end, false);
            let (spans, _) = crate::otlp::parse(&candidate).unwrap();
            if crate::detect::detect(&spans, false, 0.0, &Default::default()).iter().any(|f| f.kind == "loop") {
                break candidate;
            }
        };
        let trace_id = request["resourceSpans"][0]["scopeSpans"][0]["spans"][0]["traceId"].as_str().unwrap().to_string();
        let body = request.to_string();

        let (url, sent) = (format!("{base}/v1/traces"), body.clone());
        let statuses = tokio::task::spawn_blocking(move || {
            let (json, key) = (("content-type", "application/json"), ("authorization", "Bearer secret"));
            let no_key = ask("POST", &url, &[json], sent.as_bytes()).0;
            let protobuf = ask("POST", &url, &[("content-type", "application/x-protobuf"), key], b"x").0;
            let packed = |encoding: &str, body: &[u8]| ask("POST", &url, &[json, ("content-encoding", encoding), key], body).0;
            // `{"resourceSpans":[]}` packed by gzip, the same cut short, and an encoding Vigil does not read.
            let whole = inflate::tests::unhex("1f8b08000000000002ffab562a4a2dce2f2d4a4e0d2e48cc2b56b28a8ead050095e3b04c14000000");
            let packed = [packed("gzip", &whole), packed("gzip", &whole[..12]), packed("br", &whole)];
            let garbage = ask("POST", &url, &[json, key], b"{not json").0;
            let good = ask("POST", &url, &[json, key], sent.as_bytes()).0;
            (no_key, protobuf, packed, garbage, good)
        })
        .await
        .unwrap();
        assert_eq!(statuses, (401, 400, [200, 400, 415], 400, 200));

        // The other way to send the key, and a batch in which one span has no ids and one no start time: accepted, with the skipped spans reported.
        let url = format!("{base}/v1/traces");
        let (wrong_key, partial) = tokio::task::spawn_blocking(move || {
            let batch = r#"{"resourceSpans":[{"scopeSpans":[{"spans":[{"name":"no ids"},{"traceId":"ab","spanId":"cd","name":"kept","startTimeUnixNano":"1700000000000000000"},{"traceId":"ab","spanId":"ce","name":"no start time"}]}]}]}"#;
            let wrong_key = ask("POST", &url, &[("x-vigil-key", "guess")], batch.as_bytes()).0;
            let partial = ask("POST", &url, &[("x-vigil-key", "secret")], batch.as_bytes()).2;
            (wrong_key, serde_json::from_slice::<Value>(&partial).unwrap())
        })
        .await
        .unwrap();
        assert_eq!(wrong_key, 401);
        assert_eq!(partial["partialSuccess"]["rejectedSpans"], 2);
        assert!(partial["partialSuccess"]["errorMessage"].as_str().unwrap().contains("start time"));
        assert_eq!(get(format!("{base}/api/traces/ab")).await["summary"]["name"], "kept");

        // The encoding most SDKs use unless told otherwise, answered in kind.
        let url = format!("{base}/v1/traces");
        let (kind, answer) = tokio::task::spawn_blocking(move || {
            let (_, headers, answer) = ask("POST", &url, &[("content-type", "application/x-protobuf"), ("authorization", "Bearer secret")], &protobuf::tests::sample(1_700_000_000_000_000_000));
            (headers["content-type"].to_str().unwrap().to_string(), answer)
        }).await.unwrap();
        assert_eq!((kind.as_str(), answer), ("application/x-protobuf", protobuf::response(1, "spans without a trace id, a span id or a start time were skipped")));
        assert_eq!(get(format!("{base}/api/traces/{}", "ab".repeat(16))).await["spans"][0]["tool"], "lookup_order");

        let list = get(format!("{base}/api/traces?range=1h&status=flagged")).await;
        assert_eq!(list["matched"], 1);
        assert_eq!(list["traces"][0]["trace_id"], trace_id.as_str());
        // An id pasted with the space that was copied along with it is still found.
        assert_eq!(get(format!("{base}/api/traces?range=1h&q=%20{}%0A", trace_id.to_uppercase())).await["matched"], 1);
        // Paging back: only runs that started before the given millisecond, however large the number sent.
        let started = list["traces"][0]["start_ms"].as_u64().unwrap();
        assert_eq!(get(format!("{base}/api/traces?range=1h&before={started}")).await["matched"], 0);
        assert_eq!(get(format!("{base}/api/traces?range=1h&before={}", started + 1)).await["matched"], 1);
        assert_eq!(get(format!("{base}/api/traces?range=1h&before={}", u64::MAX)).await["matched"], 1);
        let detail = get(format!("{base}/api/traces/{trace_id}")).await;
        assert!(detail["spans"].as_array().unwrap().len() >= 9);
        assert!(detail["findings"].as_array().unwrap().iter().any(|f| f["kind"] == "loop"));
        let overview = get(format!("{base}/api/overview?range=1h")).await;
        assert_eq!(overview["kpis"]["traces"], 1);
        assert!(overview["kpis"]["cost"].as_f64().unwrap() > 0.0);
        let issues = get(format!("{base}/api/issues?status=open")).await;
        assert!(issues["open"].as_u64().unwrap() >= 1);
        // The runs of one issue come with the issue's name, and a list of all runs with none.
        let looped = issues["issues"].as_array().unwrap().iter().find(|i| i["kind"] == "loop").unwrap();
        let print = looped["fingerprint"].as_str().unwrap().replace('|', "%7C").replace(' ', "%20");
        let of_issue = get(format!("{base}/api/traces?range=1h&issue={print}")).await;
        assert_eq!((of_issue["matched"].as_u64(), &of_issue["issue"]["title"], of_issue["issue"]["count"].as_u64()), (Some(1), &looped["title"], Some(1)));
        assert!(list.get("issue").is_none());
        assert!(get(format!("{base}/api/traces?range=1h&issue=gone")).await["issue"].is_null());

        // Every answer, page or data, says what the browser may load beside it and that no other site may frame it.
        let (page, data) = tokio::task::spawn_blocking({
            let base = base.clone();
            move || (ask("GET", &base, &[], b"").1, ask("GET", &format!("{base}/api/meta"), &[], b"").1)
        }).await.unwrap();
        for headers in [&page, &data] {
            let policy = headers["content-security-policy"].to_str().unwrap();
            assert!(policy.contains("script-src 'self'") && policy.contains("frame-ancestors 'none'") && !policy.contains("unsafe"), "{policy}");
            assert_eq!((&headers["x-content-type-options"], &headers["x-frame-options"]), (&"nosniff".parse::<header::HeaderValue>().unwrap(), &"DENY".parse().unwrap()));
        }

        // Stop, reopen the same folder, and the run is still there.
        engine.maintain();
        drop(engine);
        let again = crate::admin::tests::restart(&base, &dir).await;
        assert!(again.replay.spans >= 9);
        let base = serve(again).await;
        let detail = get(format!("{base}/api/traces/{trace_id}")).await;
        assert_eq!(detail["summary"]["trace_id"], trace_id.as_str());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_batch_that_cannot_be_written_is_answered_so_that_the_exporter_sends_it_again() {
        use crate::admin::tests::{call, serve};
        let (base, dir, engine) = serve("unwritable", None, None).await;
        engine.break_log();
        let body = json!({ "resourceSpans": [{ "scopeSpans": [{ "spans": [{ "traceId": "ab", "spanId": "01", "startTimeUnixNano": now_ns().to_string() }] }] }] });
        let (status, answer) = call("POST", format!("{base}/v1/traces"), &[], Some(body)).await;
        assert!(status == 503 && answer["error"].as_str().unwrap().contains("could not write to the log"), "{status} {answer}");
        assert!(engine.inner.read().unwrap().traces.is_empty(), "what is not on disk is not shown either");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn every_refusal_is_json_that_says_what_was_wrong_even_when_no_handler_was_reached() {
        use crate::admin::tests::{call, serve};
        let (base, dir, _engine) = serve("refusals", None, None).await;
        for (method, path, body, status, said) in [
            ("GET", "/api/nowhere", None, 404, "nothing at /api/nowhere"),
            ("POST", "/v1/metrics", Some(json!({})), 404, "OTEL_METRICS_EXPORTER=none"),
            ("POST", "/v1/logs", Some(json!({})), 404, "OTEL_LOGS_EXPORTER=none"),
            ("GET", "/v1/traces", None, 405, "/v1/traces does not take GET"),
            ("POST", "/api/issues/resolve", None, 415, "application/json"),
            ("POST", "/v1/traces", Some(json!("x".repeat(MOST_SENT))), 413, "larger than 16 MB"),
            ("GET", "/api/traces/none", None, 404, "no trace with that id"),
        ] {
            let (code, answer) = call(method, format!("{base}{path}"), &[], body).await;
            assert!(code == status && answer["error"].as_str().is_some_and(|error| error.contains(said)), "{method} {path}: {code} {answer}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn runs_can_be_listed_by_their_largest_figure_a_page_at_a_time() {
        use crate::admin::tests::{call, serve};
        use crate::engine::tests::span;
        use crate::model::{Kind, Span};
        let (base, dir, engine) = serve("sorted", None, None).await;
        let now = now_ns();
        for (n, ms) in [30u64, 10, 50, 20, 50].into_iter().enumerate() {
            let at = now - 1_000_000_000 + n as u64;
            engine.ingest(vec![Span { end_ns: at + ms * 1_000_000, ..span(&format!("t{n}"), "1", None, Kind::Agent, at) }]).unwrap();
        }
        let ask = |query: String| { let url = format!("{base}/api/traces?range=1h{query}"); async move { call("GET", url, &[], None).await } };
        let ids = |answer: &Value| answer["traces"].as_array().unwrap().iter().map(|t| t["trace_id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        let (_, first) = ask("&sort=duration&limit=3".into()).await;
        assert_eq!((ids(&first), &first["matched"], &first["more"]), (vec!["t4".into(), "t2".into(), "t0".into()], &json!(5), &json!(true)));
        let (_, second) = ask(format!("&sort=duration&limit=3&cursor={}", first["next"].as_str().unwrap())).await;
        assert_eq!((ids(&second), &second["next"]), (vec!["t3".into(), "t1".into()], &Value::Null));
        assert_eq!(ids(&ask("&sort=started".into()).await.1)[0], "t4");
        assert_eq!((ask("&sort=name".into()).await.0, ask("&sort=cost&cursor=x-y".into()).await.0), (400, 400));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_metrics_page_can_be_collected_and_survives_any_agent_s_name() {
        use crate::admin::tests::serve;
        use crate::engine::tests::span;
        use crate::model::{Kind, Span};
        let (base, dir, engine) = serve("metrics", None, None).await;
        let at = now_ns() - 1_000_000;
        engine.ingest(vec![Span { service: "say \"hi\"\\\n".into(), error: Some("gave up".into()), ..span("t1", "1", None, Kind::Agent, at) }]).unwrap();
        let text = tokio::task::spawn_blocking(move || String::from_utf8(ask("GET", &format!("{base}/metrics"), &[], b"").2).unwrap()).await.unwrap();
        for line in ["vigil_runs_held 1", "vigil_spans_received_total 1", "vigil_log_ok 1", "vigil_open_issues{severity=\"critical\"} 0", r#"vigil_agent_failed_runs_last_hour{agent="say \"hi\"\\\n"} 1"#] {
            assert!(text.lines().any(|l| l == line), "{line} is not in\n{text}");
        }
        for line in text.lines().filter(|l| !l.starts_with('#')) {
            assert!(line.rsplit_once(' ').is_some_and(|(_, value)| value.parse::<f64>().is_ok()), "{line}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_runs_of_a_conversation_are_found_by_its_id() {
        use crate::admin::tests::{call, serve};
        use crate::engine::tests::span;
        use crate::model::{Kind, Span};
        let (base, dir, engine) = serve("session", None, None).await;
        let at = now_ns() - 1_000_000_000;
        for (trace, session) in [("t1", Some("Chat-77")), ("t2", Some("Chat-78")), ("t3", Some("Chat-77")), ("t4", None)] {
            let attrs = session.map(|id| ("gen_ai.conversation.id".to_string(), id.to_string())).into_iter().collect();
            engine.ingest(vec![span(trace, "1", None, Kind::Agent, at), Span { attrs, ..span(trace, "2", Some("1"), Kind::Llm, at + 1) }]).unwrap();
        }
        let (_, found) = call("GET", format!("{base}/api/traces?range=1h&q=chat-77"), &[], None).await;
        assert_eq!((&found["matched"], &found["traces"][0]["session"]), (&json!(2), &json!("Chat-77")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
