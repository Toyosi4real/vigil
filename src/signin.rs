//! Who may look. With `VIGIL_READ_KEY` set, every page and every answer of the API wants a read key, except ingest,
//! which has keys of its own. Without it anyone who can reach the server can read the runs, as on a developer's own machine.
//!
//! A program sends the key with each request, as `Authorization: Bearer <key>`. A browser is given a page to type it into
//! and gets a cookie in return, which also covers what cannot carry a header: the page itself and the live stream. The
//! cookie holds when it runs out and a signature made with the key, so sign-ins outlive a restart without being stored
//! anywhere, and taking a key away ends every sign-in made with it.
//!
//! Someone with an admin key of their own signs in with that, in the same place and the same way. Such a sign-in also
//! says who it is, which the admin API goes by.

use crate::api::{asset, bearer, App};
use crate::engine::{now_ns, Person};
use crate::keys::{digest, hex, hmac, same, sha256};
use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;
use std::sync::Arc;

/// The environment variable that holds the read keys, separated by commas, and the shortest one accepted.
pub const KEY_VARIABLE: &str = "VIGIL_READ_KEY";
const KEY_LENGTH: usize = crate::admin::KEY_LENGTH;
/// How long a browser stays signed in.
const SIGNED_IN_S: u64 = 30 * 24 * 3_600;
/// What the page shown to someone not signed in is made of. It says nothing about the runs.
const OPEN: [&str; 4] = ["/style.css", "/theme.js", "/sign-in.js", "/api/sign-in"];

/// The digests of the read keys. With none, everyone may look.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Readers(Vec<[u8; 32]>);

impl Readers {
    /// Reads the variable's value. Nothing in it means no key; a key too short to be worth having is an error.
    pub fn from(text: Option<&str>) -> Result<Self, String> {
        let keys: Vec<&str> = text.unwrap_or("").split(',').map(str::trim).filter(|key| !key.is_empty()).collect();
        if keys.is_empty() && text.is_some_and(|text| !text.trim().is_empty()) {
            return Err(format!("{KEY_VARIABLE} holds commas and no key"));
        }
        if let Some(short) = keys.iter().map(|key| key.chars().count()).find(|length| *length < KEY_LENGTH) {
            return Err(format!("each key in {KEY_VARIABLE} must be at least {KEY_LENGTH} characters long; one is {short}. A comma separates two keys"));
        }
        Ok(Self(keys.iter().map(|key| sha256(key.as_bytes())).collect()))
    }

    pub fn open(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether the request carries a read key, or the cookie of a sign-in with one that has not run out.
    fn admits(&self, headers: &HeaderMap, now_s: u64) -> bool {
        bearer(headers).is_some_and(|given| holder(self.0.iter(), given).is_some()) || self.0.iter().any(|key| signed_in(key, headers, now_s))
    }
}

/// Which of `keys`, all of them digests, was sent. Each is compared every time, so the time taken tells nothing.
fn holder<'a>(keys: impl Iterator<Item = &'a [u8; 32]>, given: &str) -> Option<&'a [u8; 32]> {
    let sent = sha256(given.as_bytes());
    keys.fold(None, |found, key| if same(&sent, key) { Some(key) } else { found })
}

/// Whether the request carries the cookie of a sign-in with this key that has not run out.
pub fn signed_in(key: &[u8; 32], headers: &HeaderMap, now_s: u64) -> bool {
    cookies(headers, &cookie_name(key)).any(|value| valid(key, value, now_s))
}

/// The person whose key was sent, among those who have one of their own.
pub fn named<'a>(people: &'a [Person], given: &str) -> Option<&'a Person> {
    let key = holder(people.iter().map(|person| &person.digest), given)?;
    people.iter().find(|person| person.digest == *key)
}

/// Browsers share a host's cookies between its ports. A name that depends on the key keeps two servers on one machine
/// from signing each other's readers out.
fn cookie_name(key: &[u8; 32]) -> String {
    format!("vigil_session_{}", hex(&hmac(key, b"cookie name")[..4]))
}

fn cookies<'a>(headers: &'a HeaderMap, name: &'a str) -> impl Iterator<Item = &'a str> {
    headers.get_all(header::COOKIE).iter().filter_map(|line| line.to_str().ok()).flat_map(|line| line.split(';'))
        .filter_map(move |pair| pair.trim().split_once('=').filter(|(given, _)| *given == name).map(|(_, value)| value))
}

fn signature(key: &[u8; 32], until_s: u64) -> [u8; 32] {
    hmac(key, format!("signed in until {until_s}").as_bytes())
}

fn valid(key: &[u8; 32], value: &str, now_s: u64) -> bool {
    let Some((until, signed)) = value.split_once('.') else { return false };
    let (Ok(until), Some(signed)) = (until.parse::<u64>(), digest(signed)) else { return false };
    same(&signature(key, until), &signed) && now_s < until
}

pub fn now_s() -> u64 {
    now_ns() / 1_000_000_000
}

/// Stands before every route. What is not named as open needs a read key, so a route added later does too.
pub async fn guard(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    let path = request.uri().path();
    // Ingest has its own keys: an exporter has no business reading, nor a reader sending.
    if app.read.open() || path.starts_with("/v1/") || OPEN.contains(&path) {
        return next.run(request).await;
    }
    let (headers, people) = (request.headers(), app.engine.people());
    // The shared admin key does more than a read key, and a request has room for only one.
    let admin = path.starts_with("/api/admin/") && crate::admin::locked(app.admin.as_ref(), &people) && crate::admin::allowed(app.admin.as_ref(), &people, headers, now_s()).is_ok();
    let person = || bearer(headers).is_some_and(|given| named(&people, given).is_some()) || people.iter().any(|person| signed_in(&person.digest, headers, now_s()));
    let mut response = if admin || app.read.admits(headers, now_s()) || person() {
        next.run(request).await
    } else {
        let mut refusal = if path.starts_with("/api/") || path == "/metrics" {
            (StatusCode::UNAUTHORIZED, Json(json!({ "error": "this server needs a read key: send it as Authorization: Bearer <key>", "read_key": true }))).into_response()
        } else {
            (StatusCode::UNAUTHORIZED, asset("text/html; charset=utf-8", include_str!("../ui/sign-in.html"))).into_response()
        };
        // By this the dashboard tells a sign-in that ran out from a wrong admin key.
        refusal.headers_mut().insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer realm=\"vigil-read\""));
        refusal
    };
    // Nothing that took a key to see is left behind in a cache.
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// The `Set-Cookie` line. No script can read the cookie, and other sites' pages cannot send requests with it. Vigil itself
/// speaks plain HTTP; behind a proxy that adds TLS, and says so, the cookie is kept to TLS.
fn cookie(key: &[u8; 32], value: &str, age_s: u64, headers: &HeaderMap) -> String {
    let secure = headers.get("x-forwarded-proto").and_then(|v| v.to_str().ok()).is_some_and(|proto| proto.eq_ignore_ascii_case("https"));
    format!("{}={value}; Path=/; Max-Age={age_s}; HttpOnly; SameSite=Lax{}", cookie_name(key), if secure { "; Secure" } else { "" })
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Given {
    key: String,
}

/// Takes a read key, or a person's admin key, and answers with the cookie that stands for it.
pub async fn sign_in(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Response {
    let given: Given = match crate::admin::read(&headers, &body) {
        Ok(given) => given,
        Err(refusal) => return refusal,
    };
    if app.read.open() {
        return crate::api::problem(StatusCode::CONFLICT, format!("this server has no read key, so there is nothing to sign in to. Set {KEY_VARIABLE} to require one"));
    }
    let people = app.engine.people();
    let Some(key) = holder(app.read.0.iter().chain(people.iter().map(|person| &person.digest)), given.key.trim()) else {
        return crate::api::problem(StatusCode::UNAUTHORIZED, "That is not a read key of this server, nor anyone's admin key.");
    };
    let until = now_s() + SIGNED_IN_S;
    let line = cookie(key, &format!("{until}.{}", hex(&signature(key, until))), SIGNED_IN_S, &headers);
    ([(header::SET_COOKIE, line), (header::CACHE_CONTROL, "no-store".into())], Json(json!({ "ok": true }))).into_response()
}

/// Takes this browser's cookie away.
pub async fn sign_out(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    let mut response = Json(json!({ "ok": true })).into_response();
    for key in app.read.0.iter().chain(app.engine.people().iter().map(|person| &person.digest)) {
        if let Ok(line) = HeaderValue::from_str(&cookie(key, "", 0, &headers)) {
            response.headers_mut().append(header::SET_COOKIE, line);
        }
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::tests::{call, listen_reading, serve};

    const KEY: &str = "a-long-enough-read-key";
    const OTHER: &str = "another-key-for-reading";
    const ADMIN: &str = "a-long-enough-secret";

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        pairs.iter().map(|(name, value)| (header::HeaderName::from_bytes(name.as_bytes()).unwrap(), value.parse().unwrap())).collect()
    }

    #[test]
    fn read_keys_are_listed_with_commas_and_a_short_one_is_refused() {
        for nothing in [None, Some(""), Some("  ")] {
            assert!(Readers::from(nothing).unwrap().open(), "{nothing:?}");
        }
        assert!(Readers::from(Some(",")).is_err(), "a slip is not taken for a server that is meant to be open");
        assert!(Readers::from(Some("short")).unwrap_err().contains("at least 16"));
        assert!(Readers::from(Some(&format!("{KEY},short"))).is_err());
        let both = Readers::from(Some(&format!("{KEY}, {OTHER},"))).unwrap();
        for (given, good) in [(KEY, true), (OTHER, true), ("", false), (&KEY[1..], false), (&format!("{KEY}, {OTHER}"), false)] {
            assert_eq!(both.admits(&headers(&[("authorization", &format!("Bearer {given}"))]), 0), good, "{given}");
        }
    }

    #[test]
    fn a_cookie_holds_until_it_runs_out_or_its_key_is_taken_away_and_cannot_be_made_without_the_key() {
        let (both, one) = (Readers::from(Some(&format!("{KEY},{OTHER}"))).unwrap(), Readers::from(Some(OTHER)).unwrap());
        let key = sha256(KEY.as_bytes());
        let (name, signed) = (cookie_name(&key), hex(&signature(&key, 1_000)));
        let with = |value: String| headers(&[("cookie", &format!("theme=dark; {name}={value}; x=y"))]);
        let good = with(format!("1000.{signed}"));
        assert!(both.admits(&good, 999));
        assert!(!both.admits(&good, 1_000), "it has run out");
        assert!(!one.admits(&good, 999), "the key it was made with is gone");
        for bad in [format!("2000.{signed}"), format!("1000.{}", hex(&key)), format!("1000.{}", &signed[1..]), "1000.".into(), signed.clone(), String::new()] {
            assert!(!both.admits(&with(bad.clone()), 1), "{bad}");
        }
        assert_ne!(name, cookie_name(&sha256(OTHER.as_bytes())), "two servers on one host keep their cookies apart");
    }

    /// Every route there is, as the router's own source lists them, so that one added later is tested too.
    fn routes() -> Vec<(&'static str, String)> {
        let listed: Vec<(&str, String)> = [include_str!("api.rs"), include_str!("admin.rs")].iter().flat_map(|source| source.lines()).filter_map(|line| {
            let (path, handler) = line.trim().strip_prefix(".route(\"")?.split_once("\", ")?;
            let method = ["get", "post", "put", "delete"].into_iter().find(|method| handler.starts_with(&format!("{method}(")))?;
            Some((method, path.replace("{id}", "0123456789abcdef")))
        }).collect();
        assert!(listed.len() > 25, "{listed:?}");
        listed
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn with_a_read_key_every_page_and_every_answer_requires_it() {
        let (_, dir, engine) = serve("read", None, None).await;
        for admin in [None, Some(ADMIN)] {
            let base = listen_reading(engine.clone(), admin, None, KEY).await;
            for (method, path) in routes() {
                if path == "/v1/traces" || OPEN.contains(&path.as_str()) {
                    continue;
                }
                let method = method.to_uppercase();
                for wrong in [&[][..], &[("authorization", "Bearer a-long-enough-read-keY")], &[("cookie", "vigil_session=1")], &[("x-vigil-key", KEY)]] {
                    let (status, answer) = call(&method, format!("{base}{path}"), wrong, None).await;
                    assert_eq!(status, 401, "{method} {path} with {wrong:?}");
                    if path.starts_with("/api/") || path == "/metrics" {
                        assert!(answer["error"].as_str().unwrap().contains("read key") && answer["read_key"] == true, "{path}: {answer}");
                    }
                }
            }
            for path in ["/nothing-here", "/api/nothing-here", "/api//meta", "//api/meta", "/%61pi/meta", "/index.html"] {
                assert_eq!(call("GET", format!("{base}{path}"), &[], None).await.0, 401, "{path}");
            }
            // With the key each page and figure is there as before.
            let key = [("authorization", "Bearer a-long-enough-read-key")];
            for path in ["/", "/app.js", "/api/meta", "/api/overview", "/api/traces", "/api/issues", "/metrics"] {
                assert_eq!(call("GET", format!("{base}{path}"), &key, None).await.0, 200, "{path}");
            }
            // A read key reads. What the Admin page does takes the admin key, where there is one.
            assert_eq!(call("GET", format!("{base}/api/admin/state"), &key, None).await.0, if admin.is_some() { 401 } else { 200 });
        }
        let base = listen_reading(engine.clone(), Some(ADMIN), None, KEY).await;
        let admin = [("authorization", "Bearer a-long-enough-secret")];
        assert_eq!(call("GET", format!("{base}/api/admin/state"), &admin, None).await.0, 200);
        assert_eq!(call("GET", format!("{base}/api/meta"), &admin, None).await.0, 401, "the admin key opens the admin API only");
        // Ingest goes by its own keys, and an ingest key shows nobody a run.
        let base = listen_reading(engine, None, Some("ingest-secret"), KEY).await;
        let empty = Some(json!({ "resourceSpans": [] }));
        assert_eq!(call("POST", format!("{base}/v1/traces"), &[("x-vigil-key", "ingest-secret")], empty.clone()).await.0, 200);
        assert_eq!(call("POST", format!("{base}/v1/traces"), &[("authorization", "Bearer a-long-enough-read-key")], empty).await.0, 401);
        assert_eq!(call("GET", format!("{base}/api/traces"), &[("authorization", "Bearer ingest-secret")], None).await.0, 401);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_browser_signs_in_with_the_key_reads_with_the_cookie_and_signs_out() {
        let (open, dir, engine) = serve("sign-in", None, None).await;
        assert_eq!(call("GET", format!("{open}/api/meta"), &[], None).await.1["read_key"], false);
        assert_eq!(call("POST", format!("{open}/api/sign-in"), &[], Some(json!({ "key": KEY }))).await.0, 409, "there is nothing to sign in to");

        let base = listen_reading(engine.clone(), None, None, KEY).await;
        for path in OPEN.iter().filter(|path| !path.starts_with("/api/")) {
            assert_eq!(call("GET", format!("{base}{path}"), &[], None).await.0, 200, "the sign-in page needs {path}");
        }
        let post = |path: &str, key: &str, more: &str| {
            let request = ureq::post(&format!("{base}{path}")).set("cookie", more).set("x-forwarded-proto", if more == "tls" { "https" } else { "http" });
            let body = json!({ "key": key }).to_string();
            async move {
                tokio::task::spawn_blocking(move || match request.set("content-type", "application/json").send_string(&body) {
                    Ok(answer) | Err(ureq::Error::Status(_, answer)) => (answer.status(), answer.header("set-cookie").map(str::to_string)),
                    Err(other) => panic!("{other}"),
                }).await.unwrap()
            }
        };
        assert_eq!(post("/api/sign-in", "a-long-enough-read-keY", "").await, (401, None));
        let (status, line) = post("/api/sign-in", KEY, "").await;
        let line = line.unwrap();
        assert!(status == 200 && line.contains("; HttpOnly; SameSite=Lax") && !line.contains("Secure") && !line.contains(KEY), "{line}");
        assert!(post("/api/sign-in", KEY, "tls").await.1.unwrap().ends_with("; Secure"));

        let cookie = line.split(';').next().unwrap().to_string();
        let signed_in = [("cookie", cookie.as_str())];
        for path in ["/", "/app.js", "/api/meta", "/api/overview", "/api/admin/state"] {
            assert_eq!(call("GET", format!("{base}{path}"), &signed_in, None).await.0, 200, "{path}");
        }
        assert_eq!(call("GET", format!("{base}/api/meta"), &signed_in, None).await.1["read_key"], true);
        // The live stream, which a browser cannot give a header. It never ends, so only its beginning is read.
        let (address, asked) = (base.trim_start_matches("http://").to_string(), format!("GET /api/stream HTTP/1.1\r\nhost: localhost\r\ncookie: {cookie}\r\n\r\n"));
        let begins = tokio::task::spawn_blocking(move || {
            use std::io::{Read, Write};
            let mut stream = std::net::TcpStream::connect(address).unwrap();
            stream.write_all(asked.as_bytes()).unwrap();
            let mut first = [0u8; 15];
            stream.read_exact(&mut first).unwrap();
            String::from_utf8_lossy(&first).into_owned()
        }).await.unwrap();
        assert_eq!(begins, "HTTP/1.1 200 OK");

        // Another start with the same key still knows the browser; one with another key does not.
        assert_eq!(call("GET", format!("{}/api/meta", listen_reading(engine.clone(), None, None, KEY).await), &signed_in, None).await.0, 200);
        assert_eq!(call("GET", format!("{}/api/meta", listen_reading(engine, None, None, OTHER).await), &signed_in, None).await.0, 401);

        assert_eq!(post("/api/sign-out", "", "").await.0, 401, "another site's page, whose requests come without the cookie, signs nobody out");
        let (status, line) = post("/api/sign-out", "", &cookie).await;
        assert!(status == 200 && line.unwrap().contains("=; Path=/; Max-Age=0;"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn someone_with_an_admin_key_signs_in_with_it_and_is_known_by_name_until_it_is_revoked() {
        let (_, dir, engine) = serve("sign-in-named", None, None).await;
        let (saved, key) = engine.add_person("Ada", None).unwrap();
        let base = listen_reading(engine.clone(), Some(ADMIN), None, KEY).await;
        let sign_in = |key: &str| {
            let (url, body) = (format!("{base}/api/sign-in"), json!({ "key": key }).to_string());
            async move {
                tokio::task::spawn_blocking(move || match ureq::post(&url).set("content-type", "application/json").send_string(&body) {
                    Ok(answer) => answer.header("set-cookie").and_then(|line| line.split(';').next()).map(str::to_string),
                    Err(ureq::Error::Status(401, _)) => None,
                    Err(other) => panic!("{other}"),
                }).await.unwrap()
            }
        };
        assert_eq!(sign_in(ADMIN).await, None, "the shared admin key is for the admin API only");
        let (hers, readers) = (sign_in(&key).await.unwrap(), sign_in(KEY).await.unwrap());
        let (state, meta) = (format!("{base}/api/admin/state"), format!("{base}/api/meta"));
        // One sign-in opens the runs and the Admin page, and what she changes there carries her name.
        assert_eq!(call("GET", meta.clone(), &[("cookie", &hers)], None).await.0, 200);
        let page = [("cookie", hers.as_str()), ("x-vigil-page", "1")];
        assert_eq!(call("GET", state.clone(), &page, None).await.1["access"]["you"], "Ada");
        let (status, now) = call("DELETE", format!("{base}/api/admin/alerts"), &page, None).await;
        assert_eq!((status, now["audit"][0]["by"].as_str()), (200, Some("Ada")));
        // A browser sends the cookie along with what another page on this host asks for, but not the header.
        assert_eq!(call("DELETE", format!("{base}/api/admin/alerts"), &[("cookie", &hers)], None).await.0, 401);
        // Someone who signed in to read does not get to change anything.
        assert_eq!(call("GET", state.clone(), &[("cookie", &readers), ("x-vigil-page", "1")], None).await.0, 401);
        // Her key works for a program as well. Once it is revoked, neither it nor the sign-in does.
        let bearer = format!("Bearer {key}");
        assert_eq!(call("GET", meta.clone(), &[("authorization", &bearer)], None).await.0, 200);
        engine.remove_person(&saved.id, false, None).unwrap();
        assert_eq!(call("GET", meta.clone(), &[("authorization", &bearer)], None).await.0, 401);
        assert_eq!(call("GET", meta, &page, None).await.0, 401);
        assert_eq!(call("GET", state, &page, None).await.0, 401);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
