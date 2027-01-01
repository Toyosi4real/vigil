//! Requests Vigil makes itself: alerts to a webhook, and the traces of `vigil send`.

use std::time::Duration;

/// A client that talks to the address it is given and nowhere else: it follows no redirect and uses no proxy. An answer
/// that says no is an answer, not an error.
pub fn agent(timeout: Option<Duration>) -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).max_redirects(0).proxy(None).timeout_global(timeout).build().new_agent()
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use ureq::http::{HeaderMap, Request};

    /// One request as a program would make it: the status, the headers and the body that came back.
    pub fn ask(method: &str, url: &str, headers: &[(&str, &str)], body: &[u8]) -> (u16, HeaderMap, Vec<u8>) {
        let request = headers.iter().fold(Request::builder().method(method).uri(url), |request, (name, value)| request.header(*name, *value));
        let agent = agent(Some(Duration::from_secs(30)));
        let mut answer = if body.is_empty() { agent.run(request.body(()).unwrap()) } else { agent.run(request.body(body).unwrap()) }.unwrap();
        (answer.status().as_u16(), answer.headers().clone(), answer.body_mut().read_to_vec().unwrap())
    }
}
