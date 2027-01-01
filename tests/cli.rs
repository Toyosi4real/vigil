//! The binary itself, started the way a person or a service manager starts it.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read};
use std::process::{Command, Stdio};

fn scratch(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("vigil-cli-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// Starts `vigil serve` on a port the system picks. Returns the process, the rest of its output, and its address.
fn serve(dir: &std::path::Path, more: &[&str]) -> (std::process::Child, BufReader<std::process::ChildStdout>, String) {
    let mut server = Command::new(env!("CARGO_BIN_EXE_vigil"))
        .args(["serve", "--port", "0", "--data"]).arg(dir).args(more)
        .env_remove("VIGIL_ADMIN_KEY").env_remove("VIGIL_INGEST_KEY").env_remove("VIGIL_READ_KEY").stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let mut out = BufReader::new(server.stdout.take().unwrap());
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    // With --port 0 the system chooses the port, so the line must name the one it chose.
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
    let second = Command::new(env!("CARGO_BIN_EXE_vigil")).args(["serve", "--port", "0", "--data"]).arg(&dir).env_remove("VIGIL_ADMIN_KEY").env_remove("VIGIL_INGEST_KEY").env_remove("VIGIL_READ_KEY").output().unwrap();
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
        (&["serve", "--key", ""], "--key was given an empty value"),
        (&["serve", "--max-traces", "0"], "--max-traces must be at least 1"),
        (&["serve", "--max-disk-mb", "0"], "--max-disk-mb must be at least 1"),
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
    let mut server = Command::new(env!("CARGO_BIN_EXE_vigil")).args(["serve", "--port", "0", "--data"]).arg(&dir)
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
        .args(["serve", "--port", "0", "--data"]).arg(&dir)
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
