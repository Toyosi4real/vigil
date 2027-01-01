//! The admin API behind the Admin page: retention, detectors, the price table, status and the audit trail.
//!
//! Who may call it. With `VIGIL_ADMIN_KEY` set, or once someone has an admin key of their own, every admin request must
//! carry one of those keys, or come from the dashboard of somebody who signed in with their own. Without any the server
//! only starts on a loopback address, and the admin API answers only requests that were addressed to this machine by a
//! loopback name and did not come from another site's page.
//!
//! A key of one's own is what gives a change a name: whoever it belongs to is written beside it in the audit trail.

use crate::api::{problem, App};
use crate::detect::{Limits, DETECTORS};
use crate::engine::{now_ns, Person, Prune, Refused};
use crate::keys::{same, sha256};
use crate::pricing::{Price, Prices};
use crate::settings::{Retention, SavedKey, SHARED};
use axum::body::Bytes;
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Extension, Json, Router};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;

/// The environment variable that holds the admin key, and the shortest key accepted.
pub const KEY_VARIABLE: &str = "VIGIL_ADMIN_KEY";
pub const KEY_LENGTH: usize = 16;

/// Whether `host`, with any port already removed, names this machine only.
pub fn is_loopback(host: &str) -> bool {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    bare.eq_ignore_ascii_case("localhost") || bare.to_ascii_lowercase().ends_with(".localhost") || bare.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Decides, at start, how the admin API is protected. Returns the digest of the admin key when there is one, and an
/// error when the key is too short to be worth having or when the server would be reachable from the network without one.
/// `people` is whether anyone has an admin key of their own.
pub fn access(host: &str, key: Option<&str>, people: bool) -> Result<Option<[u8; 32]>, String> {
    match key.filter(|key| !key.is_empty()) {
        Some(key) if key.chars().count() < KEY_LENGTH => Err(format!("{KEY_VARIABLE} must be at least {KEY_LENGTH} characters long; it is {}", key.chars().count())),
        Some(key) => Ok(Some(sha256(key.as_bytes()))),
        None if people || is_loopback(host) => Ok(None),
        None => Err(format!(
            "refusing to listen on {host}: the admin API would be open to the network. Set {KEY_VARIABLE} to a secret of at least {KEY_LENGTH} characters, or bind a loopback address such as 127.0.0.1"
        )),
    }
}

/// The host part of a `Host` header or of an origin's authority: `127.0.0.1:4319` gives `127.0.0.1`, `[::1]:4319` gives `[::1]`.
fn host_of(authority: &str) -> &str {
    if let Some(end) = authority.find(']') {
        return &authority[..=end];
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => host,
        _ => authority,
    }
}

fn text<'a>(headers: &'a HeaderMap, name: impl header::AsHeaderName) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// Who made an admin request, as far as their key tells. Nobody in particular where no key is asked for.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct By {
    name: Option<String>,
    /// The id of the person's key. None for the shared one.
    id: Option<String>,
}

impl By {
    fn person(person: &Person) -> Self {
        Self { name: Some(person.name.clone()), id: Some(person.id.clone()) }
    }
    fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }
}

/// Whether the admin API asks for a key.
pub fn locked(shared: Option<&[u8; 32]>, people: &[Person]) -> bool {
    shared.is_some() || !people.is_empty()
}

/// The header the dashboard sends with its admin requests. A browser adds the cookie of a sign-in by itself, also to a
/// request another page on this host had it make; it lets no other page add this header.
const PAGE: &str = "x-vigil-page";

/// Lets a request through to an admin route and says who it is from, or says why not.
pub fn allowed(shared: Option<&[u8; 32]>, people: &[Person], headers: &HeaderMap, now_s: u64) -> Result<By, (StatusCode, &'static str)> {
    if locked(shared, people) {
        let given = crate::api::bearer(headers).or_else(|| text(headers, "x-vigil-admin-key"));
        if let Some(given) = given {
            let common = shared.is_some_and(|expected| same(&sha256(given.as_bytes()), expected));
            return match crate::signin::named(people, given) {
                Some(person) => Ok(By::person(person)),
                None if common => Ok(By { name: Some(SHARED.into()), id: None }),
                None => Err((StatusCode::UNAUTHORIZED, "wrong admin key")),
            };
        }
        return match people.iter().find(|person| crate::signin::signed_in(&person.digest, headers, now_s)) {
            Some(person) if headers.contains_key(PAGE) => Ok(By::person(person)),
            _ => Err((StatusCode::UNAUTHORIZED, "this server needs an admin key: send it as Authorization: Bearer <key>")),
        };
    }
    // No key, so the server is on a loopback address. A request that names some other host got here through a proxy
    // or a DNS name pointed at this machine, and one with another site's origin was sent by that site's page.
    let host = text(headers, header::HOST).unwrap_or("");
    if !is_loopback(host_of(host)) {
        return Err((StatusCode::FORBIDDEN, "without VIGIL_ADMIN_KEY the admin API only answers requests addressed to localhost"));
    }
    match text(headers, header::ORIGIN) {
        Some(origin) if origin.split_once("://").map(|(_, authority)| authority) != Some(host) => Err((StatusCode::FORBIDDEN, "admin requests from another site are refused")),
        _ => Ok(By::default()),
    }
}

async fn guard(State(app): State<Arc<App>>, mut request: Request, next: Next) -> Response {
    let people = app.engine.people();
    match allowed(app.admin.as_ref(), &people, request.headers(), crate::signin::now_s()) {
        Ok(by) => {
            if let Some(id) = &by.id {
                app.engine.seen(id);
            }
            request.extensions_mut().insert(by);
            next.run(request).await
        }
        Err((status, message)) => (status, Json(json!({ "error": message, "admin_key": locked(app.admin.as_ref(), &people) }))).into_response(),
    }
}

pub fn routes(app: Arc<App>) -> Router<Arc<App>> {
    Router::new()
        .route("/api/admin/state", get(state))
        .route("/api/admin/audit", get(audit))
        .route("/api/admin/retention", put(set_retention))
        .route("/api/admin/retention/preview", post(preview_retention))
        .route("/api/admin/prune", post(prune))
        .route("/api/admin/prune/preview", post(preview_prune))
        .route("/api/admin/detectors", put(set_detectors))
        .route("/api/admin/detectors/preview", post(preview_detectors))
        .route("/api/admin/prices", put(set_prices).delete(reset_prices))
        .route("/api/admin/alerts", put(set_alerts).delete(alerts_off))
        .route("/api/admin/alerts/test", post(test_alert))
        .route("/api/admin/keys", post(create_key))
        .route("/api/admin/keys/{id}", delete(revoke_key))
        .route("/api/admin/people", post(add_person))
        .route("/api/admin/people/{id}", delete(remove_person))
        .route_layer(middleware::from_fn_with_state(app, guard))
}

/// Reads a JSON body into what the endpoint takes. Anything else is refused with a message, not half applied.
pub fn read<T: DeserializeOwned>(headers: &HeaderMap, body: &Bytes) -> Result<T, Response> {
    if !text(headers, header::CONTENT_TYPE).is_some_and(|kind| kind.starts_with("application/json")) {
        return Err(problem(StatusCode::UNSUPPORTED_MEDIA_TYPE, "send the body as application/json"));
    }
    serde_json::from_slice(body).map_err(|error| problem(StatusCode::BAD_REQUEST, format!("the body is not what this endpoint takes: {error}")))
}

/// Everything the Admin page shows to whoever asked, in one answer.
fn snapshot(app: &App, by: &By) -> Value {
    let engine = &app.engine;
    let (segments, disk_bytes) = engine.disk();
    let (runs, in_memory, spans, oldest_ms) = {
        let inner = engine.inner.read().unwrap();
        (inner.traces.len(), inner.in_memory().0, inner.spans, inner.order.first().map(|(start, _)| start / 1_000_000))
    };
    let (keys, people) = (engine.ingest_keys(), engine.admin_keys());
    let listed = |keys: &[(SavedKey, Option<u64>)]| keys.iter().map(|(key, used)| json!({ "id": key.id, "name": key.name, "hint": key.hint, "created_ms": key.created_ms, "last_used_ms": used })).collect::<Vec<_>>();
    let saved = engine.saved();
    let (alert_url, alerts_waiting, last_alert) = engine.alerts();
    let source = |saved: bool| if saved { "saved" } else { "command line" };
    let limits = engine.limits();
    let prices = engine.prices();
    let unpriced: Vec<Value> = engine.unpriced().into_iter().map(|(model, (calls, tokens_in, tokens_out))| json!({ "model": model, "calls": calls, "tokens_in": tokens_in, "tokens_out": tokens_out })).collect();
    let table = |prices: &Prices| prices.table().iter().map(|price| {
        let mut row = serde_json::to_value(price).unwrap_or_default();
        row["origin"] = json!(Prices::origin(price));
        row
    }).collect::<Vec<_>>();
    json!({
        "access": { "admin_key": app.admin.is_some() || !people.is_empty(), "shared_key": app.admin.is_some(), "key_variable": KEY_VARIABLE, "you": by.name, "your_key": by.id, "most": crate::settings::MOST_KEYS, "people": listed(&people) },
        "status": {
            "version": env!("CARGO_PKG_VERSION"), "uptime_s": engine.started.elapsed().as_secs(), "now_ms": now_ns() / 1_000_000, "demo": app.demo,
            "intake": engine.intake(), "runs": runs, "in_memory": in_memory, "spans": spans, "segments": segments, "disk_bytes": disk_bytes,
            "data_dir": std::fs::canonicalize(&engine.config.dir).unwrap_or_else(|_| engine.config.dir.clone()).display().to_string(),
            "settings_format": crate::settings::FORMAT, "log_format": crate::wal::FORMAT,
            "recovered": { "spans": engine.replay.spans, "torn_bytes": engine.replay.torn_bytes, "damaged_segments": engine.replay.damaged_segments },
        },
        "retention": {
            "limits": engine.retention(), "oldest_run_ms": oldest_ms, "runs": runs, "disk_bytes": disk_bytes, "segments": segments, "segment_bytes": crate::wal::SEGMENT_BYTES,
            "source": { "max_runs": source(saved.retention.max_runs.is_some()), "max_disk_mb": source(saved.retention.max_disk_mb.is_some()) },
        },
        "detectors": {
            "limits": limits, "defaults": Limits::default(), "saved": saved.detectors.is_some(),
            "list": DETECTORS.iter().map(|d| json!({
                "id": d.id, "name": d.name, "about": d.about, "kinds": d.kinds, "switch": format!("{}_enabled", d.id),
                "limit": d.limit.map(|(field, unit, low, high)| json!({ "field": field, "unit": unit, "min": low, "max": high })),
            })).collect::<Vec<_>>(),
        },
        "prices": { "custom": prices != Prices::builtin(), "table": table(&prices), "builtin": table(&Prices::builtin()), "unpriced": unpriced },
        "ingest": {
            "open": keys.is_empty() && app.key.is_none(), "flag_key": app.key.is_some(), "most": crate::settings::MOST_KEYS,
            "keys": listed(&keys),
        },
        "alerts": { "url": alert_url, "waiting": alerts_waiting, "last": last_alert },
        "audit": engine.audit(50),
    })
}

async fn state(State(app): State<Arc<App>>, Extension(by): Extension<By>) -> Json<Value> {
    Json(tokio::task::block_in_place(|| snapshot(&app, &by)))
}

async fn audit(State(app): State<Arc<App>>, Query(params): Query<HashMap<String, String>>) -> Json<Value> {
    let limit = params.get("limit").and_then(|v| v.parse().ok()).unwrap_or(100usize).clamp(1, 1_000);
    Json(json!({ "audit": app.engine.audit(limit) }))
}

fn removal_json(removal: crate::engine::Removal, segments: usize, bytes: u64) -> Value {
    json!({ "removal": removal, "segments_removed": segments, "bytes_removed": bytes })
}

async fn preview_retention(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Response {
    let retention: Retention = match read(&headers, &body) {
        Ok(retention) => retention,
        Err(refusal) => return refusal,
    };
    match tokio::task::block_in_place(|| app.engine.preview_retention(&retention)) {
        Ok((removal, segments, bytes)) => Json(removal_json(removal, segments, bytes)).into_response(),
        Err(error) => problem(StatusCode::BAD_REQUEST, error),
    }
}

async fn set_retention(State(app): State<Arc<App>>, Extension(by): Extension<By>, headers: HeaderMap, body: Bytes) -> Response {
    let retention: Retention = match read(&headers, &body) {
        Ok(retention) => retention,
        Err(refusal) => return refusal,
    };
    if let Err(error) = retention.validate() {
        return problem(StatusCode::BAD_REQUEST, error);
    }
    match tokio::task::block_in_place(|| app.engine.set_retention(&retention, by.name())) {
        Ok(()) => Json(tokio::task::block_in_place(|| snapshot(&app, &by))).into_response(),
        Err(error) => problem(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

async fn preview_prune(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Response {
    let prune: Prune = match read(&headers, &body) {
        Ok(prune) => prune,
        Err(refusal) => return refusal,
    };
    match tokio::task::block_in_place(|| app.engine.preview_prune(&prune)) {
        Ok(removal) => Json(json!({ "removal": removal, "disk_bytes": app.engine.disk().1 })).into_response(),
        Err(error) => problem(StatusCode::BAD_REQUEST, error),
    }
}

async fn prune(State(app): State<Arc<App>>, Extension(by): Extension<By>, headers: HeaderMap, body: Bytes) -> Response {
    let prune: Prune = match read(&headers, &body) {
        Ok(prune) => prune,
        Err(refusal) => return refusal,
    };
    if let Err(error) = app.engine.check_prune(&prune) {
        return problem(StatusCode::BAD_REQUEST, error);
    }
    match tokio::task::block_in_place(|| app.engine.prune(&prune, by.name())) {
        Ok((removal, before, after)) => Json(json!({ "removal": removal, "disk_before": before, "disk_after": after, "state": tokio::task::block_in_place(|| snapshot(&app, &by)) })).into_response(),
        Err(error) => problem(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

async fn preview_detectors(State(app): State<Arc<App>>, Query(params): Query<HashMap<String, String>>, headers: HeaderMap, body: Bytes) -> Response {
    let limits: Limits = match read(&headers, &body) {
        Ok(limits) => limits,
        Err(refusal) => return refusal,
    };
    let hours = params.get("hours").and_then(|v| v.parse().ok()).unwrap_or(24u64).clamp(1, 720);
    match tokio::task::block_in_place(|| app.engine.preview_detectors(&limits, hours)) {
        Ok(preview) => Json(preview).into_response(),
        Err(error) => problem(StatusCode::BAD_REQUEST, error),
    }
}

async fn set_detectors(State(app): State<Arc<App>>, Extension(by): Extension<By>, headers: HeaderMap, body: Bytes) -> Response {
    let limits: Limits = match read(&headers, &body) {
        Ok(limits) => limits,
        Err(refusal) => return refusal,
    };
    if let Err(error) = limits.validate() {
        return problem(StatusCode::BAD_REQUEST, error);
    }
    match tokio::task::block_in_place(|| app.engine.set_detectors(limits, by.name())) {
        Ok(()) => Json(tokio::task::block_in_place(|| snapshot(&app, &by))).into_response(),
        Err(error) => problem(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PriceTable {
    prices: Vec<Price>,
}

async fn set_prices(State(app): State<Arc<App>>, Extension(by): Extension<By>, headers: HeaderMap, body: Bytes) -> Response {
    let table: PriceTable = match read(&headers, &body) {
        Ok(table) => table,
        Err(refusal) => return refusal,
    };
    let prices = match Prices::from_table(table.prices) {
        Ok(prices) => prices,
        Err(error) => return problem(StatusCode::BAD_REQUEST, error),
    };
    replace_prices(&app, prices, &by)
}

async fn reset_prices(State(app): State<Arc<App>>, Extension(by): Extension<By>) -> Response {
    replace_prices(&app, Prices::builtin(), &by)
}

fn replace_prices(app: &App, prices: Prices, by: &By) -> Response {
    match tokio::task::block_in_place(|| app.engine.set_prices(prices, by.name())) {
        Ok(()) => Json(tokio::task::block_in_place(|| snapshot(app, by))).into_response(),
        Err(error) => problem(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

async fn set_alerts(State(app): State<Arc<App>>, Extension(by): Extension<By>, headers: HeaderMap, body: Bytes) -> Response {
    let wanted: crate::settings::Alerts = match read(&headers, &body) {
        Ok(wanted) => wanted,
        Err(refusal) => return refusal,
    };
    let url = wanted.url.trim();
    if let Err(error) = crate::alerts::address(url) {
        return problem(StatusCode::BAD_REQUEST, error);
    }
    replace_alerts(&app, Some(url), &by)
}

async fn alerts_off(State(app): State<Arc<App>>, Extension(by): Extension<By>) -> Response {
    replace_alerts(&app, None, &by)
}

fn replace_alerts(app: &App, url: Option<&str>, by: &By) -> Response {
    match tokio::task::block_in_place(|| app.engine.set_alerts(url, by.name())) {
        Ok(()) => Json(tokio::task::block_in_place(|| snapshot(app, by))).into_response(),
        Err(error) => problem(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

/// Sends a test message to the saved address, so a mistake in it shows now and not when something is wrong.
async fn test_alert(State(app): State<Arc<App>>) -> Response {
    let Some(url) = app.engine.alerts().0 else { return problem(StatusCode::CONFLICT, "alerts are off: save an address first") };
    let sent = tokio::task::spawn_blocking(move || crate::alerts::post(&url, &crate::alerts::test_message())).await;
    match sent.map_err(|e| e.to_string()).and_then(|sent| sent) {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(error) => problem(StatusCode::BAD_GATEWAY, error),
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct NewKey {
    name: String,
}

/// Makes an ingest key. The answer is the only place the key itself ever appears.
async fn create_key(State(app): State<Arc<App>>, Extension(by): Extension<By>, headers: HeaderMap, body: Bytes) -> Response {
    let wanted: NewKey = match read(&headers, &body) {
        Ok(wanted) => wanted,
        Err(refusal) => return refusal,
    };
    let name = wanted.name.trim();
    if let Err(error) = crate::settings::key_name(name) {
        return problem(StatusCode::BAD_REQUEST, error);
    }
    match tokio::task::block_in_place(|| app.engine.create_key(name, by.name())) {
        Ok((key, secret)) => created(&app, &by, key, secret),
        Err(error) if error.contains("exist already") => problem(StatusCode::CONFLICT, error),
        Err(error) => problem(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

/// The answer that holds a new key.
fn created(app: &App, by: &By, key: SavedKey, secret: String) -> Response {
    let state = tokio::task::block_in_place(|| snapshot(app, by));
    (StatusCode::CREATED, [(header::CACHE_CONTROL, "no-store")], Json(json!({ "key": secret, "id": key.id, "name": key.name, "hint": key.hint, "state": state }))).into_response()
}

fn refusal(refused: Refused) -> Response {
    match refused {
        Refused::Conflict(why) => problem(StatusCode::CONFLICT, why),
        Refused::Failed(why) => problem(StatusCode::INTERNAL_SERVER_ERROR, why),
    }
}

/// Makes an admin key for one person. The answer is the only place the key itself ever appears.
async fn add_person(State(app): State<Arc<App>>, Extension(by): Extension<By>, headers: HeaderMap, body: Bytes) -> Response {
    let wanted: NewKey = match read(&headers, &body) {
        Ok(wanted) => wanted,
        Err(refusal) => return refusal,
    };
    let name = wanted.name.trim();
    if let Err(error) = crate::settings::person_name(name, std::iter::empty()) {
        return problem(StatusCode::BAD_REQUEST, error);
    }
    match tokio::task::block_in_place(|| app.engine.add_person(name, by.name())) {
        Ok((key, secret)) => created(&app, &by, key, secret),
        Err(refused) => refusal(refused),
    }
}

async fn remove_person(State(app): State<Arc<App>>, Extension(by): Extension<By>, Path(id): Path<String>) -> Response {
    match tokio::task::block_in_place(|| app.engine.remove_person(&id, app.exposed && app.admin.is_none(), by.name())) {
        Ok(Some(_)) => Json(tokio::task::block_in_place(|| snapshot(&app, &by))).into_response(),
        Ok(None) => problem(StatusCode::NOT_FOUND, "no admin key with that id"),
        Err(refused) => refusal(refused),
    }
}

async fn revoke_key(State(app): State<Arc<App>>, Extension(by): Extension<By>, Path(id): Path<String>) -> Response {
    match tokio::task::block_in_place(|| app.engine.revoke_key(&id, by.name())) {
        Ok(true) => Json(tokio::task::block_in_place(|| snapshot(&app, &by))).into_response(),
        Ok(false) => problem(StatusCode::NOT_FOUND, "no ingest key with that id"),
        Err(error) => problem(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::engine::tests::span;
    use crate::engine::{Config, Engine};
    use crate::model::{Kind, Span};

    /// Starts the real server on a free port over a fresh data folder. Returns its address and the folder.
    pub async fn serve(label: &str, admin: Option<&str>, key: Option<&str>) -> (String, std::path::PathBuf, Arc<Engine>) {
        let dir = std::env::temp_dir().join(format!("vigil-admin-{label}-{}-{}", std::process::id(), now_ns()));
        let engine = Arc::new(Engine::open(Config { dir: dir.clone(), max_traces: 1_000, max_memory_bytes: 1 << 30, segment_bytes: crate::wal::SEGMENT_BYTES, max_disk_bytes: 1 << 30, limits: Default::default() }).unwrap());
        (listen(engine.clone(), admin, key).await, dir, engine)
    }

    pub async fn listen(engine: Arc<Engine>, admin: Option<&str>, key: Option<&str>) -> String {
        listen_reading(engine, admin, key, "").await
    }

    /// The same with read keys, as they stand in the environment.
    pub async fn listen_reading(engine: Arc<Engine>, admin: Option<&str>, key: Option<&str>, read: &str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Arc::new(App { engine, key: key.map(str::to_string), demo: false, admin: admin.map(|k| sha256(k.as_bytes())), exposed: false, read: crate::signin::Readers::from(Some(read)).unwrap(), stop: tokio::sync::watch::channel(false).1 });
        let server = tokio::spawn(async move { axum::serve(listener, crate::api::router(app)).await.unwrap() });
        SERVERS.lock().unwrap().push((base.clone(), server));
        base
    }

    static SERVERS: std::sync::Mutex<Vec<(String, tokio::task::JoinHandle<()>)>> = std::sync::Mutex::new(Vec::new());

    /// A restart: stops the server at `base` and opens its data folder again, once the stopped server has let go of
    /// it. The caller must have dropped its own handle on the first store.
    pub async fn restart(base: &str, dir: &std::path::Path) -> Arc<Engine> {
        let server = { let mut servers = SERVERS.lock().unwrap(); let at = servers.iter().position(|(known, _)| known == base).unwrap(); servers.swap_remove(at).1 };
        server.abort();
        let _ = server.await;
        for _ in 0..400 {
            match Engine::open(Config { dir: dir.to_path_buf(), max_traces: 1_000, max_memory_bytes: 1 << 30, segment_bytes: crate::wal::SEGMENT_BYTES, max_disk_bytes: 1 << 30, limits: Default::default() }) {
                Ok(engine) => return Arc::new(engine),
                // Connections the stopped server had open take a moment to close and release the store.
                Err(error) if error.contains("in use") => tokio::time::sleep(std::time::Duration::from_millis(25)).await,
                Err(error) => panic!("{error}"),
            }
        }
        panic!("the stopped server never released {}", dir.display());
    }

    /// One request, the way a browser or a script would make it: the status and the JSON that came back.
    /// Written out by hand, so that a test may also say what no well-behaved client would.
    pub async fn call(method: &str, url: String, headers: &[(&str, &str)], body: Option<Value>) -> (u16, Value) {
        let (address, path) = url.strip_prefix("http://").and_then(|rest| rest.split_at_checked(rest.find('/')?)).unwrap();
        let body = body.map(|body| body.to_string());
        let mut head = format!("{method} {path} HTTP/1.1\r\nconnection: close\r\ncontent-length: {}\r\n", body.as_ref().map_or(0, String::len));
        if !headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("host")) {
            head += &format!("host: {address}\r\n");
        }
        if body.is_some() {
            head += "content-type: application/json\r\n";
        }
        for (name, value) in headers {
            head += &format!("{name}: {value}\r\n");
        }
        let (address, sent) = (address.to_string(), head + "\r\n" + body.as_deref().unwrap_or(""));
        tokio::task::spawn_blocking(move || {
            use std::io::{Read, Write};
            let mut stream = std::net::TcpStream::connect(address).unwrap();
            // A server may answer and close before it has read everything. What it answered is what counts.
            let _ = stream.write_all(sent.as_bytes());
            let mut answer = Vec::new();
            let _ = stream.read_to_end(&mut answer);
            let answer = String::from_utf8(answer).unwrap();
            let (head, body) = answer.split_once("\r\n\r\n").unwrap_or_else(|| panic!("no answer: {answer:?}"));
            (head.split(' ').nth(1).unwrap().parse().unwrap(), serde_json::from_str(body).unwrap_or(Value::Null))
        })
        .await
        .unwrap()
    }

    #[test]
    fn a_network_address_needs_an_admin_key_and_a_short_key_is_refused_anywhere() {
        for host in ["127.0.0.1", "localhost", "::1", "127.0.0.2"] {
            assert_eq!(access(host, None, false), Ok(None), "{host}");
            assert_eq!(access(host, Some(""), false), Ok(None), "an empty variable is the same as none");
        }
        for host in ["0.0.0.0", "::", "192.168.1.20", "vigil.internal"] {
            let error = access(host, None, false).unwrap_err();
            assert!(error.contains(host) && error.contains(KEY_VARIABLE), "{error}");
            assert_eq!(access(host, Some("a-long-enough-secret"), false), Ok(Some(sha256(b"a-long-enough-secret"))));
        }
        assert!(access("127.0.0.1", Some("fifteen-chars-x"), false).unwrap_err().contains("at least 16"));
        assert!(access("0.0.0.0", Some("short"), false).is_err());
        assert!(access("127.0.0.1", Some("sixteen-chars-xy"), false).unwrap().is_some());
    }

    #[test]
    fn without_a_key_only_requests_addressed_to_this_machine_from_its_own_page_get_in() {
        let with = |pairs: &[(&str, &str)]| {
            let mut headers = HeaderMap::new();
            for (name, value) in pairs {
                headers.insert(header::HeaderName::from_bytes(name.as_bytes()).unwrap(), value.parse().unwrap());
            }
            headers
        };
        for host in ["127.0.0.1:4319", "localhost:4319", "[::1]:4319", "localhost", "vigil.localhost:80"] {
            assert!(allowed(None, &[], &with(&[("host", host)]), 0).is_ok(), "{host}");
        }
        // A name that merely resolves to this machine, as in a DNS rebinding attack, and a request with no host at all.
        for host in ["evil.example:4319", "192.168.1.20:4319", "localhost.evil.example", ""] {
            assert_eq!(allowed(None, &[], &with(&[("host", host)]), 0).unwrap_err().0, StatusCode::FORBIDDEN, "{host}");
        }
        assert!(allowed(None, &[], &with(&[("host", "127.0.0.1:4319"), ("origin", "http://127.0.0.1:4319")]), 0).is_ok());
        for origin in ["https://evil.example", "http://127.0.0.1:9000", "http://localhost:4319", "null"] {
            assert_eq!(allowed(None, &[], &with(&[("host", "127.0.0.1:4319"), ("origin", origin)]), 0).unwrap_err().0, StatusCode::FORBIDDEN, "{origin}");
        }
        // With a key, the key is what counts, wherever the request was addressed.
        let key = sha256(b"a-long-enough-secret");
        assert!(allowed(Some(&key), &[], &with(&[("host", "vigil.example"), ("authorization", "Bearer a-long-enough-secret")]), 0).is_ok());
        assert!(allowed(Some(&key), &[], &with(&[("host", "vigil.example"), ("x-vigil-admin-key", "a-long-enough-secret")]), 0).is_ok());
        assert!(allowed(Some(&key), &[], &with(&[("host", "vigil.example"), ("authorization", "bearer a-long-enough-secret")]), 0).is_ok(), "the scheme is not case-sensitive");
        assert_eq!(allowed(Some(&key), &[], &with(&[("host", "vigil.example"), ("authorization", "Basic a-long-enough-secret")]), 0).unwrap_err().0, StatusCode::UNAUTHORIZED);
        for pairs in [&[("host", "127.0.0.1:4319")][..], &[("host", "127.0.0.1"), ("authorization", "Bearer a-long-enough-secre")], &[("host", "127.0.0.1"), ("authorization", "a-long-enough-secret")]] {
            assert_eq!(allowed(Some(&key), &[], &with(pairs), 0).unwrap_err().0, StatusCode::UNAUTHORIZED);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn admin_routes_want_the_admin_key_when_there_is_one_and_the_rest_stay_as_they_were() {
        let (base, dir, _engine) = serve("locked", Some("a-long-enough-secret"), None).await;
        let limits = serde_json::to_value(Limits { loop_repeats: 4, ..Limits::default() }).unwrap();
        let (status, refused) = call("GET", format!("{base}/api/admin/state"), &[], None).await;
        assert_eq!((status, refused["admin_key"].as_bool()), (401, Some(true)));
        assert!(refused["error"].as_str().unwrap().contains("admin key"));
        assert_eq!(call("GET", format!("{base}/api/admin/state"), &[("authorization", "Bearer a-long-enough-secreT")], None).await.0, 401);
        assert_eq!(call("PUT", format!("{base}/api/admin/detectors"), &[], Some(limits.clone())).await.0, 401);
        assert_eq!(call("DELETE", format!("{base}/api/admin/prices"), &[("x-vigil-admin-key", "guess")], None).await.0, 401);
        assert_eq!(call("POST", format!("{base}/api/admin/prune"), &[], Some(json!({ "keep_newest": 1 }))).await.0, 401);
        assert_eq!(call("GET", format!("{base}/api/meta"), &[], None).await.1["limits"]["loop_repeats"], 3, "nothing got through");

        let (status, state) = call("GET", format!("{base}/api/admin/state"), &[("authorization", "Bearer a-long-enough-secret")], None).await;
        assert_eq!((status, state["access"]["admin_key"].as_bool()), (200, Some(true)));
        assert_eq!(call("PUT", format!("{base}/api/admin/detectors"), &[("x-vigil-admin-key", "a-long-enough-secret")], Some(limits)).await.0, 200);
        // The dashboard's own API has keys of its own, and none was set here.
        let (status, meta) = call("GET", format!("{base}/api/meta"), &[], None).await;
        assert_eq!((status, meta["limits"]["loop_repeats"].as_u64()), (200, Some(4)));
        assert_eq!(call("GET", format!("{base}/api/overview"), &[], None).await.0, 200);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_addressed_to_another_name_is_refused_over_http_when_there_is_no_key() {
        use std::io::{Read, Write};
        let (base, dir, _engine) = serve("rebind", None, None).await;
        let address = base.trim_start_matches("http://").to_string();
        let status = |host: &'static str, origin: Option<&'static str>| {
            let address = address.clone();
            async move {
                tokio::task::spawn_blocking(move || {
                    let mut socket = std::net::TcpStream::connect(&address).unwrap();
                    let origin = origin.map(|o| format!("origin: {o}\r\n")).unwrap_or_default();
                    socket.write_all(format!("GET /api/admin/state HTTP/1.1\r\nhost: {host}\r\n{origin}connection: close\r\n\r\n").as_bytes()).unwrap();
                    let mut reply = String::new();
                    socket.read_to_string(&mut reply).unwrap();
                    reply[9..12].to_string()
                })
                .await
                .unwrap()
            }
        };
        assert_eq!(status("localhost:4319", None).await, "200");
        assert_eq!(status("evil.example", None).await, "403");
        assert_eq!(status("localhost:4319", Some("https://evil.example")).await, "403");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_admin_api_previews_saves_and_reports_every_setting_over_http() {
        let (base, dir, engine) = serve("api", None, None).await;
        let now = now_ns();
        // Four runs of one agent over the last day and a half. Each calls a model the built-in table has no price for
        // and repeats one search twice; the newest also has a tool that fails.
        for (id, hours_ago) in [("h30", 30u64), ("h20", 20), ("h10", 10), ("h1", 1)] {
            let at = now - hours_ago * 3_600_000_000_000;
            let tool = |n: u64| Span { tool: Some("search".into()), tool_args: Some("{\"q\":\"refund\"}".into()), ..span(id, &format!("tool{n}"), Some("root"), Kind::Tool, at + n * 1_000) };
            let chat = Span { model: Some("local-llama-3".into()), input_tokens: 100_000, output_tokens: 50_000, finish: Some("stop".into()), ..span(id, "chat", Some("root"), Kind::Llm, at + 500) };
            let mut spans = vec![span(id, "root", None, Kind::Agent, at), chat, tool(1), tool(2)];
            if id == "h1" {
                spans.push(Span { tool: Some("lookup".into()), error: Some("not found".into()), ..span(id, "lookup", Some("root"), Kind::Tool, at + 9_000) });
            }
            engine.ingest(spans).unwrap();
        }
        let get = |path: &str| call("GET", format!("{base}{path}"), &[], None);
        let send = |method: &'static str, path: &str, body: Value| call(method, format!("{base}{path}"), &[], Some(body));

        let (status, state) = get("/api/admin/state").await;
        assert_eq!(status, 200);
        assert_eq!((state["access"]["admin_key"].as_bool(), state["status"]["version"].as_str()), (Some(false), Some(env!("CARGO_PKG_VERSION"))));
        assert_eq!((state["status"]["runs"].as_u64(), state["status"]["spans"].as_u64()), (Some(4), Some(17)));
        assert_eq!((state["status"]["intake"]["spans_last_minute"].as_u64(), state["status"]["intake"]["batches_total"].as_u64()), (Some(17), Some(4)));
        assert_eq!((state["status"]["settings_format"].as_u64(), state["status"]["log_format"].as_u64()), (Some(1), Some(1)));
        assert!(state["status"]["disk_bytes"].as_u64().unwrap() > 0);
        assert_eq!(state["retention"]["limits"], json!({ "max_age_hours": null, "max_runs": 1000, "max_disk_mb": 1024 }));
        assert_eq!(state["retention"]["source"]["max_runs"], "command line");
        assert_eq!((state["detectors"]["limits"]["loop_repeats"].as_u64(), state["detectors"]["saved"].as_bool(), state["detectors"]["list"].as_array().unwrap().len()), (Some(3), Some(false), 10));
        assert_eq!((state["prices"]["custom"].as_bool(), state["prices"]["table"].as_array().unwrap().len()), (Some(false), 10));
        assert_eq!(state["prices"]["unpriced"], json!([{ "model": "local-llama-3", "calls": 4, "tokens_in": 400_000, "tokens_out": 200_000 }]));
        assert_eq!(state["audit"], json!([]));

        // Detectors: refused when out of range or misspelt, previewed without effect, then saved and applied.
        let mut limits = state["detectors"]["limits"].clone();
        limits["loop_repeats"] = json!(1);
        let (status, refused) = send("PUT", "/api/admin/detectors", limits.clone()).await;
        assert_eq!(status, 400);
        assert!(refused["error"].as_str().unwrap().starts_with("loop_repeats must be between 2 and 1000"));
        assert_eq!(send("POST", "/api/admin/detectors/preview", limits.clone()).await.0, 400);
        assert_eq!(send("PUT", "/api/admin/detectors", json!({ "loop_repeat": 2 })).await.0, 400, "a field Vigil does not know is not ignored");
        assert_eq!(send("PUT", "/api/admin/detectors", json!({ "loop_repeats": "two" })).await.0, 400);
        limits["loop_repeats"] = json!(2);
        limits["tool_errors_enabled"] = json!(false);
        let (status, preview) = send("POST", "/api/admin/detectors/preview", limits.clone()).await;
        assert_eq!((status, preview["hours"].as_u64(), preview["runs"].as_u64()), (200, Some(24), Some(3)), "the run from thirty hours ago is outside the day");
        assert_eq!((preview["flagged_now"].as_u64(), preview["flagged_proposed"].as_u64()), (Some(1), Some(3)));
        let row = |id: &str| preview["detectors"].as_array().unwrap().iter().find(|d| d["id"] == id).unwrap().clone();
        assert_eq!((row("loop")["now"].as_u64(), row("loop")["proposed"].as_u64()), (Some(0), Some(3)));
        assert_eq!((row("tool_errors")["now"].as_u64(), row("tool_errors")["proposed"].as_u64()), (Some(1), Some(0)));
        assert_eq!(preview["newly_flagged"], json!(["h10", "h20"]));
        assert_eq!(send("POST", "/api/admin/detectors/preview?hours=48", limits.clone()).await.1["runs"], 4);
        assert_eq!(get("/api/traces/h10").await.1["findings"], json!([]), "a preview saves nothing");
        let (status, state) = send("PUT", "/api/admin/detectors", limits).await;
        assert_eq!((status, state["detectors"]["saved"].as_bool(), state["detectors"]["limits"]["loop_repeats"].as_u64()), (200, Some(true), Some(2)));
        assert_eq!(get("/api/traces/h10").await.1["findings"][0]["kind"], "loop");
        assert_eq!(get("/api/traces/h1").await.1["findings"].as_array().unwrap().len(), 1, "the tool failure is no longer reported");
        assert_eq!(get("/api/meta").await.1["limits"]["loop_repeats"], 2);
        assert_eq!(get("/api/issues?status=open").await.1["issues"].as_array().unwrap().iter().map(|i| i["kind"].as_str().unwrap()).collect::<Vec<_>>(), ["loop"]);

        // Prices: a price for the model seen in traffic, a changed built-in price, then back to the defaults.
        assert_eq!(get("/api/traces/h1").await.1["summary"]["unpriced"], true);
        let mut table: Vec<Value> = state["prices"]["table"].as_array().unwrap().iter().map(|row| json!({ "prefix": row["prefix"], "input": row["input"], "output": row["output"] })).collect();
        table.push(json!({ "prefix": "local-", "input": 1.0, "output": 2.0, "cache_read": 0.5 }));
        let bad = json!({ "prices": [{ "prefix": "local-", "input": -1.0, "output": 2.0 }] });
        let (status, refused) = send("PUT", "/api/admin/prices", bad).await;
        assert_eq!(status, 400);
        assert!(refused["error"].as_str().unwrap().contains("input price"));
        assert_eq!(send("PUT", "/api/admin/prices", json!({ "prices": [{ "prefix": "a", "input": 1, "output": 1 }, { "prefix": "a", "input": 2, "output": 2 }] })).await.0, 400);
        assert_eq!(send("PUT", "/api/admin/prices", json!([])).await.0, 400);
        let (status, state) = send("PUT", "/api/admin/prices", json!({ "prices": table })).await;
        assert_eq!((status, state["prices"]["custom"].as_bool(), state["prices"]["unpriced"].as_array().unwrap().len()), (200, Some(true), 0));
        assert_eq!(state["prices"]["table"][10], json!({ "prefix": "local-", "input": 1.0, "output": 2.0, "cache_read": 0.5, "origin": "added" }));
        // 100k tokens in at $1 and 50k out at $2 per million.
        let run = get("/api/traces/h1").await.1;
        assert_eq!((run["summary"]["unpriced"].as_bool(), (run["summary"]["cost"].as_f64().unwrap() * 1e6).round()), (Some(false), 200_000.0));
        assert!((get("/api/overview?range=24h").await.1["kpis"]["cost"].as_f64().unwrap() - 0.6).abs() < 1e-9);
        assert!(dir.join("prices.json").exists());
        let (status, state) = call("DELETE", format!("{base}/api/admin/prices"), &[], None).await;
        assert_eq!((status, state["prices"]["custom"].as_bool(), state["prices"]["unpriced"][0]["model"].as_str()), (200, Some(false), Some("local-llama-3")));
        assert_eq!(get("/api/traces/h1").await.1["summary"]["cost"], 0.0);
        assert!(!dir.join("prices.json").exists());

        // Retention: previewed, refused when out of range, saved, applied.
        let twelve = json!({ "max_age_hours": 12, "max_runs": 1000, "max_disk_mb": 512 });
        let (status, preview) = send("POST", "/api/admin/retention/preview", twelve.clone()).await;
        assert_eq!((status, preview["removal"]["runs"].as_u64(), preview["removal"]["spans"].as_u64(), preview["removal"]["runs_left"].as_u64()), (200, Some(2), Some(8), Some(2)));
        assert_eq!(preview["removal"]["agents"], json!({ "support-agent": 2 }));
        assert_eq!(get("/api/admin/state").await.1["status"]["runs"], 4);
        assert_eq!(send("PUT", "/api/admin/retention", json!({ "max_age_hours": 0 })).await.0, 400);
        assert_eq!(send("POST", "/api/admin/retention/preview", json!({ "max_runs": 0 })).await.0, 400);
        assert_eq!(send("PUT", "/api/admin/retention", json!({ "max_age": 12 })).await.0, 400);
        let (status, state) = send("PUT", "/api/admin/retention", twelve.clone()).await;
        assert_eq!((status, state["status"]["runs"].as_u64()), (200, Some(2)));
        assert_eq!((state["retention"]["limits"].clone(), state["retention"]["source"]["max_runs"].as_str()), (twelve, Some("saved")));
        assert_eq!(get("/api/traces/h20").await.0, 404);

        // Prune now: previewed, then done, and the log is smaller for it.
        assert_eq!(send("POST", "/api/admin/prune/preview", json!({})).await.0, 400);
        assert_eq!(send("POST", "/api/admin/prune", json!({ "keep_newest": 0 })).await.0, 400);
        let (status, preview) = send("POST", "/api/admin/prune/preview", json!({ "keep_newest": 1 })).await;
        assert_eq!((status, preview["removal"]["runs"].as_u64(), preview["removal"]["runs_left"].as_u64()), (200, Some(1), Some(1)));
        let (status, pruned) = send("POST", "/api/admin/prune", json!({ "keep_newest": 1 })).await;
        assert_eq!((status, pruned["removal"]["runs"].as_u64(), pruned["state"]["status"]["runs"].as_u64()), (200, Some(1), Some(1)));
        assert!(pruned["disk_after"].as_u64().unwrap() < pruned["disk_before"].as_u64().unwrap() / 2);
        assert_eq!((get("/api/traces/h10").await.0, get("/api/traces/h1").await.0), (404, 200));

        // A body that is not JSON, or not sent as JSON, changes nothing.
        let url = format!("{base}/api/admin/detectors");
        let plain = tokio::task::spawn_blocking(move || crate::web::tests::ask("PUT", &url, &[("content-type", "text/plain")], b"{}").0).await.unwrap();
        assert_eq!(plain, 415);

        // Every change that was made, newest first, and none of the ones that were refused.
        let (status, trail) = get("/api/admin/audit?limit=10").await;
        assert_eq!(status, 200);
        assert_eq!(trail["audit"].as_array().unwrap().iter().map(|e| e["action"].as_str().unwrap()).collect::<Vec<_>>(), ["retention.prune", "retention.update", "prices.reset", "prices.update", "detectors.update"]);
        assert_eq!(trail["audit"][1]["detail"], "max_age_hours: none → 12, max_disk_mb: 1024 → 512");
        assert_eq!(get("/api/admin/audit?limit=2").await.1["audit"].as_array().unwrap().len(), 2);

        // A restart keeps the detectors, the retention and the audit trail; the pruned runs stay gone.
        engine.maintain();
        drop(engine);
        let base = listen(restart(&base, &dir).await, None, None).await;
        let (_, state) = call("GET", format!("{base}/api/admin/state"), &[], None).await;
        assert_eq!((state["status"]["runs"].as_u64(), state["detectors"]["limits"]["loop_repeats"].as_u64(), state["detectors"]["limits"]["tool_errors_enabled"].as_bool()), (Some(1), Some(2), Some(false)));
        assert_eq!(state["retention"]["limits"]["max_age_hours"], 12);
        assert_eq!(state["audit"].as_array().unwrap().len(), 5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An exporter's request: one small run, with whatever key header is given.
    async fn export(base: &str, trace: &str, key: &[(&str, &str)]) -> u16 {
        let body = json!({ "resourceSpans": [{ "scopeSpans": [{ "spans": [{ "traceId": trace, "spanId": "01", "name": "invoke_agent", "startTimeUnixNano": now_ns().to_string(), "endTimeUnixNano": (now_ns() + 1_000_000).to_string() }] }] }] });
        call("POST", format!("{base}/v1/traces"), key, Some(body)).await.0
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ingest_asks_for_a_key_once_one_is_made_and_not_before() {
        let (base, dir, engine) = serve("ingest", None, None).await;
        let state = |base: String| async move { call("GET", format!("{base}/api/admin/state"), &[], None).await.1 };

        // No keys: ingest is open, and the page is told so.
        assert_eq!(state(base.clone()).await["ingest"], json!({ "open": true, "flag_key": false, "most": 100, "keys": [] }));
        assert_eq!(export(&base, "aa01", &[]).await, 200);

        for bad in [json!({}), json!({ "name": "" }), json!({ "name": "   " }), json!({ "name": "x".repeat(61) }), json!({ "name": "ok", "hash": "mine" })] {
            assert_eq!(call("POST", format!("{base}/api/admin/keys"), &[], Some(bad)).await.0, 400);
        }
        let (status, made) = call("POST", format!("{base}/api/admin/keys"), &[], Some(json!({ "name": "production exporter" }))).await;
        let key = made["key"].as_str().unwrap().to_string();
        assert_eq!((status, key.starts_with("vgl_"), key.len()), (201, true, 52));
        assert_eq!((made["name"].as_str(), made["hint"].as_str()), (Some("production exporter"), Some(&key[48..])));
        assert_eq!(made["state"]["ingest"]["open"], false);

        // From here on a request needs the key, in either header, exactly.
        assert_eq!(export(&base, "aa02", &[]).await, 401);
        assert_eq!(export(&base, "aa03", &[("authorization", "Bearer vgl_guess")]).await, 401);
        assert_eq!(export(&base, "aa04", &[("x-vigil-key", &key[..51])]).await, 401);
        assert_eq!(export(&base, "aa05", &[("authorization", &key)]).await, 401, "the key without the Bearer scheme");
        assert_eq!(export(&base, "aa06", &[("authorization", &format!("Bearer {key}"))]).await, 200);
        assert_eq!(export(&base, "aa07", &[("x-vigil-key", &key)]).await, 200);
        assert_eq!(export(&base, "aa08", &[("authorization", &format!("bearer {key}"))]).await, 200, "the scheme in any case");
        assert_eq!(export(&base, "aa09", &[("authorization", &format!("Basic {key}"))]).await, 401);
        let held = |base: String, id: &'static str| async move { call("GET", format!("{base}/api/traces/{id}"), &[], None).await.0 };
        assert_eq!((held(base.clone(), "aa02").await, held(base.clone(), "aa04").await, held(base.clone(), "aa06").await, held(base.clone(), "aa07").await), (404, 404, 200, 200));

        // The key appears nowhere afterwards: not in the state, not in the audit trail, not on disk.
        let now = state(base.clone()).await;
        let listed = &now["ingest"]["keys"][0];
        assert_eq!((listed["name"].as_str(), listed["hint"].as_str(), listed["last_used_ms"].is_u64()), (Some("production exporter"), Some(&key[48..]), true));
        assert!(listed.get("hash").is_none() && listed.get("key").is_none());
        assert_eq!(now["status"]["intake"]["refused_total"], 5);
        let saved = std::fs::read_to_string(dir.join("settings.json")).unwrap();
        let trail = std::fs::read_to_string(dir.join("audit.jsonl")).unwrap();
        assert!(!now.to_string().contains(&key) && !saved.contains(&key) && !trail.contains(&key));
        assert!(saved.contains(&crate::keys::hex(&sha256(key.as_bytes()))));

        // A restart keeps the key working, and a second key works beside it.
        engine.maintain();
        drop(engine);
        let base = listen(restart(&base, &dir).await, None, None).await;
        assert_eq!((export(&base, "bb01", &[]).await, export(&base, "bb02", &[("x-vigil-key", &key)]).await), (401, 200));
        let (_, second) = call("POST", format!("{base}/api/admin/keys"), &[], Some(json!({ "name": "staging" }))).await;
        let other = second["key"].as_str().unwrap().to_string();
        assert_eq!(export(&base, "bb03", &[("x-vigil-key", &other)]).await, 200);

        // Revoked, a key is refused at once; with the last one gone, ingest is open again.
        let id = listed["id"].as_str().unwrap();
        let (status, after) = call("DELETE", format!("{base}/api/admin/keys/{id}"), &[], None).await;
        assert_eq!((status, after["ingest"]["keys"].as_array().unwrap().len(), after["ingest"]["open"].as_bool()), (200, 1, Some(false)));
        assert_eq!(call("DELETE", format!("{base}/api/admin/keys/{id}"), &[], None).await.0, 404);
        assert_eq!((export(&base, "bb04", &[("x-vigil-key", &key)]).await, export(&base, "bb05", &[("x-vigil-key", &other)]).await), (401, 200));
        let id = second["id"].as_str().unwrap();
        assert_eq!(call("DELETE", format!("{base}/api/admin/keys/{id}"), &[], None).await.1["ingest"]["open"], true);
        assert_eq!(export(&base, "bb06", &[]).await, 200);
        assert_eq!(state(base.clone()).await["audit"].as_array().unwrap().iter().map(|e| e["action"].as_str().unwrap()).collect::<Vec<_>>(), ["key.revoke", "key.revoke", "key.create", "key.create"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_from_the_command_line_and_keys_from_the_page_are_both_accepted_and_only_the_admin_makes_keys() {
        let (base, dir, _engine) = serve("both", Some("a-long-enough-secret"), Some("from-the-flag")).await;
        let admin = [("authorization", "Bearer a-long-enough-secret")];
        assert_eq!(call("POST", format!("{base}/api/admin/keys"), &[], Some(json!({ "name": "mine" }))).await.0, 401);
        assert_eq!(call("POST", format!("{base}/api/admin/keys"), &[("authorization", "Bearer from-the-flag")], Some(json!({ "name": "mine" }))).await.0, 401, "an ingest key is not an admin key");
        let (status, state) = call("GET", format!("{base}/api/admin/state"), &admin, None).await;
        assert_eq!((status, state["ingest"]["open"].as_bool(), state["ingest"]["flag_key"].as_bool()), (200, Some(false), Some(true)));
        let (status, made) = call("POST", format!("{base}/api/admin/keys"), &admin, Some(json!({ "name": "  mine  " }))).await;
        assert_eq!((status, made["name"].as_str()), (201, Some("mine")));
        let key = made["key"].as_str().unwrap().to_string();
        assert_eq!(export(&base, "cc01", &[]).await, 401);
        assert_eq!(export(&base, "cc02", &[("x-vigil-key", "from-the-flag")]).await, 200);
        assert_eq!(export(&base, "cc03", &[("x-vigil-key", &key)]).await, 200);
        assert_eq!(export(&base, "cc04", &[("x-vigil-key", "a-long-enough-secret")]).await, 401, "the admin key is not an ingest key");
        let id = made["id"].as_str().unwrap();
        assert_eq!(call("DELETE", format!("{base}/api/admin/keys/{id}"), &[], None).await.0, 401);
        assert_eq!(export(&base, "cc05", &[("x-vigil-key", &key)]).await, 200);
        assert_eq!(call("DELETE", format!("{base}/api/admin/keys/{id}"), &admin, None).await.0, 200);
        assert_eq!((export(&base, "cc06", &[("x-vigil-key", &key)]).await, export(&base, "cc07", &[("x-vigil-key", "from-the-flag")]).await), (401, 200));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn alerts_are_off_until_an_address_is_saved_and_a_test_says_whether_it_arrived() {
        let (base, dir, _engine) = serve("alerts", None, None).await;
        let (put, test) = (format!("{base}/api/admin/alerts"), format!("{base}/api/admin/alerts/test"));
        let (_, state) = call("GET", format!("{base}/api/admin/state"), &[], None).await;
        assert_eq!(state["alerts"], json!({ "url": null, "waiting": 0, "last": null }));
        assert_eq!(call("POST", test.clone(), &[], None).await.0, 409);
        for bad in [json!({ "url": "ftp://hooks.example/x" }), json!({ "url": "" }), json!({}), json!({ "url": "http://a", "to": "b" })] {
            let (status, answer) = call("PUT", put.clone(), &[], Some(bad.clone())).await;
            assert!(status == 400 && answer["error"].is_string(), "{bad}: {status} {answer}");
        }
        // An address that turns the message down (ingest, which wants traces), and one where nothing listens.
        let (status, state) = call("PUT", put.clone(), &[], Some(json!({ "url": format!("{base}/v1/traces?token=s3cret") }))).await;
        assert_eq!((status, state["alerts"]["url"].as_str()), (200, Some(format!("{base}/v1/traces?token=s3cret").as_str())));
        assert!(state["audit"][0]["action"] == "alerts.update" && !state["audit"].to_string().contains("s3cret"));
        let (status, answer) = call("POST", test.clone(), &[], None).await;
        assert!(status == 502 && answer["error"].as_str().unwrap().contains("answered 400"), "{status} {answer}");
        call("PUT", put.clone(), &[], Some(json!({ "url": "http://127.0.0.1:9/x" }))).await;
        let (status, answer) = call("POST", test.clone(), &[], None).await;
        assert!(status == 502 && answer["error"].as_str().unwrap().contains("could not reach 127.0.0.1:9"), "{status} {answer}");
        // A receiver that takes it.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let (sender, heard) = std::sync::mpsc::channel::<Value>();
        let receiver = Router::new().route("/", post(move |Json(body): Json<Value>| async move { let _ = sender.send(body); }));
        tokio::spawn(async move { axum::serve(listener, receiver).await.unwrap() });
        call("PUT", put.clone(), &[], Some(json!({ "url": url }))).await;
        assert_eq!(call("POST", test.clone(), &[], None).await.0, 200);
        assert_eq!(heard.try_recv().unwrap()["event"], "test");
        let (status, state) = call("DELETE", put, &[], None).await;
        assert_eq!((status, &state["alerts"]["url"], state["audit"][0]["detail"].as_str()), (200, &Value::Null, Some("turned off")));
        assert_eq!(call("POST", test, &[], None).await.0, 409);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_people_make_changes_and_the_audit_trail_names_each_of_them() {
        let (base, dir, engine) = serve("people", Some("a-long-enough-secret"), None).await;
        let shared = [("authorization", "Bearer a-long-enough-secret")];
        let people = format!("{base}/api/admin/people");
        assert_eq!(call("POST", people.clone(), &[], Some(json!({ "name": "Ada" }))).await.0, 401, "nobody gives themselves a key");
        for bad in [json!({ "name": "" }), json!({}), json!({ "name": "Shared admin key" }), json!({ "name": "x".repeat(61) })] {
            assert_eq!(call("POST", people.clone(), &shared, Some(bad.clone())).await.0, 400, "{bad}");
        }
        let mut keys = Vec::new();
        for name in ["Ada Obi", " Ben "] {
            let (status, made) = call("POST", people.clone(), &shared, Some(json!({ "name": name }))).await;
            assert_eq!((status, made["name"].as_str()), (201, Some(name.trim())));
            keys.push((made["key"].as_str().unwrap().to_string(), made["id"].as_str().unwrap().to_string()));
        }
        assert_eq!(call("POST", people.clone(), &shared, Some(json!({ "name": "ada obi" }))).await.0, 409, "two people under one name could not be told apart");
        let (ada, ben) = (format!("Bearer {}", keys[0].0), keys[1].0.clone());
        let (ada, ben) = ([("authorization", ada.as_str())], [("x-vigil-admin-key", ben.as_str())]);

        // Each changes something with their own key, and so does someone with the key they share.
        let limits = serde_json::to_value(Limits { loop_repeats: 4, ..Limits::default() }).unwrap();
        assert_eq!(call("PUT", format!("{base}/api/admin/detectors"), &ada, Some(limits)).await.0, 200);
        assert_eq!(call("PUT", format!("{base}/api/admin/retention"), &ben, Some(json!({ "max_runs": 500 }))).await.0, 200);
        assert_eq!(call("DELETE", format!("{base}/api/admin/prices"), &shared, None).await.0, 200);
        let (_, state) = call("GET", format!("{base}/api/admin/state"), &ada, None).await;
        let trail = |state: &Value| state["audit"].as_array().unwrap().iter().map(|e| (e["action"].as_str().unwrap().to_string(), e["by"].as_str().unwrap_or("").to_string())).collect::<Vec<_>>();
        let expected = [("prices.reset", "shared admin key"), ("retention.update", "Ben"), ("detectors.update", "Ada Obi"), ("admin.create", "shared admin key"), ("admin.create", "shared admin key")].map(|(a, b)| (a.to_string(), b.to_string()));
        assert_eq!(trail(&state), expected);
        assert_eq!((state["access"]["you"].as_str(), state["access"]["your_key"].as_str()), (Some("Ada Obi"), Some(keys[0].1.as_str())));
        assert!(state["access"]["people"].as_array().unwrap().iter().all(|p| p["last_used_ms"].is_u64() && p.get("hash").is_none()));

        // The names and the keys outlive a restart, and no key is written down anywhere.
        drop(engine);
        let base = listen(restart(&base, &dir).await, Some("a-long-enough-secret"), None).await;
        let (_, state) = call("GET", format!("{base}/api/admin/state"), &ben, None).await;
        assert_eq!(trail(&state), expected);
        for file in ["settings.json", "audit.jsonl"] {
            let text = std::fs::read_to_string(dir.join(file)).unwrap();
            assert!(keys.iter().all(|(key, _)| !text.contains(key) && !state.to_string().contains(key)), "{file}");
        }
        // Ben takes Ada's key away: it opens nothing from then on, and the trail says who did it.
        assert_eq!(call("DELETE", format!("{base}/api/admin/people/{}", keys[0].1), &ben, None).await.0, 200);
        assert_eq!(call("DELETE", format!("{base}/api/admin/people/{}", keys[0].1), &ben, None).await.0, 404);
        assert_eq!(call("GET", format!("{base}/api/admin/state"), &ada, None).await.0, 401);
        let (_, state) = call("GET", format!("{base}/api/admin/state"), &ben, None).await;
        assert_eq!((state["audit"][0]["action"].as_str(), state["audit"][0]["by"].as_str()), (Some("admin.revoke"), Some("Ben")));
        assert!(state["audit"][0]["detail"].as_str().unwrap().starts_with("Ada Obi"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_first_admin_key_closes_an_open_admin_api_and_the_last_is_kept_where_the_network_could_reach_it() {
        let (base, dir, engine) = serve("first-person", None, None).await;
        let state = format!("{base}/api/admin/state");
        assert_eq!(call("GET", state.clone(), &[], None).await.1["access"]["admin_key"], false);
        let (status, made) = call("POST", format!("{base}/api/admin/people"), &[], Some(json!({ "name": "Ada" }))).await;
        assert_eq!((status, &made["state"]["audit"][0]["by"]), (201, &Value::Null), "nobody had a name yet");
        let (key, id) = (made["key"].as_str().unwrap(), made["id"].as_str().unwrap());
        let (status, refused) = call("GET", state.clone(), &[], None).await;
        assert_eq!((status, refused["admin_key"].as_bool()), (401, Some(true)));
        assert_eq!(call("GET", state.clone(), &[("x-vigil-admin-key", key)], None).await.0, 200);
        assert_eq!(call("GET", format!("{base}/api/meta"), &[], None).await.0, 200, "the runs are as open as they were");
        // On an address others can reach, that key is the lock on the door.
        assert!(access("0.0.0.0", None, true).unwrap().is_none() && access("0.0.0.0", None, false).is_err());
        assert!(matches!(engine.remove_person(id, true, None), Err(Refused::Conflict(why)) if why.contains("only admin key")));
        assert_eq!(call("DELETE", format!("{base}/api/admin/people/{id}"), &[("x-vigil-admin-key", key)], None).await.0, 200);
        assert_eq!(call("GET", state, &[], None).await.0, 200, "with no key left the page is open to this machine again");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
