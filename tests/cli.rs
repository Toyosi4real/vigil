//! The binary itself, started the way a person or a service manager starts it.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};

fn scratch(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("vigil-cli-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// Starts `vigil serve` on a port the system picks. Returns the process, the rest of its output, and its address.
fn serve(dir: &std::path::Path, more: &[&str]) -> (std::process::Child, BufReader<std::process::ChildStdout>, String) {
    serve_with(dir, more, &[])
}

fn serve_with(dir: &std::path::Path, more: &[&str], variables: &[(&str, &str)]) -> (std::process::Child, BufReader<std::process::ChildStdout>, String) {
    let mut server = Command::new(env!("CARGO_BIN_EXE_vigil"))
        .args(["serve", "--port", "0", "--grpc-port", "0", "--data"]).arg(dir).args(more)
        .env_remove("VIGIL_ADMIN_KEY").env_remove("VIGIL_INGEST_KEY").env_remove("VIGIL_READ_KEY").envs(variables.iter().copied()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let mut out = BufReader::new(server.stdout.take().unwrap());
    // With --port 0 the system chooses the port, so the line must name the one it chose. A store that held something
    // says first what it loaded.
    let mut line = String::new();
    while !line.contains("http://") {
        line.clear();
        assert!(out.read_line(&mut line).unwrap() > 0, "the server ended without naming its address");
    }
    let base = line.split_whitespace().find(|word| word.starts_with("http://")).unwrap_or_else(|| panic!("no address in {line:?}")).to_string();
    assert!(!base.ends_with(":0"), "{line}");
    (server, out, base)
}

/// One request to a running server: the status and the JSON that came back.
fn ask(method: &str, url: &str, headers: &[(&str, &str)], body: &str) -> (u16, serde_json::Value) {
    let agent = ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().new_agent();
    let request = headers.iter().fold(ureq::http::Request::builder().method(method).uri(url), |request, (name, value)| request.header(*name, *value));
    let mut answer = if body.is_empty() { agent.run(request.body(()).unwrap()) } else { agent.run(request.header("content-type", "application/json").body(body).unwrap()) }.unwrap();
    (answer.status().as_u16(), serde_json::from_str(&answer.body_mut().read_to_string().unwrap()).unwrap())
}

fn stop(mut server: std::process::Child) {
    assert!(Command::new("kill").arg(server.id().to_string()).status().unwrap().success());
    assert!(server.wait().unwrap().success(), "a server asked to stop exits with success");
}

#[test]
fn serve_says_where_it_listens_answers_there_and_stops_cleanly_when_asked() {
    let dir = scratch("serve");
    let (server, mut out, base) = serve(&dir, &[]);
    let (_, meta) = ask("GET", &format!("{base}/api/meta"), &[], "");
    assert_eq!((meta["version"].as_str(), meta["traces"].as_u64()), (Some(env!("CARGO_PKG_VERSION")), Some(0)));

    // A second server on the same folder is turned away, and says which folder.
    let second = Command::new(env!("CARGO_BIN_EXE_vigil")).args(["serve", "--port", "0", "--grpc-port", "0", "--data"]).arg(&dir).env_remove("VIGIL_ADMIN_KEY").env_remove("VIGIL_INGEST_KEY").env_remove("VIGIL_READ_KEY").output().unwrap();
    assert!(!second.status.success());
    assert!(String::from_utf8_lossy(&second.stderr).contains("in use by another Vigil"), "{second:?}");

    // SIGTERM, as `kill`, systemd and container runtimes send it.
    stop(server);
    let mut rest = String::new();
    out.read_to_string(&mut rest).unwrap();
    assert!(rest.contains("stopped cleanly"), "{rest}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_server_stopped_the_moment_it_says_where_it_listens_still_stops_cleanly() {
    for round in 0..12 {
        let dir = scratch(&format!("at-once-{round}"));
        let (server, _out, _) = serve(&dir, &[]);
        stop(server);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn mistakes_on_the_command_line_are_named_and_exit_with_an_error() {
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_vigil")).args(args).env_remove("VIGIL_ADMIN_KEY").env_remove("VIGIL_INGEST_KEY").env_remove("VIGIL_READ_KEY").output().unwrap();
        (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    for (args, said) in [
        (&["serve", "--prot", "1"][..], "unknown option \"--prot\""),
        (&["serve", "--port", "http"], "--port needs a number"),
        (&["serve", "--grpc-port", "70000"], "--grpc-port needs a number"),
        (&["serve", "--grpc-port", "5317", "--no-grpc"], "--grpc-port and --no-grpc contradict"),
        (&["serve", "--key", ""], "--key was given an empty value"),
        (&["serve", "--max-traces", "0"], "--max-traces must be at least 1"),
        (&["serve", "--max-disk-mb", "0"], "--max-disk-mb must be at least 1"),
        (&["serve", "--memory-mb", "0"], "--memory-mb must be at least 1"),
        (&["serve", "--max-traces", "50000001"], "--max-traces must be between 1 and 50000000 runs"),
        (&["serve", "--max-disk-mb", "4000001"], "--max-disk-mb must be between 1 and 4000000 MB"),
        (&["serve", "--host", "0.0.0.0"], "VIGIL_ADMIN_KEY"),
        (&["launch"], "unknown command \"launch\""),
    ] {
        let (code, error) = run(args);
        assert_eq!(code, Some(1), "{args:?}");
        assert!(error.starts_with("vigil: ") && error.contains(said), "{args:?} said {error:?}");
    }
}

#[test]
fn help_and_the_version_are_given_however_they_are_asked_for() {
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_vigil")).args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    for args in [&[][..], &["help"], &["--help"], &["-h"], &["help", "serve"], &["serve", "--help"]] {
        assert!(run(args).contains("SERVE OPTIONS"), "{args:?}");
    }
    for args in [&["version"][..], &["--version"], &["-V"]] {
        assert_eq!(run(args), format!("vigil {}\n", env!("CARGO_PKG_VERSION")));
    }
}

#[test]
fn send_delivers_runs_and_says_what_to_do_when_it_cannot() {
    let dir = scratch("send");
    let (server, _out, base) = serve(&dir, &["--key", "s3cret-for-ingest"]);
    let send = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_vigil")).args(["send", "--count", "3"]).args(args).env_remove("VIGIL_INGEST_KEY").env_remove("VIGIL_READ_KEY").output().unwrap();
        (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr))
    };
    let (ok, said) = send(&["--url", &base]);
    assert!(!ok && said.contains("wants an ingest key") && said.contains("--key <secret>"), "{said}");
    let (ok, said) = send(&["--url", &base, "--key", "a-guess"]);
    assert!(!ok && said.contains("refused the key"), "{said}");
    let (ok, said) = send(&["--url", &base, "--key", "s3cret-for-ingest"]);
    assert!(ok && said.contains("sent 3 simulated trace(s)"), "{said}");
    let (_, meta) = ask("GET", &format!("{base}/api/meta"), &[], "");
    assert_eq!(meta["traces"], 3);
    // The key can come from the environment instead, where it does not show in the process list.
    let from_env = Command::new(env!("CARGO_BIN_EXE_vigil")).args(["send", "--count", "2", "--url", &base]).env("VIGIL_INGEST_KEY", "s3cret-for-ingest").output().unwrap();
    assert!(from_env.status.success(), "{from_env:?}");
    // Something that is not Vigil at that address, and nothing at all.
    let (ok, said) = send(&["--url", &format!("{base}/api/meta")]);
    assert!(!ok && said.contains("answered 404") && said.contains("--url"), "{said}");
    stop(server);
    let (ok, said) = send(&["--url", &base]);
    assert!(!ok && said.contains("could not reach") && said.contains("vigil serve"), "{said}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_ingest_key_in_the_environment_is_required_like_one_given_with_the_option() {
    let dir = scratch("envkey");
    let mut server = Command::new(env!("CARGO_BIN_EXE_vigil")).args(["serve", "--port", "0", "--grpc-port", "0", "--data"]).arg(&dir)
        .env_remove("VIGIL_ADMIN_KEY").env("VIGIL_INGEST_KEY", "kept-out-of-ps").stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    // Kept open to the end: the server still has its parting line to write.
    let mut out = BufReader::new(server.stdout.take().unwrap());
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    let base = line.split_whitespace().find(|word| word.starts_with("http://")).unwrap().to_string();
    let post = |key: Option<&str>| {
        let header = key.map(|key| ("x-vigil-key", key));
        ask("POST", &format!("{base}/v1/traces"), header.as_slice(), r#"{"resourceSpans":[]}"#).0
    };
    assert_eq!((post(None), post(Some("a-guess")), post(Some("kept-out-of-ps"))), (401, 401, 200));
    stop(server);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_client_stalled_halfway_through_a_request_does_not_keep_the_server_from_stopping() {
    use std::io::Write;
    let dir = scratch("stalled");
    let (server, mut out, base) = serve(&dir, &[]);
    let mut stalled = std::net::TcpStream::connect(base.trim_start_matches("http://")).unwrap();
    stalled.write_all(b"POST /v1/traces HTTP/1.1\r\nhost: vigil\r\ncontent-type: application/json\r\ncontent-length: 500\r\n\r\n{\"res").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(200));
    let asked = std::time::Instant::now();
    let pid = server.id().to_string();
    // Should it hang after all, end it, so that the test fails and does not hang too.
    let (done, waiting) = std::sync::mpsc::channel::<()>();
    let watchdog = std::thread::spawn(move || if waiting.recv_timeout(std::time::Duration::from_secs(20)).is_err() { let _ = Command::new("kill").args(["-9", &pid]).status(); });
    stop(server);
    let _ = done.send(());
    watchdog.join().unwrap();
    assert!(asked.elapsed().as_secs() < 10, "{:?}", asked.elapsed());
    let mut rest = String::new();
    out.read_to_string(&mut rest).unwrap();
    assert!(rest.contains("closed connections") && rest.contains("stopped cleanly"), "{rest}");
    drop(stalled);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_server_whose_output_nobody_reads_any_more_still_stops_cleanly() {
    let dir = scratch("unread");
    let (server, out, _base) = serve(&dir, &[]);
    // As with `vigil serve | head -1`, or a supervisor that closed the pipe: the parting line has nowhere to go.
    drop(out);
    stop(server);
    std::fs::remove_dir_all(dir).unwrap();
}

/// The address in the part of the first line that speaks of gRPC.
fn grpc_address(line: &str) -> Option<&str> {
    line.split_once("gRPC ingest at http://").map(|(_, rest)| rest.split_whitespace().next().unwrap())
}

#[test]
fn runs_are_taken_over_grpc_on_a_port_of_its_own() {
    use http_body_util::{BodyExt, Full};
    use hyper::body::Bytes;
    use hyper_util::rt::{TokioExecutor, TokioIo};
    let dir = scratch("grpc");
    let mut server = Command::new(env!("CARGO_BIN_EXE_vigil")).args(["serve", "--port", "0", "--grpc-port", "0", "--data"]).arg(&dir)
        .env_remove("VIGIL_ADMIN_KEY").env_remove("VIGIL_READ_KEY").env("VIGIL_INGEST_KEY", "kept-out-of-ps").stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let mut out = BufReader::new(server.stdout.take().unwrap());
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    let base = line.split_whitespace().find(|word| word.starts_with("http://")).unwrap();
    let address = grpc_address(&line).unwrap_or_else(|| panic!("no gRPC address in {line:?}"));

    // ExportTraceServiceRequest > ResourceSpans > ScopeSpans > Span, with a trace id, a span id, a name and a start.
    let inside = |field: u8, bytes: &[u8]| [&[field << 3 | 2, bytes.len() as u8][..], bytes].concat();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64;
    let span = [inside(1, &[0xAB; 16]), inside(2, &[0xCD; 8]), inside(5, b"sent over gRPC"), vec![7 << 3 | 1], now.to_le_bytes().to_vec()].concat();
    let message = inside(1, &inside(2, &inside(2, &span)));
    let body = [&[0][..], &(message.len() as u32).to_be_bytes(), &message].concat();

    let send = |key: &'static str| {
        let body = Full::new(Bytes::from(body.clone()));
        // Ends with the call, and the connection with it.
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async move {
            let socket = tokio::net::TcpStream::connect(address).await.unwrap();
            let (mut client, connection) = hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(socket)).await.unwrap();
            tokio::spawn(connection);
            let request = hyper::Request::post("http://vigil/opentelemetry.proto.collector.trace.v1.TraceService/Export").header("te", "trailers").header("content-type", "application/grpc").header("authorization", format!("Bearer {key}"));
            let (head, body) = client.send_request(request.body(body).unwrap()).await.unwrap().into_parts();
            let trailers = body.collect().await.unwrap().trailers().cloned();
            trailers.unwrap_or(head.headers)["grpc-status"].to_str().unwrap().to_string()
        })
    };
    assert_eq!((send("a-guess").as_str(), send("kept-out-of-ps").as_str()), ("16", "0"));
    assert_eq!(ask("GET", &format!("{base}/api/traces/{}", "ab".repeat(16)), &[], "").1["summary"]["name"], "sent over gRPC");
    stop(server);
    let mut rest = String::new();
    out.read_to_string(&mut rest).unwrap();
    assert!(rest.contains("stopped cleanly") && !rest.contains("closed connections"), "{rest}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_grpc_port_that_is_taken_stops_the_start_only_when_it_was_asked_for() {
    // Held here, unless a collector on this machine holds it already. Either way it is taken.
    let _held = std::net::TcpListener::bind("127.0.0.1:4317");
    let dir = scratch("grpc-taken");
    let start = |more: &[&str]| Command::new(env!("CARGO_BIN_EXE_vigil")).args(["serve", "--port", "0", "--data"]).arg(&dir).args(more)
        .env_remove("VIGIL_ADMIN_KEY").env_remove("VIGIL_INGEST_KEY").env_remove("VIGIL_READ_KEY").stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let refused = start(&["--grpc-port", "4317"]).wait_with_output().unwrap();
    assert!(!refused.status.success() && String::from_utf8_lossy(&refused.stderr).contains("could not listen for gRPC on 127.0.0.1:4317"), "{refused:?}");

    for (more, warned) in [(&[][..], true), (&["--no-grpc"], false)] {
        let mut server = start(more);
        let mut out = BufReader::new(server.stdout.take().unwrap());
        let mut told = String::new();
        while !told.contains("dashboard at") {
            assert!(out.read_line(&mut told).unwrap() > 0, "the server ended: {told}");
        }
        assert_eq!((told.contains("OTLP over gRPC is off"), grpc_address(&told)), (warned, None), "{told}");
        let base = told.split_whitespace().find(|word| word.starts_with("http://")).unwrap();
        assert_eq!(ask("GET", &format!("{base}/api/meta"), &[], "").0, 200);
        stop(server);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_ipv6_address_may_be_given_with_or_without_its_brackets() {
    if std::net::TcpListener::bind("[::1]:0").is_err() {
        return; // no IPv6 on this machine
    }
    for (label, host) in [("v6", "::1"), ("v6-brackets", "[::1]")] {
        let dir = scratch(label);
        let (server, _out, base) = serve(&dir, &["--host", host]);
        assert!(base.starts_with("http://[::1]:"), "{base}");
        stop(server);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn a_read_key_in_the_environment_is_required_to_look_and_a_short_one_stops_the_start() {
    let dir = scratch("read-key");
    let start = |key: &str| Command::new(env!("CARGO_BIN_EXE_vigil"))
        .args(["serve", "--port", "0", "--grpc-port", "0", "--data"]).arg(&dir)
        .env_remove("VIGIL_ADMIN_KEY").env_remove("VIGIL_INGEST_KEY").env("VIGIL_READ_KEY", key).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let refused = start("short").wait_with_output().unwrap();
    assert!(!refused.status.success() && String::from_utf8_lossy(&refused.stderr).contains("VIGIL_READ_KEY must be at least 16 characters"), "{refused:?}");

    let mut server = start("a-long-enough-read-key");
    let mut out = BufReader::new(server.stdout.take().unwrap());
    let (mut line, mut told) = (String::new(), String::new());
    out.read_line(&mut line).unwrap();
    out.read_line(&mut told).unwrap();
    assert!(told.contains("require a key from VIGIL_READ_KEY") && !told.contains("a-long-enough"), "{told}");
    let meta = format!("{}/api/meta", line.split_whitespace().find(|word| word.starts_with("http://")).unwrap());
    assert_eq!(ask("GET", &meta, &[], "").0, 401);
    assert_eq!(ask("GET", &meta, &[("authorization", "Bearer a-long-enough-read-key")], "").0, 200);
    stop(server);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_server_whose_admins_have_keys_of_their_own_may_listen_on_the_network_without_the_shared_one() {
    let dir = scratch("people");
    let (server, _out, base) = serve(&dir, &[]);
    let (_, made) = ask("POST", &format!("{base}/api/admin/people"), &[], r#"{"name":"Ada"}"#);
    let key = made["key"].as_str().unwrap().to_string();
    stop(server);
    let (server, mut out, base) = serve(&dir, &["--host", "0.0.0.0"]);
    let base = base.replace("0.0.0.0", "127.0.0.1");
    let mut told = String::new();
    out.read_line(&mut told).unwrap();
    assert!(told.contains("require an admin key made on that page"), "{told}");
    let state = format!("{base}/api/admin/state");
    assert_eq!(ask("GET", &state, &[], "").0, 401);
    let (_, now) = ask("GET", &state, &[("x-vigil-admin-key", &key)], "");
    // The last key stays, or anyone on the network could change the settings.
    let id = now["access"]["people"][0]["id"].as_str().unwrap();
    assert_eq!(ask("DELETE", &format!("{base}/api/admin/people/{id}"), &[("x-vigil-admin-key", &key)], "").0, 409);
    stop(server);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_alert_queued_when_the_server_was_killed_reaches_its_https_address_after_the_next_start() {
    use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
    let dir = scratch("alert-https");
    // The webhook: one request over TLS, with a certificate only an authority named in SSL_CERT_FILE vouches for.
    let config = rustls::ServerConfig::builder_with_provider(rustls::crypto::aws_lc_rs::default_provider().into()).with_safe_default_protocol_versions().unwrap().with_no_client_auth()
        .with_single_cert(vec![CertificateDer::from_pem_file("tests/tls/webhook.pem").unwrap()], PrivateKeyDer::from_pem_file("tests/tls/webhook.key").unwrap()).unwrap();
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let webhook = format!("https://{}/hook", socket.local_addr().unwrap());
    let (sender, heard) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut stream = rustls::StreamOwned::new(rustls::ServerConnection::new(config.into()).unwrap(), socket.accept().unwrap().0);
        let (mut told, mut piece) = (Vec::new(), [0; 4096]);
        let body = loop {
            let read = stream.read(&mut piece).unwrap();
            assert!(read > 0, "the request ended early");
            told.extend_from_slice(&piece[..read]);
            let text = String::from_utf8_lossy(&told);
            if let Some(body) = text.split_once("\r\n\r\n").and_then(|(_, body)| serde_json::from_str::<serde_json::Value>(body).ok()) { break body; }
        };
        stream.write_all(b"HTTP/1.1 204 No Content\r\n\r\n").unwrap();
        sender.send(body).unwrap();
    });

    let trust = [("SSL_CERT_FILE", "tests/tls/authority.pem")];
    let (mut server, _out, base) = serve_with(&dir, &[], &trust);
    assert_eq!(ask("PUT", &format!("{base}/api/admin/alerts"), &[], &serde_json::json!({ "url": webhook }).to_string()).0, 200);
    // A run that says it went well although its tool failed.
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let span = |id: &str, parent: &str, operation: &str, status: u8| serde_json::json!({
        "traceId": "0af7651916cd43dd8448eb211c80319c", "spanId": id, "parentSpanId": parent, "name": operation, "startTimeUnixNano": now.to_string(), "endTimeUnixNano": now.to_string(),
        "status": { "code": status }, "attributes": [{ "key": "gen_ai.operation.name", "value": { "stringValue": operation } }, { "key": "gen_ai.tool.name", "value": { "stringValue": "lookup" } }],
    });
    let run = serde_json::json!({ "resourceSpans": [{ "scopeSpans": [{ "spans": [span("b7ad6b7169203331", "", "invoke_agent", 1), span("b7ad6b7169203332", "b7ad6b7169203331", "execute_tool", 2)] }] }] });
    assert_eq!(ask("POST", &format!("{base}/v1/traces"), &[], &run.to_string()).0, 200);
    // Killed outright, before the alert had stood long enough to be sent.
    server.kill().unwrap();
    server.wait().unwrap();
    assert!(heard.try_recv().is_err());
    let (server, _out, base) = serve_with(&dir, &[], &trust);
    let told = heard.recv_timeout(std::time::Duration::from_secs(40)).expect("the alert arrives after the restart");
    assert_eq!((told["total"].as_u64(), told["issues"][0]["latest_run"].as_str()), (Some(1), Some("0af7651916cd43dd8448eb211c80319c")), "{told}");
    let alerts = || ask("GET", &format!("{base}/api/admin/state"), &[], "").1["alerts"].clone();
    for _ in 0..50 {
        if alerts()["waiting"] == 0 { break; }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(alerts()["waiting"] == 0 && alerts()["last"]["error"].is_null(), "{}", alerts());
    stop(server);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_store_several_times_larger_than_the_memory_it_runs_in_opens_and_its_oldest_runs_are_found() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    const RUNS: u64 = 1_000;
    let dir = scratch("larger-than-memory");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64;
    let text = "what the tool gave back, ".repeat(1_250);
    let run = |n: u64| {
        let (trace, start) = (format!("{:032x}", n + 1), (now - (RUNS - n) * 1_000_000_000).to_string());
        let spans: Vec<serde_json::Value> = (1..=6u64).map(|i| serde_json::json!({
            "traceId": trace, "spanId": format!("{i:016x}"), "parentSpanId": if i == 1 { "" } else { "0000000000000001" }, "name": if n == 0 { "the very first run" } else { "a run" },
            "startTimeUnixNano": start, "endTimeUnixNano": start, "attributes": [{ "key": "result", "value": { "stringValue": text } }, { "key": "run", "value": { "stringValue": n.to_string() } }],
        })).collect();
        serde_json::json!({ "resourceSpans": [{ "scopeSpans": [{ "spans": spans }] }] }).to_string()
    };
    // The most memory the server has had, as the system counts it.
    let watched = |server: &std::process::Child, work: &mut dyn FnMut()| -> u64 {
        let (done, most, id) = (AtomicBool::new(false), AtomicU64::new(0), server.id().to_string());
        std::thread::scope(|scope| {
            scope.spawn(|| loop {
                let last = done.load(Ordering::Relaxed);
                let told = Command::new("ps").args(["-o", "rss=", "-p", &id]).output().unwrap();
                most.fetch_max(String::from_utf8_lossy(&told.stdout).trim().parse::<u64>().unwrap_or(0) * 1024, Ordering::Relaxed);
                if last { break; }
                std::thread::sleep(std::time::Duration::from_millis(20));
            });
            // A check that fails must end the watching too, or the test would never end.
            let worked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
            done.store(true, Ordering::Relaxed);
            worked.unwrap_or_else(|failure| std::panic::resume_unwind(failure));
        });
        most.into_inner()
    };
    let asks = |base: &str| {
        let (_, meta) = ask("GET", &format!("{base}/api/meta"), &[], "");
        assert!(meta["traces"] == RUNS && meta["spans"] == RUNS * 6 && meta["in_memory"].as_u64().unwrap() < RUNS / 10, "{meta}");
        let (_, found) = ask("GET", &format!("{base}/api/traces?range=7d&q=very+first"), &[], "");
        assert_eq!((found["matched"].as_u64(), found["traces"][0]["trace_id"].as_str()), (Some(1), Some(format!("{:032x}", 1).as_str())), "{found}");
        for n in [0, 1, RUNS / 2, RUNS - 1] {
            let (status, run) = ask("GET", &format!("{base}/api/traces/{:032x}", n + 1), &[], "");
            let spans = run["spans"].as_array().unwrap();
            assert!(status == 200 && spans.len() == 6 && spans.iter().all(|span| span["attrs"]["run"] == n.to_string() && span["attrs"]["result"] == *text), "run {n}");
        }
        meta["disk_bytes"].as_u64().unwrap()
    };

    let options = ["--memory-mb", "8", "--max-disk-mb", "2000"];
    let (server, _out, base) = serve(&dir, &options);
    let most = watched(&server, &mut || {
        let next = AtomicU64::new(0);
        std::thread::scope(|scope| for _ in 0..3 {
            scope.spawn(|| loop {
                let n = next.fetch_add(1, Ordering::Relaxed);
                if n >= RUNS { break; }
                assert_eq!(ask("POST", &format!("{base}/v1/traces"), &[], &run(n)).0, 200);
            });
        });
        asks(&base);
    });
    let log = asks(&base);
    assert!(log > 3 * most, "a log of {log} bytes was taken in with {most} bytes of memory");
    stop(server);

    let (server, _out, base) = serve(&dir, &options);
    let most = watched(&server, &mut || { asks(&base); });
    assert!(log > 3 * most, "a log of {log} bytes was opened with {most} bytes of memory");
    stop(server);
    std::fs::remove_dir_all(dir).unwrap();
}
