//! Requests Vigil makes itself: alerts to a webhook, and the traces of `vigil send`.

use std::time::Duration;
use ureq::tls::{Certificate, RootCerts, TlsConfig};

/// A client for `url` that goes by the certificate authorities this machine trusts.
pub fn agent_for(url: &str, timeout: Option<Duration>) -> Result<ureq::Agent, String> {
    // Looking them up takes a moment, and plain HTTP has no use for them.
    Ok(agent(timeout, if url.starts_with("https://") { trusted()? } else { RootCerts::WebPki }))
}

/// A client that talks to the address it is given and nowhere else: it follows no redirect and uses no proxy. An answer
/// that says no is an answer, not an error.
pub fn agent(timeout: Option<Duration>, authorities: RootCerts) -> ureq::Agent {
    let tls = TlsConfig::builder().root_certs(authorities).build();
    ureq::Agent::config_builder().http_status_as_error(false).max_redirects(0).proxy(None).timeout_global(timeout).tls_config(tls).build().new_agent()
}

/// The certificate authorities this machine trusts, so that one a company runs for itself counts here too. A bare
/// container may have none; the list browsers start from, which Vigil carries, stands in for them there.
fn trusted() -> Result<RootCerts, String> {
    let found = rustls_native_certs::load_native_certs();
    if !found.certs.is_empty() {
        return Ok(RootCerts::from(found.certs.iter().map(|certificate| Certificate::from_der(certificate).to_owned())));
    }
    // Someone who names the authorities to trust means those, and not others in their place.
    for name in ["SSL_CERT_FILE", "SSL_CERT_DIR"] {
        if std::env::var_os(name).is_some_and(|value| !value.is_empty()) {
            return Err(format!("{name} names no certificate Vigil could read{}", found.errors.first().map(|error| format!(": {error}")).unwrap_or_default()));
        }
    }
    Ok(RootCerts::WebPki)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use ureq::http::{HeaderMap, Request};

    /// One request as a program would make it: the status, the headers and the body that came back.
    pub fn ask(method: &str, url: &str, headers: &[(&str, &str)], body: &[u8]) -> (u16, HeaderMap, Vec<u8>) {
        let request = headers.iter().fold(Request::builder().method(method).uri(url), |request, (name, value)| request.header(*name, *value));
        let agent = agent(Some(Duration::from_secs(30)), RootCerts::WebPki);
        let mut answer = if body.is_empty() { agent.run(request.body(()).unwrap()) } else { agent.run(request.body(body).unwrap()) }.unwrap();
        (answer.status().as_u16(), answer.headers().clone(), answer.body_mut().read_to_vec().unwrap())
    }
}
