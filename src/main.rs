//! Vigil: observability for AI agents, in one binary.

mod admin;
mod alerts;
mod api;
mod compare;
mod demo;
mod detect;
mod engine;
mod grpc;
mod hist;
mod inflate;
mod keys;
mod model;
mod otlp;
mod pricing;
mod protobuf;
mod settings;
mod shelf;
mod signin;
mod wal;
mod web;

use engine::{now_ns, Config, Engine};
use std::future::IntoFuture;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const HELP: &str = "\
Vigil: observability for AI agents

USAGE
  vigil serve [options]      Run the collector and dashboard
  vigil send  [options]      Send simulated agent traces to a running Vigil over HTTP
  vigil help                 Show this (also --help, -h)
  vigil version              Show the version (also --version, -V)

SERVE OPTIONS
  --port <n>           Port to listen on (default 4319)
  --grpc-port <n>      Port that takes OTLP over gRPC (default 4317). When it is not given and 4317 is
                       taken, Vigil starts without gRPC and says so
  --no-grpc            Do not listen for gRPC
  --host <addr>        Address to bind (default 127.0.0.1)
  --data <dir>         Where the log is kept (default ./vigil-data)
  --demo               Fill with a day of simulated traffic and keep it flowing
  --key <secret>       Require this key on ingest (Authorization: Bearer <secret>).
                       VIGIL_INGEST_KEY does the same and keeps it out of the process list
  --max-traces <n>     Runs to hold (default 200000). The oldest go first
  --memory-mb <n>      Memory for the steps of the latest runs (default 1024). Those of older runs
                       are read from the log when asked for
  --max-disk-mb <n>    Size the log is pruned to (default 2048)

SEND OPTIONS
  --url <url>          Where Vigil is (default http://127.0.0.1:4319)
  --count <n>          How many traces to send (default 50)
  --key <secret>       Ingest key, if the server wants one (or VIGIL_INGEST_KEY)

ENVIRONMENT
  VIGIL_INGEST_KEY     The ingest key, for serve and send, when --key is not given.
  VIGIL_ADMIN_KEY      Key the Admin page and /api/admin must present (at least 16 characters).
                       Needed to listen on anything but a loopback address, unless people have been
                       given admin keys of their own on the Admin page.
  VIGIL_READ_KEY       Key every page and the read API require (at least 16 characters; several
                       are separated by commas). Without it anyone who can reach Vigil can read the runs.

Point any OpenTelemetry exporter at it:
  OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf      (or http/json)
  OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=http://127.0.0.1:4319/v1/traces
or, over gRPC:
  OTEL_EXPORTER_OTLP_PROTOCOL=grpc
  OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=http://127.0.0.1:4317
";

/// A line for whoever is watching. Unlike `println!` it does not panic when nobody is: output piped to a reader that
/// has gone away must not turn a clean shutdown into a crash.
macro_rules! say {
    ($($arg:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}

/// The environment variable that holds the ingest key when `--key` is not given.
const KEY_VARIABLE: &str = "VIGIL_INGEST_KEY";

/// How long requests under way get to finish once the server has been asked to stop. Shorter than the ten seconds
/// container runtimes give before they kill.
const GRACE: Duration = Duration::from_secs(5);

struct Args(Vec<String>);

impl Args {
    /// The words as typed, with `--port=5000` taken apart into `--port 5000`. Only what stands before the first `=` is
    /// the name, so a value may hold one itself.
    fn read(words: impl Iterator<Item = String>) -> Self {
        Self(words.flat_map(|word| match word.split_once('=') {
            Some((name, value)) if name.starts_with("--") && name.len() > 2 => vec![name.to_string(), value.to_string()],
            _ => vec![word],
        }).collect())
    }
    fn flag(&mut self, name: &str) -> bool {
        match self.0.iter().position(|a| a == name) {
            Some(index) => {
                self.0.remove(index);
                true
            }
            None => false,
        }
    }
    fn value(&mut self, name: &str) -> Result<Option<String>, String> {
        let Some(index) = self.0.iter().position(|a| a == name) else { return Ok(None) };
        // The next word is the value, unless it is another option: `--key --demo` is a forgotten key, not a key of "--demo".
        // An empty one is passed on for a key, where `secret` has more to say about it.
        if !self.0.get(index + 1).is_some_and(|next| !next.starts_with("--") && (!next.is_empty() || name == "--key")) {
            return Err(format!("{name} needs a value"));
        }
        self.0.remove(index);
        let value = self.0.remove(index);
        if self.0.iter().any(|a| a == name) {
            return Err(format!("{name} was given more than once"));
        }
        Ok(Some(value))
    }
    /// A key. An empty one is refused: `--key "$UNSET"` would otherwise let in any request with an empty bearer token.
    fn secret(&mut self, name: &str) -> Result<Option<String>, String> {
        match self.value(name)? {
            Some(key) if key.trim().is_empty() => Err(format!("{name} was given an empty value; give the key, or leave {name} out")),
            other => Ok(other),
        }
    }
    /// The ingest key: `--key`, or else the environment, where a secret does not show in the process list. A variable
    /// set to nothing is the same as one not set.
    fn ingest_key(&mut self, environment: Option<String>) -> Result<Option<String>, String> {
        Ok(self.secret("--key")?.or(environment.filter(|key| !key.trim().is_empty())))
    }
    fn number<T: std::str::FromStr>(&mut self, name: &str, default: T) -> Result<T, String> {
        match self.value(name)? {
            Some(text) => text.parse().map_err(|_| format!("{name} needs a number, got \"{text}\"")),
            None => Ok(default),
        }
    }
    fn done(self) -> Result<(), String> {
        match self.0.first() {
            Some(extra) => Err(format!("unknown option \"{extra}\". Run vigil --help.")),
            None => Ok(()),
        }
    }
}

fn main() {
    let mut args = Args::read(std::env::args().skip(1));
    if args.0.is_empty() || args.0[0] == "help" || args.flag("--help") || args.flag("-h") {
        say!("{}", HELP.trim_end());
        return;
    }
    if args.0[0] == "version" || args.flag("--version") || args.flag("-V") {
        say!("vigil {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    let command = args.0.remove(0);
    let result = match command.as_str() {
        "serve" => serve(args),
        "send" => send(args),
        other => Err(format!("unknown command \"{other}\". The commands are serve and send; run vigil help for their options.")),
    };
    if let Err(message) = result {
        eprintln!("vigil: {message}");
        std::process::exit(1);
    }
}

fn serve(mut args: Args) -> Result<(), String> {
    let port: u16 = args.number("--port", 4319)?;
    let no_grpc = args.flag("--no-grpc");
    let grpc_given: Option<u16> = match args.value("--grpc-port")? {
        Some(_) if no_grpc => return Err("--grpc-port and --no-grpc contradict each other; give one of them".into()),
        Some(text) => Some(text.parse().map_err(|_| format!("--grpc-port needs a number, got \"{text}\""))?),
        None => None,
    };
    let host = args.value("--host")?.unwrap_or_else(|| "127.0.0.1".into());
    // An IPv6 address may be given in the brackets it wears in a URL; to bind it they must come off.
    let host = host.strip_prefix('[').and_then(|host| host.strip_suffix(']')).map(str::to_string).unwrap_or(host);
    let dir = PathBuf::from(args.value("--data")?.unwrap_or_else(|| "vigil-data".into()));
    let demo = args.flag("--demo");
    let flagged = |name: &str| args.0.iter().any(|a| a == name);
    let (runs_given, disk_given) = (flagged("--max-traces"), flagged("--max-disk-mb"));
    let key = args.ingest_key(std::env::var(KEY_VARIABLE).ok())?;
    let max_traces: usize = args.number("--max-traces", 200_000)?;
    let max_disk_mb: u64 = args.number("--max-disk-mb", 2_048)?;
    let memory_mb: usize = args.number("--memory-mb", 1_024)?;
    args.done()?;
    if max_traces == 0 {
        return Err("--max-traces must be at least 1, or every run would be dropped as soon as it arrived".into());
    }
    if max_disk_mb == 0 {
        return Err("--max-disk-mb must be at least 1, or every log segment would be deleted as soon as it was full".into());
    }
    if memory_mb == 0 {
        return Err("--memory-mb must be at least 1".into());
    }
    // The same ceilings the Admin page keeps to, so that what starts the server can also be saved from the page.
    settings::Retention { max_age_hours: None, max_runs: Some(max_traces), max_disk_mb: Some(max_disk_mb) }.validate()
        .map_err(|error| error.replace("max_runs", "--max-traces").replace("max_disk_mb", "--max-disk-mb"))?;

    let people = !settings::Settings::load(&dir)?.admin_keys.is_empty();
    let admin = admin::access(&host, std::env::var(admin::KEY_VARIABLE).ok().as_deref(), people)?;
    let read = signin::Readers::from(std::env::var(signin::KEY_VARIABLE).ok().as_deref())?;

    let engine = Arc::new(Engine::open(Config { dir: dir.clone(), max_traces, max_memory_bytes: memory_mb.saturating_mul(1024 * 1024), segment_bytes: wal::SEGMENT_BYTES, max_disk_bytes: max_disk_mb.saturating_mul(1024 * 1024), limits: Default::default() })?);
    let replay = engine.replay;
    if replay.spans > 0 {
        say!("vigil: loaded {} spans from {} segment(s) in {}", replay.spans, replay.segments, dir.display());
    }
    if replay.torn_bytes > 0 {
        say!("vigil: the last write before shutdown was incomplete; dropped {} bytes", replay.torn_bytes);
    }
    if replay.damaged_segments > 0 {
        say!("vigil: {} segment(s) had damaged records, which were left out", replay.damaged_segments);
    }

    // Limits saved from the Admin page outlive the command line that started the server; say so when the two disagree.
    let kept = engine.retention();
    if runs_given && kept.max_runs != Some(max_traces) {
        say!("vigil: --max-traces {max_traces} is overridden by the retention saved on the Admin page ({} runs)", kept.max_runs.unwrap_or(max_traces));
    }
    if disk_given && kept.max_disk_mb != Some(max_disk_mb) {
        say!("vigil: --max-disk-mb {max_disk_mb} is overridden by the retention saved on the Admin page ({} MB)", kept.max_disk_mb.unwrap_or(max_disk_mb));
    }

    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().map_err(|e| e.to_string())?;
    runtime.block_on(async move {
        let at = |port: u16| if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
        let listener = tokio::net::TcpListener::bind((host.as_str(), port)).await.map_err(|e| format!("could not listen on {}: {e}", at(port)))?;
        let grpc_port = grpc_given.unwrap_or(grpc::PORT);
        let grpc_listener = if no_grpc { None } else {
            match tokio::net::TcpListener::bind((host.as_str(), grpc_port)).await {
                Ok(listener) => Some(listener),
                // 4317 is where every OpenTelemetry Collector listens, so one may well be running here. Nobody asked for
                // this port by name, and the rest of Vigil works without it.
                Err(error) if grpc_given.is_none() && error.kind() == std::io::ErrorKind::AddrInUse => {
                    say!("vigil: {} is taken by another program, so OTLP over gRPC is off. Choose another port with --grpc-port, or silence this with --no-grpc", at(grpc_port));
                    None
                }
                Err(error) => return Err(format!("could not listen for gRPC on {}: {error}. Choose another port with --grpc-port, or leave gRPC out with --no-grpc", at(grpc_port))),
            }
        };
        // Durability and pruning, off the request path.
        let keeper = engine.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(200));
            loop {
                tick.tick().await;
                let engine = keeper.clone();
                let _ = tokio::task::spawn_blocking(move || engine.maintain()).await;
            }
        });
        // Alerts go out on a thread of their own: an address that is slow to answer holds up nothing else, and one that
        // never answers does not hold up a shutdown.
        let messenger = engine.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(1));
            messenger.deliver_alerts(now_ns());
        });
        if demo {
            let simulated = engine.clone();
            tokio::spawn(async move { simulate(simulated).await });
        }
        // Before the address is announced: whoever reads it may stop the server at once, and is owed a clean stop then too.
        let asked_to_stop = stop_signal();
        // The address as bound, not as asked for: with --port 0 the system picks the port, and this line is how anyone learns it.
        let bound = listener.local_addr().map_err(|e| e.to_string())?;
        let over_grpc = match &grpc_listener {
            Some(listener) => format!("   gRPC ingest at http://{}", listener.local_addr().map_err(|e| e.to_string())?),
            None => String::new(),
        };
        say!("vigil: dashboard at http://{bound}   ingest at http://{bound}/v1/traces{over_grpc}{}", if demo { "   (simulated traffic on)" } else { "" });
        let (stopping, stop) = tokio::sync::watch::channel(false);
        if admin.is_some() {
            say!("vigil: the Admin page and /api/admin require the key in {}{}", admin::KEY_VARIABLE, if people { ", or an admin key made on that page" } else { "" });
        } else if people {
            say!("vigil: the Admin page and /api/admin require an admin key made on that page");
        }
        if !read.open() {
            say!("vigil: every page and the API require a key from {}", signin::KEY_VARIABLE);
        } else if !admin::is_loopback(&host) {
            say!("vigil: anyone who can reach {host} can read the runs. Set {} to require a key", signin::KEY_VARIABLE);
        }
        let mut asked = stop.clone();
        let app = Arc::new(api::App { engine: engine.clone(), key, demo, admin, exposed: !admin::is_loopback(&host), read, stop });
        let stop = async move {
            asked_to_stop.await;
            let _ = stopping.send(true);
        };
        // Requests under way are let finish, but not waited for without end: a client that stalled halfway through sending
        // one would otherwise keep the server from ever stopping.
        let overdue = async move {
            let _ = asked.wait_for(|stopping| *stopping).await;
            tokio::time::sleep(GRACE).await;
        };
        let over_grpc = {
            let app = app.clone();
            async move { if let Some(listener) = grpc_listener { grpc::serve(listener, app).await } }
        };
        let over_http = axum::serve(listener, api::router(app)).with_graceful_shutdown(stop).into_future();
        tokio::select! {
            (served, ()) = async { tokio::join!(over_http, over_grpc) } => served.map_err(|e| e.to_string())?,
            _ = overdue => say!("vigil: closed connections that had not finished after {} s", GRACE.as_secs()),
        }
        engine.maintain();
        say!("vigil: stopped cleanly");
        Ok(())
    })
}

/// Resolves on Ctrl-C, and on Unix also on SIGTERM, which is what `kill`, systemd and container runtimes send. They are
/// listened for from the moment this is called, not from when the answer is first awaited.
fn stop_signal() -> impl std::future::Future<Output = ()> {
    #[cfg(unix)]
    let signals = {
        use tokio::signal::unix::{signal, SignalKind};
        (signal(SignalKind::interrupt()), signal(SignalKind::terminate()))
    };
    async move {
        #[cfg(unix)]
        if let (Ok(mut interrupt), Ok(mut terminate)) = signals {
            tokio::select! {
                _ = interrupt.recv() => {}
                _ = terminate.recv() => {}
            }
            return;
        }
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Fills an empty store with a day of simulated history, then keeps a trickle of new traces arriving.
async fn simulate(engine: Arc<Engine>) {
    let mut rng = demo::Rng::new(now_ns() | 1);
    if engine.inner.read().unwrap().traces.is_empty() {
        let filler = engine.clone();
        let mut seeded = demo::Rng::new(rng.next());
        let _ = tokio::task::spawn_blocking(move || {
            let mut batch = Vec::new();
            demo::history(&mut seeded, now_ns(), 24, 3.2, |request| {
                if let Ok((spans, _)) = otlp::parse(&request) {
                    batch.extend(spans);
                }
                if batch.len() >= 2_000 {
                    let _ = filler.ingest(std::mem::take(&mut batch));
                }
            });
            let _ = filler.ingest(batch);
        })
        .await;
    }
    loop {
        let wait = (60_000.0 / (3.2 * demo::load(now_ns())) * (0.3 + rng.unit() * 1.4)) as u64;
        tokio::time::sleep(Duration::from_millis(wait.clamp(200, 60_000))).await;
        if let Ok((spans, _)) = otlp::parse(&demo::trace(&mut rng, now_ns(), false)) {
            let engine = engine.clone();
            let _ = tokio::task::spawn_blocking(move || engine.ingest(spans)).await;
        }
    }
}

fn send(mut args: Args) -> Result<(), String> {
    let url = args.value("--url")?.unwrap_or_else(|| "http://127.0.0.1:4319".into());
    let count: u64 = args.number("--count", 50)?;
    let key = args.ingest_key(std::env::var(KEY_VARIABLE).ok())?;
    args.done()?;
    let endpoint = format!("{}/v1/traces", url.trim_end_matches('/'));
    let mut rng = demo::Rng::new(now_ns() | 1);
    let agent = web::agent_for(&endpoint, None)?;
    for sent in 0..count {
        let body = demo::trace(&mut rng, now_ns(), false).to_string();
        let mut request = agent.post(&endpoint).header("content-type", "application/json");
        if let Some(key) = &key {
            request = request.header("authorization", format!("Bearer {key}"));
        }
        let so_far = if sent > 0 { format!("after {sent} trace(s), ") } else { String::new() };
        let mut answer = request.send(body).map_err(|error| format!("{so_far}could not reach {endpoint}: {error}. Start Vigil with `vigil serve`, or give its address with --url"))?;
        // Read to the end whatever it says, so that the next request can go over the same connection.
        let said = answer.body_mut().read_to_string().unwrap_or_default();
        if !answer.status().is_success() {
            return Err(format!("{so_far}{}", refusal(answer.status().as_u16(), &said, &endpoint, key.is_some())));
        }
    }
    say!("vigil: sent {count} simulated trace(s) to {endpoint}");
    Ok(())
}

/// Why a send stopped, and what to do about it.
fn refusal(code: u16, body: &str, endpoint: &str, with_key: bool) -> String {
    match code {
        401 if with_key => format!("{endpoint} refused the key given with --key. Check it against the keys on the server's Admin page"),
        401 => format!("{endpoint} wants an ingest key. Give it with --key <secret>"),
        _ => {
            // Vigil says what was wrong in the body's "error"; anything else at that address is shown as it came.
            let said = serde_json::from_str::<serde_json::Value>(body).ok().and_then(|v| v["error"].as_str().map(str::to_string)).unwrap_or_else(|| body.chars().take(200).collect());
            format!("{endpoint} answered {code}{}{said}. Is --url the address of a Vigil server?", if said.is_empty() { "" } else { ": " })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Args;

    fn args(words: &[&str]) -> Args {
        Args(words.iter().map(|w| w.to_string()).collect())
    }

    #[test]
    fn options_are_read_in_any_order_and_leftovers_are_refused() {
        let mut given = args(&["--demo", "--port", "5000", "--key", "s3cret"]);
        assert_eq!(given.value("--key"), Ok(Some("s3cret".into())));
        assert_eq!(given.number("--port", 4319u16), Ok(5000));
        assert_eq!(given.number("--max-traces", 7usize), Ok(7), "an option left out takes its default");
        assert!(given.flag("--demo"));
        assert!(given.done().is_ok());
        assert!(args(&["--prot", "5000"]).done().unwrap_err().contains("--prot"));
        assert!(args(&["--port", "http"]).number("--port", 4319u16).unwrap_err().contains("needs a number"));
    }

    #[test]
    fn an_option_may_be_joined_to_its_value_by_an_equals_sign() {
        let mut given = Args::read(["--port=5000", "--key=a=b==", "--data", "x=y", "--host="].iter().map(|w| w.to_string()));
        assert_eq!(given.number("--port", 0u16), Ok(5000));
        assert_eq!(given.value("--key"), Ok(Some("a=b==".into())));
        assert_eq!(given.value("--data"), Ok(Some("x=y".into())), "only an option is taken apart");
        assert!(given.value("--host").unwrap_err().contains("--host needs a value"));
    }

    #[test]
    fn an_option_without_its_value_or_given_twice_is_refused() {
        assert_eq!(args(&["--key"]).value("--key"), Err("--key needs a value".into()));
        assert_eq!(args(&["--key", "--demo"]).value("--key"), Err("--key needs a value".into()));
        assert_eq!(args(&["--port", "1", "--port", "2"]).value("--port"), Err("--port was given more than once".into()));
    }

    #[test]
    fn an_empty_key_is_refused_rather_than_taken_as_a_key_anyone_can_send() {
        assert!(args(&["--key", ""]).secret("--key").unwrap_err().contains("empty"));
        assert!(args(&["--key", "  "]).secret("--key").is_err());
        assert_eq!(args(&["--key", "s3cret"]).secret("--key"), Ok(Some("s3cret".into())));
        assert_eq!(args(&["--demo"]).secret("--key"), Ok(None));
    }

    #[test]
    fn the_ingest_key_comes_from_the_option_first_and_the_environment_otherwise() {
        assert_eq!(args(&["--key", "typed"]).ingest_key(Some("from-env".into())), Ok(Some("typed".into())));
        assert_eq!(args(&[]).ingest_key(Some("from-env".into())), Ok(Some("from-env".into())));
        assert_eq!(args(&[]).ingest_key(Some("".into())), Ok(None), "a variable set to nothing is no key");
        assert_eq!(args(&[]).ingest_key(None), Ok(None));
        assert!(args(&["--key", ""]).ingest_key(Some("from-env".into())).is_err(), "an empty --key is still a mistake");
    }
}
