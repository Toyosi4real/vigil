//! The binary itself, started the way a person or a service manager starts it.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read};
use std::process::{Command, Stdio};

fn scratch(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("vigil-cli-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[test]
fn serve_says_where_it_listens_answers_there_and_stops_cleanly_when_asked() {
    let dir = scratch("serve");
    let mut server = Command::new(env!("CARGO_BIN_EXE_vigil"))
        .args(["serve", "--port", "0", "--data"]).arg(&dir)
        .env_remove("VIGIL_ADMIN_KEY").stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let mut out = BufReader::new(server.stdout.take().unwrap());
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    // With --port 0 the system chooses the port, so the line must name the one it chose.
    let base = line.split_whitespace().find(|word| word.starts_with("http://")).unwrap_or_else(|| panic!("no address in {line:?}")).to_string();
    assert!(!base.ends_with(":0"), "{line}");
    let meta: serde_json::Value = serde_json::from_str(&ureq::get(&format!("{base}/api/meta")).call().unwrap().into_string().unwrap()).unwrap();
    assert_eq!((meta["version"].as_str(), meta["traces"].as_u64()), (Some(env!("CARGO_PKG_VERSION")), Some(0)));

    // A second server on the same folder is turned away, and says which folder.
    let second = Command::new(env!("CARGO_BIN_EXE_vigil")).args(["serve", "--port", "0", "--data"]).arg(&dir).env_remove("VIGIL_ADMIN_KEY").output().unwrap();
    assert!(!second.status.success());
    assert!(String::from_utf8_lossy(&second.stderr).contains("in use by another Vigil"), "{second:?}");

    // SIGTERM, as `kill`, systemd and container runtimes send it.
    assert!(Command::new("kill").arg(server.id().to_string()).status().unwrap().success());
    assert!(server.wait().unwrap().success(), "a server asked to stop exits with success");
    let mut rest = String::new();
    out.read_to_string(&mut rest).unwrap();
    assert!(rest.contains("stopped cleanly"), "{rest}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn mistakes_on_the_command_line_are_named_and_exit_with_an_error() {
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_vigil")).args(args).env_remove("VIGIL_ADMIN_KEY").output().unwrap();
        (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    for (args, said) in [
        (&["serve", "--prot", "1"][..], "unknown option \"--prot\""),
        (&["serve", "--port", "http"], "--port needs a number"),
        (&["serve", "--key", ""], "--key was given an empty value"),
        (&["serve", "--max-traces", "0"], "--max-traces must be at least 1"),
        (&["serve", "--host", "0.0.0.0"], "VIGIL_ADMIN_KEY"),
        (&["launch"], "unknown command \"launch\""),
    ] {
        let (code, error) = run(args);
        assert_eq!(code, Some(1), "{args:?}");
        assert!(error.starts_with("vigil: ") && error.contains(said), "{args:?} said {error:?}");
    }
}
