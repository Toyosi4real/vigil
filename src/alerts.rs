//! Tells someone when a new critical issue appears: one HTTP POST to the address set on the Admin page, and to no other.
//! Off until that address is set.
//!
//! A run arrives in pieces, and a tool call that failed looks swallowed until its retry or the end of the run comes in.
//! So an issue is held back for a moment, looked at again, and only announced if it still stands.

use crate::engine::Inner;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Duration;

const SECOND: u64 = 1_000_000_000;
/// How long an issue must have stood before it is announced.
pub const SETTLE_NS: u64 = 10 * SECOND;
/// How long to wait for the end of a run whose top span has not arrived. Some never do: their caller reports elsewhere.
pub const UNFINISHED_NS: u64 = 120 * SECOND;
/// The first wait after a delivery that failed. It doubles each time, up to the longest.
const RETRY_NS: u64 = 15 * SECOND;
const LONGEST_RETRY_NS: u64 = 600 * SECOND;
/// The most issues spelled out in one message; the rest are counted.
const MOST_LISTED: usize = 20;
const TIMEOUT: Duration = Duration::from_secs(10);

/// Checks an address before it is saved. Only plain HTTP can be sent, so an https address is refused here, where someone
/// can do something about it, and not at the first alert.
pub fn address(url: &str) -> Result<(), String> {
    if url.starts_with("https://") {
        return Err("Vigil sends plain HTTP only. Give the http:// address of something on this machine or network that passes it on over HTTPS, such as a reverse proxy".into());
    }
    let Some(rest) = url.strip_prefix("http://") else { return Err("the address must start with http://".into()) };
    if host(url).is_empty() || rest.starts_with(':') || url.len() > 2_000 || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("that is not an address a message can be sent to; expected something like http://127.0.0.1:9000/alerts".into());
    }
    Ok(())
}

/// The host and port of an address: all of it that is shown in the audit trail, since a path often holds a secret.
pub fn host(url: &str) -> &str {
    let rest = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    authority.rsplit_once('@').map(|(_, host)| host).unwrap_or(authority)
}

/// How the last message went.
#[derive(Clone, Debug, Serialize)]
pub struct Delivery {
    pub at_ms: u64,
    pub issues: usize,
    /// Why it did not arrive, if it did not.
    pub error: Option<String>,
}

struct Candidate {
    since_ns: u64,
    reopened: bool,
}

/// The issues waiting to be announced.
#[derive(Default)]
pub struct Outbox {
    waiting: HashMap<String, Candidate>,
    failures: u32,
    retry_at_ns: u64,
    pub last: Option<Delivery>,
}

impl Outbox {
    pub fn add(&mut self, fingerprint: String, reopened: bool, now_ns: u64) {
        self.waiting.entry(fingerprint).or_insert(Candidate { since_ns: now_ns, reopened });
    }

    pub fn waiting(&self) -> usize {
        self.waiting.len()
    }

    /// Forgets what is waiting and how earlier messages went, because the address changed or alerts were turned off.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// The issues to announce now, oldest first, as they stand now. One that is no longer there, no longer critical, or
    /// was resolved in the meantime is dropped.
    pub fn due(&mut self, inner: &Inner, now_ns: u64) -> Vec<(String, Value)> {
        if now_ns < self.retry_at_ns {
            return Vec::new();
        }
        let mut out: Vec<(u64, String, Value)> = Vec::new();
        self.waiting.retain(|print, candidate| {
            let waited = now_ns.saturating_sub(candidate.since_ns);
            if waited < SETTLE_NS {
                return true;
            }
            let Some(issue) = inner.issues.get(print).filter(|issue| issue.severity >= 3 && !issue.resolved) else { return false };
            let finished = |id: &String| inner.traces.get(id).is_some_and(|trace| trace.spans.iter().any(|span| span.parent_id.is_none()));
            if waited >= UNFINISHED_NS || issue.samples.iter().any(finished) {
                out.push((candidate.since_ns, print.clone(), json!({
                    "fingerprint": print, "kind": issue.kind, "title": issue.title, "detail": issue.detail, "service": issue.service, "reopened": candidate.reopened,
                    "runs": issue.count, "first_seen_ms": issue.first_seen_ns / 1_000_000, "last_seen_ms": issue.last_seen_ns / 1_000_000,
                    "latest_run": issue.samples.first(), "path": format!("/#/traces/issue={}", escape(print)),
                })));
            }
            true
        });
        out.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        out.into_iter().map(|(_, print, value)| (print, value)).collect()
    }

    /// Takes note of how a message about `prints` went. Those that did not get through stay, to be tried again.
    pub fn settle(&mut self, prints: &[String], result: Result<(), String>, now_ns: u64) {
        match &result {
            Ok(()) => {
                for print in prints {
                    self.waiting.remove(print);
                }
                (self.failures, self.retry_at_ns) = (0, 0);
            }
            Err(_) => {
                self.retry_at_ns = now_ns + (RETRY_NS << self.failures.min(10)).min(LONGEST_RETRY_NS);
                self.failures += 1;
            }
        }
        self.last = Some(Delivery { at_ms: now_ns / 1_000_000, issues: prints.len(), error: result.err() });
    }
}

/// Percent-encodes a fingerprint for the dashboard's address.
fn escape(text: &str) -> String {
    text.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

/// The message for some issues. `text` says it in a sentence, under the name chat tools read; `issues` holds the details.
pub fn message(issues: &[Value]) -> Value {
    let line = |issue: &Value| format!("{} ({}){}", issue["title"].as_str().unwrap_or(""), issue["service"].as_str().unwrap_or(""), if issue["reopened"] == true { ", which had been resolved" } else { "" });
    let text = match issues {
        [one] => format!("Vigil found a new critical issue: {}", line(one)),
        many => format!("Vigil found {} new critical issues: {}{}", many.len(), many.iter().take(3).map(line).collect::<Vec<_>>().join("; "), if many.len() > 3 { "; and more" } else { "" }),
    };
    json!({ "event": "issues.opened", "text": text, "total": issues.len(), "issues": &issues[..issues.len().min(MOST_LISTED)] })
}

/// The message the "Send a test" button sends.
pub fn test_message() -> Value {
    json!({ "event": "test", "text": "This is a test from Vigil. New critical issues will be announced here.", "total": 0, "issues": [] })
}

/// Sends one message. Redirects are not followed: the message goes where the admin said or nowhere.
pub fn post(url: &str, message: &Value) -> Result<(), String> {
    match crate::web::agent(Some(TIMEOUT)).post(url).header("content-type", "application/json").send(message.to_string()) {
        Ok(response) if response.status().is_success() => Ok(()),
        Ok(response) if response.status().is_redirection() => Err(format!("{} answered {}, and redirects are not followed", host(url), response.status().as_u16())),
        Ok(response) => Err(format!("{} answered {}", host(url), response.status().as_u16())),
        // These words repeat the whole address, which may hold a secret.
        Err(ureq::Error::BadUri(_)) => Err(format!("the address at {} is not one a message can be sent to", host(url))),
        Err(error) => Err(format!("could not reach {}: {error}", host(url))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::tests::{config, scratch, span};
    use crate::engine::{now_ns, Engine};
    use crate::model::{Kind, Span};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::sync::mpsc::{channel, Receiver, TryRecvError};

    /// A webhook on this machine: answers each request with the next of `answers`, then with 200, and passes on what it was sent.
    fn listener(answers: &'static [&'static str]) -> (String, Receiver<Value>) {
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/hook/s3cret", socket.local_addr().unwrap());
        let (sender, receiver) = channel();
        std::thread::spawn(move || {
            for (index, stream) in socket.incoming().enumerate() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some(value) = line.to_lowercase().strip_prefix("content-length:") { length = value.trim().parse().unwrap(); }
                    if line == "\r\n" { break; }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let answer = answers.get(index).copied().unwrap_or("200 OK");
                write!(stream, "HTTP/1.1 {answer}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").unwrap();
                if sender.send(serde_json::from_slice(&body).unwrap()).is_err() { return; }
            }
        });
        (url, receiver)
    }

    fn failed(trace: &str, tool: &str, at: u64) -> Span {
        Span { tool: Some(tool.into()), error: Some("upstream down".into()), ..span(trace, "tool", Some("root"), Kind::Tool, at) }
    }
    fn end(trace: &str, at: u64) -> Span {
        span(trace, "root", None, Kind::Agent, at)
    }

    #[test]
    fn a_new_critical_issue_is_announced_once_and_again_only_after_it_was_resolved() {
        let dir = scratch("alert-once");
        let engine = Engine::open(config(&dir)).unwrap();
        let (url, heard) = listener(&[]);
        let now = now_ns();
        // Off until an address is given: an issue from before then is not news.
        engine.ingest(vec![end("t0", now), failed("t0", "old_tool", now)]).unwrap();
        engine.deliver_alerts(now + 2 * SETTLE_NS);
        engine.set_alerts(Some(&url), None).unwrap();
        engine.ingest(vec![end("t1", now), failed("t1", "old_tool", now)]).unwrap();
        engine.ingest(vec![end("t2", now), failed("t2", "lookup_order", now)]).unwrap();
        engine.deliver_alerts(now + SECOND);
        assert_eq!(heard.try_recv(), Err(TryRecvError::Empty), "not before it has stood for a moment");
        engine.deliver_alerts(now + 2 * SETTLE_NS);
        let told = heard.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!((told["event"].as_str(), told["total"].as_u64()), (Some("issues.opened"), Some(1)));
        assert_eq!(told["text"], "Vigil found a new critical issue: lookup_order failed but the run reported success (support-agent)");
        let issue = &told["issues"][0];
        assert_eq!((issue["kind"].as_str(), issue["latest_run"].as_str(), issue["runs"].as_u64(), issue["reopened"].as_bool()), (Some("tool_swallowed"), Some("t2"), Some(1), Some(false)));
        assert_eq!(issue["path"], "/#/traces/issue=tool_swallowed%7Csupport-agent%7Clookup_order%7Cupstream%20down");
        // More runs with the same issue are not news either.
        engine.ingest(vec![end("t3", now + 1), failed("t3", "lookup_order", now + 1)]).unwrap();
        engine.deliver_alerts(now + 4 * SETTLE_NS);
        assert_eq!(heard.try_recv(), Err(TryRecvError::Empty));
        assert!(engine.alerts().2.is_some_and(|last| last.error.is_none() && last.issues == 1));
        // Resolved, and then it happens again.
        engine.resolve(issue["fingerprint"].as_str().unwrap(), true);
        let later = now_ns() + SECOND;
        engine.ingest(vec![end("t4", later), failed("t4", "lookup_order", later)]).unwrap();
        engine.deliver_alerts(now_ns() + 2 * SETTLE_NS);
        let told = heard.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(told["issues"][0]["reopened"] == true && told["text"].as_str().unwrap().ends_with("which had been resolved"), "{told}");
        // Turned off again, nothing more is sent.
        engine.set_alerts(None, None).unwrap();
        engine.ingest(vec![end("t5", now), failed("t5", "another", now)]).unwrap();
        engine.deliver_alerts(now_ns() + UNFINISHED_NS * 2);
        assert_eq!(heard.try_recv(), Err(TryRecvError::Empty));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failure_that_turns_out_to_be_retried_is_not_announced() {
        let dir = scratch("alert-retry");
        let engine = Engine::open(config(&dir)).unwrap();
        let (url, heard) = listener(&[]);
        engine.set_alerts(Some(&url), None).unwrap();
        let now = now_ns();
        // The run is still going: its top span has not come, and the tool's failure looks swallowed.
        let call = |trace: &str| span(trace, "call", Some("root"), Kind::Llm, now - 1);
        engine.ingest(vec![call("t1"), failed("t1", "lookup", now), call("t2"), failed("t2", "crawl", now)]).unwrap();
        engine.deliver_alerts(now_ns() + 3 * SETTLE_NS);
        assert_eq!((heard.try_recv(), engine.alerts().1), (Err(TryRecvError::Empty), 2), "held back while the runs are unfinished");
        engine.ingest(vec![end("t1", now - 2), Span { error: None, ..Span { span_id: "again".into(), ..failed("t1", "lookup", now + 1) } }]).unwrap();
        // The other run's top span never comes, and its failure stands: after a longer wait it is announced all the same.
        engine.deliver_alerts(now_ns() + UNFINISHED_NS + SECOND);
        let told = heard.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!((told["total"].as_u64(), told["issues"][0]["latest_run"].as_str()), (Some(1), Some("t2")));
        assert_eq!(engine.alerts().1, 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_message_that_does_not_get_through_is_tried_again_and_a_redirect_is_not_followed() {
        let dir = scratch("alert-again");
        let engine = Engine::open(config(&dir)).unwrap();
        let (url, heard) = listener(&["500 Oops", "302 Found\r\nlocation: http://127.0.0.1:9/elsewhere"]);
        engine.set_alerts(Some(&url), None).unwrap();
        let now = now_ns();
        engine.ingest(vec![end("t1", now), failed("t1", "lookup", now)]).unwrap();
        let mut at = now + 2 * SETTLE_NS;
        for said in ["answered 500", "answered 302, and redirects are not followed"] {
            engine.deliver_alerts(at);
            heard.recv_timeout(Duration::from_secs(5)).unwrap();
            let last = engine.alerts().2.unwrap().error.unwrap();
            assert!(last.contains(said) && !last.contains("s3cret"), "{last}");
            engine.deliver_alerts(at + SECOND);
            assert_eq!(heard.try_recv(), Err(TryRecvError::Empty), "not again at once");
            at += 4 * RETRY_NS;
        }
        engine.deliver_alerts(at);
        assert_eq!(heard.recv_timeout(Duration::from_secs(5)).unwrap()["total"], 1);
        assert_eq!((engine.alerts().1, engine.alerts().2.unwrap().error), (0, None));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_restart_keeps_the_address_and_does_not_announce_what_was_there_before() {
        let dir = scratch("alert-restart");
        let (url, heard) = listener(&[]);
        let now = now_ns();
        {
            let engine = Engine::open(config(&dir)).unwrap();
            engine.ingest(vec![end("t1", now), failed("t1", "lookup", now)]).unwrap();
            engine.set_alerts(Some(&url), None).unwrap();
        }
        let engine = Engine::open(config(&dir)).unwrap();
        assert_eq!(engine.alerts().0.as_deref(), Some(url.as_str()));
        engine.deliver_alerts(now_ns() + 2 * UNFINISHED_NS);
        assert_eq!(heard.try_recv(), Err(TryRecvError::Empty));
        let trail = engine.audit(1).remove(0);
        assert!(trail.action == "alerts.update" && trail.detail.contains("127.0.0.1:") && !trail.detail.contains("s3cret"), "{trail:?}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_an_address_vigil_can_send_to_is_accepted() {
        for good in ["http://127.0.0.1:9000/alerts", "http://relay.internal", "http://[::1]:80/x?token=a"] {
            assert_eq!(address(good), Ok(()), "{good}");
        }
        assert!(address("https://hooks.example/x").unwrap_err().contains("plain HTTP only"));
        for bad in ["", "relay.internal/x", "ftp://a/b", "http://", "http:///x", "http://:80/", "http://a b/", "http://a/\n"] {
            assert!(address(bad).is_err(), "{bad:?}");
        }
        assert_eq!((host("http://user:pw@relay:80/secret"), host("http://a?x=1")), ("relay:80", "a"));
    }

    #[test]
    fn many_issues_at_once_are_one_message_that_lists_the_first_and_counts_the_rest() {
        let issues: Vec<Value> = (0..30).map(|i| json!({ "title": format!("issue {i}"), "service": "a", "reopened": false })).collect();
        let told = message(&issues);
        assert_eq!((told["total"].as_u64(), told["issues"].as_array().unwrap().len()), (Some(30), MOST_LISTED));
        assert_eq!(told["text"], "Vigil found 30 new critical issues: issue 0 (a); issue 1 (a); issue 2 (a); and more");
    }
}
