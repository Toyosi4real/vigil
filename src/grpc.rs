//! OTLP over gRPC, which is what an OpenTelemetry Collector and many SDKs send unless told otherwise. HTTP/2 is
//! hyper's; what gRPC puts on top of it for a call with one message each way is little enough to stand here: five bytes
//! before the message, and the outcome in the trailers.
//!
//! Once a message is out of its wrapping it takes the same steps in `api.rs` as a request over HTTP, so that keys,
//! limits and what ends up stored do not depend on how a batch arrived.

use crate::api::{self, App, Refusal};
use crate::protobuf;
use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use axum::serve::Listener;
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};

/// The port OpenTelemetry sets aside for OTLP over gRPC.
pub const PORT: u16 = 4317;

const EXPORT: &str = "/opentelemetry.proto.collector.trace.v1.TraceService/Export";

/// A flag that says whether the message is compressed, and its length in four bytes.
const PREFIX: usize = 5;

/// The status codes of gRPC used here, by their numbers.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Code {
    InvalidArgument = 3,
    ResourceExhausted = 8,
    Unimplemented = 12,
    Internal = 13,
    Unavailable = 14,
    Unauthenticated = 16,
}

struct Failure(Code, String);

impl From<Refusal> for Failure {
    fn from(refusal: Refusal) -> Self {
        let code = match refusal {
            Refusal::Key => Code::Unauthenticated,
            Refusal::TooLarge(_) => Code::ResourceExhausted,
            Refusal::Encoding(_) => Code::Unimplemented,
            Refusal::Unreadable(_) => Code::InvalidArgument,
            // The code an OTLP exporter tries again after. On the others here it drops the batch.
            Refusal::Later(_) => Code::Unavailable,
        };
        Failure(code, refusal.message())
    }
}

/// Answers on `listener` until the server is asked to stop and the calls under way are done.
pub async fn serve(mut listener: TcpListener, app: Arc<App>) {
    let mut stop = app.stop.clone();
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            // axum's way of accepting, which waits a moment and goes on when the system is out of files.
            (socket, _) = Listener::accept(&mut listener) => { connections.spawn(connection(socket, app.clone())); }
            Some(_) = connections.join_next() => {}
            _ = stop.wait_for(|stopping| *stopping) => break,
        }
    }
    drop(listener);
    while connections.join_next().await.is_some() {}
}

async fn connection(socket: TcpStream, app: Arc<App>) {
    let _ = socket.set_nodelay(true);
    let mut stop = app.stop.clone();
    let service = hyper::service::service_fn(move |request| {
        let app = app.clone();
        async move { Ok::<_, Infallible>(answer(&app, request).await) }
    });
    let mut serving = std::pin::pin!(hyper::server::conn::http2::Builder::new(TokioExecutor::new())
        // An exporter keeps its connection open for days. One whose machine has gone away is noticed and let go.
        .timer(TokioTimer::new()).keep_alive_interval(Duration::from_secs(60)).keep_alive_timeout(Duration::from_secs(20))
        .serve_connection(TokioIo::new(socket), service));
    // A connection that breaks off is the exporter's to open again; there is nobody here to tell.
    tokio::select! {
        _ = serving.as_mut() => return,
        _ = stop.wait_for(|stopping| *stopping) => serving.as_mut().graceful_shutdown(),
    }
    let _ = serving.await;
}

async fn answer(app: &App, request: Request<hyper::body::Incoming>) -> Response<Body> {
    let kind = request.headers().get(header::CONTENT_TYPE).and_then(|kind| kind.to_str().ok()).unwrap_or("");
    // What is not gRPC would not understand an answer in it.
    if request.method() != Method::POST || !kind.starts_with("application/grpc") {
        let mut response = Response::new(Body::from("This port takes OTLP over gRPC. OTLP over HTTP and the dashboard are on Vigil's other port.\n"));
        *response.status_mut() = StatusCode::UNSUPPORTED_MEDIA_TYPE;
        return response;
    }
    let result = export(app, request).await;
    let mut response = match result {
        Ok(message) => {
            let mut framed = Vec::with_capacity(PREFIX + message.len());
            framed.push(0);
            framed.extend_from_slice(&(message.len() as u32).to_be_bytes());
            framed.extend_from_slice(&message);
            let trailers = HeaderMap::from_iter([(header::HeaderName::from_static("grpc-status"), HeaderValue::from_static("0"))]);
            Response::new(Body::new(Full::new(Bytes::from(framed)).with_trailers(std::future::ready(Some(Ok(trailers))))))
        }
        // With no message to send, the outcome goes in the headers, and nothing follows them.
        Err(Failure(code, message)) => {
            let mut response = Response::new(Body::empty());
            response.headers_mut().insert("grpc-status", HeaderValue::from(code as u16));
            response.headers_mut().insert("grpc-message", escaped(&message));
            response
        }
    };
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/grpc"));
    response.headers_mut().insert("grpc-accept-encoding", HeaderValue::from_static("identity,gzip,deflate"));
    response
}

/// One call, from its headers to the message that answers it.
async fn export(app: &App, request: Request<hyper::body::Incoming>) -> Result<Vec<u8>, Failure> {
    let (head, body) = request.into_parts();
    let path = head.uri.path();
    if path != EXPORT {
        return Err(Failure(Code::Unimplemented, match path {
            "/opentelemetry.proto.collector.metrics.v1.MetricsService/Export" => "Vigil takes traces only. Set OTEL_METRICS_EXPORTER=none to stop sending metrics.".into(),
            "/opentelemetry.proto.collector.logs.v1.LogsService/Export" => "Vigil takes traces only. Set OTEL_LOGS_EXPORTER=none to stop sending logs.".into(),
            _ => format!("there is nothing at {path}"),
        }));
    }
    let kind = head.headers.get(header::CONTENT_TYPE).and_then(|kind| kind.to_str().ok()).unwrap_or("");
    if !matches!(kind.split(';').next().unwrap_or("").trim_end(), "application/grpc" | "application/grpc+proto") {
        return Err(Failure(Code::Unimplemented, format!("Vigil reads protobuf over gRPC, not {kind}")));
    }
    // Before the message is read: who may not send has no business filling memory.
    api::admit(app, &head.headers)?;
    let (compressed, message) = only_message(body).await?;
    let message = if compressed {
        if head.headers.get("grpc-encoding").is_none_or(|encoding| encoding == "identity") {
            return Err(Failure(Code::Internal, "the message is marked as compressed and grpc-encoding does not say how".into()));
        }
        api::unpack(&head.headers, "grpc-encoding", &message)?
    } else {
        (&message[..]).into()
    };
    let skipped = api::keep(app, &api::read_protobuf(&message)?)?;
    Ok(protobuf::response(skipped, api::LEFT_OUT))
}

/// The one message of a call, and whether it is compressed.
async fn only_message(mut body: hyper::body::Incoming) -> Result<(bool, Vec<u8>), Failure> {
    let damaged = |why: &str| Failure(Code::InvalidArgument, format!("the gRPC message could not be read: {why}"));
    let mut held = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|error| damaged(&error.to_string()))?;
        let Ok(data) = frame.into_data() else { continue };
        held.extend_from_slice(&data);
        // Refused by the length it announces, and not after all of it has been taken in.
        if let Some(length) = announced(&held) {
            if length > api::MOST_SENT {
                return Err(Refusal::TooLarge(api::too_large()).into());
            }
            if held.len() > PREFIX + length {
                return Err(damaged("more follows the one message an export has"));
            }
        }
    }
    match announced(&held) {
        Some(length) if held.len() == PREFIX + length && held[0] <= 1 => {
            let compressed = held[0] == 1;
            held.drain(..PREFIX);
            Ok((compressed, held))
        }
        Some(length) if held.len() == PREFIX + length => Err(damaged("its first byte is neither 0 nor 1")),
        _ => Err(damaged("it ends too early")),
    }
}

/// The length a message gives for itself, once enough of it is there to tell.
fn announced(held: &[u8]) -> Option<usize> {
    Some(u32::from_be_bytes(held.get(1..PREFIX)?.try_into().ok()?) as usize)
}

/// A message as `grpc-message` carries it: printable ASCII, and every other byte as a percent sign and two digits.
fn escaped(message: &str) -> HeaderValue {
    let mut out = String::with_capacity(message.len());
    for byte in message.bytes() {
        match byte {
            b' '..=b'~' if byte != b'%' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    HeaderValue::try_from(out).unwrap_or_else(|_| HeaderValue::from_static(""))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{now_ns, Engine};
    use crate::web::tests::ask;
    use hyper::client::conn::http2::SendRequest;
    use serde_json::Value;

    struct Server {
        address: std::net::SocketAddr,
        /// The dashboard and its API, over the same store.
        base: String,
        engine: Arc<Engine>,
        dir: std::path::PathBuf,
        stopping: tokio::sync::watch::Sender<bool>,
        serving: tokio::task::JoinHandle<()>,
    }

    async fn start(label: &str, key: Option<&str>) -> Server {
        let (base, dir, engine) = crate::admin::tests::serve(&format!("grpc-{label}"), None, key).await;
        let (stopping, stop) = tokio::sync::watch::channel(false);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Arc::new(App { engine: engine.clone(), key: key.map(str::to_string), demo: false, admin: None, exposed: false, read: Default::default(), stop });
        Server { address, base, engine, dir, stopping, serving: tokio::spawn(serve(listener, app)) }
    }

    /// A gRPC client as far as these tests need one: HTTP/2 over a socket, by hyper.
    async fn connect(address: std::net::SocketAddr) -> SendRequest<Full<Bytes>> {
        let socket = TcpStream::connect(address).await.unwrap();
        let (client, connection) = hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(socket)).await.unwrap();
        tokio::spawn(connection);
        client
    }

    fn framed(flag: u8, message: &[u8]) -> Vec<u8> {
        [&[flag][..], &(message.len() as u32).to_be_bytes(), message].concat()
    }

    fn gzipped(bytes: &[u8]) -> Vec<u8> {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let mut gzip = Command::new("gzip").arg("-c").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let (mut into, bytes) = (gzip.stdin.take().unwrap(), bytes.to_vec());
        let writing = std::thread::spawn(move || into.write_all(&bytes).unwrap());
        let out = gzip.wait_with_output().unwrap();
        writing.join().unwrap();
        assert!(out.status.success());
        out.stdout
    }

    #[derive(Debug)]
    struct Answer {
        code: u16,
        said: String,
        body: Vec<u8>,
    }

    /// Makes one call to `path` and reads the answer the way a gRPC client does, from the trailers or, where there is
    /// no message, from the headers.
    async fn call(client: &mut SendRequest<Full<Bytes>>, path: &str, headers: &[(&str, &str)], body: Vec<u8>) -> Answer {
        let request = Request::post(format!("http://vigil{path}")).header("te", "trailers");
        let request = if headers.iter().any(|(name, _)| *name == "content-type") { request } else { request.header("content-type", "application/grpc") };
        let request = headers.iter().fold(request, |request, (name, value)| request.header(*name, *value));
        client.ready().await.unwrap();
        let response = client.send_request(request.body(Full::new(Bytes::from(body))).unwrap()).await.unwrap();
        assert!(response.status() == 200 && response.headers()["content-type"] == "application/grpc", "{response:?}");
        let (head, body) = response.into_parts();
        let body = body.collect().await.unwrap();
        let outcome = body.trailers().cloned().unwrap_or(head.headers);
        Answer {
            code: outcome["grpc-status"].to_str().unwrap().parse().unwrap(),
            said: outcome.get("grpc-message").map_or("", |said| said.to_str().unwrap()).to_string(),
            body: body.to_bytes().to_vec(),
        }
    }

    async fn get(url: String) -> Value {
        tokio::task::spawn_blocking(move || serde_json::from_slice(&ask("GET", &url, &[], b"").2).unwrap()).await.unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_sent_over_grpc_plain_or_compressed_is_stored_exactly_as_over_http() {
        let sample = protobuf::tests::sample(now_ns() - 1_000_000_000);
        let run = format!("/api/traces/{}", "ab".repeat(16));
        let http = start("as-http", None).await;
        let (url, sent) = (format!("{}/v1/traces", http.base), sample.clone());
        let over_http = tokio::task::spawn_blocking(move || ask("POST", &url, &[("content-type", "application/x-protobuf")], &sent)).await.unwrap();
        assert_eq!(over_http.0, 200);
        let expected = get(format!("{}{run}", http.base)).await;
        assert_eq!((expected["spans"][0]["tool"].as_str(), expected["spans"][0]["error"].as_str()), (Some("lookup_order"), Some("upstream down")));

        // `compressed` is what a Collector sends unless told otherwise. It also names gzip on a message it did not compress.
        for (label, headers, body) in [
            ("plain", &[][..], framed(0, &sample)),
            ("compressed", &[("grpc-encoding", "gzip"), ("grpc-accept-encoding", "gzip"), ("user-agent", "a collector")], framed(1, &gzipped(&sample))),
            ("named-only", &[("grpc-encoding", "gzip"), ("content-type", "application/grpc+proto")], framed(0, &sample)),
        ] {
            let server = start(label, None).await;
            let answer = call(&mut connect(server.address).await, EXPORT, headers, body).await;
            // One of the two spans has no ids: a partial success, in the very bytes the answer over HTTP has.
            assert_eq!((answer.code, answer.body), (0, framed(0, &over_http.2)), "{label}");
            assert_eq!(get(format!("{}{run}", server.base)).await, expected, "{label}");
            let _ = std::fs::remove_dir_all(&server.dir);
        }
        let _ = std::fs::remove_dir_all(&http.dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_export_in_which_nothing_was_left_out_is_answered_with_an_empty_message() {
        let server = start("empty", None).await;
        let answer = call(&mut connect(server.address).await, EXPORT, &[], framed(0, &[])).await;
        assert_eq!((answer.code, answer.body), (0, vec![0, 0, 0, 0, 0]));
        let _ = std::fs::remove_dir_all(&server.dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_ingest_key_is_asked_for_as_over_http() {
        let server = start("key", Some("secret")).await;
        let mut client = connect(server.address).await;
        let body = framed(0, &protobuf::tests::sample(now_ns()));
        for wrong in [&[][..], &[("authorization", "Bearer guess")], &[("x-vigil-key", "guess")], &[("authorization", "secret")]] {
            let answer = call(&mut client, EXPORT, wrong, body.clone()).await;
            assert_eq!((answer.code, answer.said.as_str()), (Code::Unauthenticated as u16, "missing or wrong ingest key"), "{wrong:?}");
        }
        assert_eq!(server.engine.intake().refused_total, 4, "counted with the refusals over HTTP");
        assert!(server.engine.inner.read().unwrap().traces.is_empty());
        for right in [("authorization", "Bearer secret"), ("x-vigil-key", "secret")] {
            assert_eq!(call(&mut client, EXPORT, &[right], body.clone()).await.code, 0, "{right:?}");
        }
        let _ = std::fs::remove_dir_all(&server.dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_size_limits_are_those_of_http() {
        let server = start("limits", None).await;
        let mut client = connect(server.address).await;
        // A field nobody knows, filled up so that the message is exactly as long as allowed: read, and skipped.
        let filled = |length: usize| {
            let content = length - 6;
            let mut out = vec![0xfa, 0x01];
            out.extend([content as u8 | 0x80, (content >> 7) as u8 | 0x80, (content >> 14) as u8 | 0x80, (content >> 21) as u8]);
            out.resize(length, 0);
            out
        };
        assert_eq!(call(&mut client, EXPORT, &[], framed(0, &filled(api::MOST_SENT))).await.code, 0);
        let over = call(&mut client, EXPORT, &[], framed(0, &filled(api::MOST_SENT + 1))).await;
        assert!(over.code == Code::ResourceExhausted as u16 && over.said.contains("larger than 16 MB"), "{over:?}");
        // Refused on its announced length alone, with nothing of the message sent.
        let announced = call(&mut client, EXPORT, &[], vec![0, 0xff, 0xff, 0xff, 0xff]).await;
        assert!(announced.code == Code::ResourceExhausted as u16, "{announced:?}");
        // Small on the way, and more than allowed once unpacked.
        let bomb = tokio::task::spawn_blocking(|| gzipped(&vec![0; (64 << 20) + 1])).await.unwrap();
        assert!(bomb.len() < 1 << 20);
        let unpacked = call(&mut client, EXPORT, &[("grpc-encoding", "gzip")], framed(1, &bomb)).await;
        assert!(unpacked.code == Code::ResourceExhausted as u16 && unpacked.said.contains("unpacks to more than 64 MB"), "{unpacked:?}");
        assert_eq!(call(&mut client, EXPORT, &[], framed(0, &[])).await.code, 0, "the connection is still good");
        let _ = std::fs::remove_dir_all(&server.dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_that_cannot_be_read_is_refused_with_the_reason() {
        let server = start("refusals", None).await;
        let mut client = connect(server.address).await;
        let sample = protobuf::tests::sample(now_ns());
        let whole = framed(0, &sample);
        for (path, headers, body, code, said) in [
            (EXPORT, &[][..], vec![], Code::InvalidArgument, "ends too early"),
            (EXPORT, &[], whole[..3].to_vec(), Code::InvalidArgument, "ends too early"),
            (EXPORT, &[], whole[..whole.len() - 1].to_vec(), Code::InvalidArgument, "ends too early"),
            (EXPORT, &[], [whole.clone(), whole.clone()].concat(), Code::InvalidArgument, "more follows"),
            (EXPORT, &[], framed(2, &sample), Code::InvalidArgument, "neither 0 nor 1"),
            (EXPORT, &[], framed(0, b"x"), Code::InvalidArgument, "not an OTLP trace export in protobuf"),
            (EXPORT, &[("grpc-encoding", "gzip")], framed(1, &sample), Code::InvalidArgument, "could not be unpacked"),
            (EXPORT, &[], framed(1, &gzipped(&sample)), Code::Internal, "grpc-encoding does not say how"),
            (EXPORT, &[("grpc-encoding", "zstd")], framed(1, &sample), Code::Unimplemented, "not zstd"),
            (EXPORT, &[("content-type", "application/grpc+json")], framed(0, b"{}"), Code::Unimplemented, "application/grpc+json"),
            ("/opentelemetry.proto.collector.metrics.v1.MetricsService/Export", &[], framed(0, &[]), Code::Unimplemented, "OTEL_METRICS_EXPORTER=none"),
            ("/opentelemetry.proto.collector.logs.v1.LogsService/Export", &[], framed(0, &[]), Code::Unimplemented, "OTEL_LOGS_EXPORTER=none"),
            ("/grpc.health.v1.Health/Check", &[], framed(0, &[]), Code::Unimplemented, "nothing at /grpc.health"),
        ] {
            let answer = call(&mut client, path, headers, body).await;
            assert!(answer.code == code as u16 && answer.said.contains(said) && answer.body.is_empty(), "{path} {headers:?}: {answer:?}");
        }
        // What is not gRPC at all gets an answer in plain HTTP.
        let request = Request::get("http://vigil/").body(Full::new(Bytes::new())).unwrap();
        let response = client.send_request(request).await.unwrap();
        assert!(response.status() == 415 && !response.headers().contains_key("grpc-status"));
        assert!(server.engine.inner.read().unwrap().traces.is_empty());
        let _ = std::fs::remove_dir_all(&server.dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_batch_that_cannot_be_written_is_answered_so_that_the_exporter_sends_it_again() {
        let server = start("unwritable", None).await;
        server.engine.break_log();
        let answer = call(&mut connect(server.address).await, EXPORT, &[], framed(0, &protobuf::tests::sample(now_ns()))).await;
        assert!(answer.code == Code::Unavailable as u16 && answer.said.contains("could not write to the log"), "{answer:?}");
        let _ = std::fs::remove_dir_all(&server.dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn many_calls_at_once_share_a_connection() {
        let server = start("at-once", None).await;
        let client = connect(server.address).await;
        let mut calls = tokio::task::JoinSet::new();
        for n in 0..100u8 {
            let mut client = client.clone();
            calls.spawn(async move {
                // A run of its own for each: the sample's trace id is sixteen bytes of 0xAB.
                let mut sample = protobuf::tests::sample(now_ns());
                let at = sample.windows(16).position(|bytes| bytes == [0xAB; 16]).unwrap();
                sample[at] = n;
                call(&mut client, EXPORT, &[], framed(0, &sample)).await.code
            });
        }
        assert!(calls.join_all().await.iter().all(|code| *code == 0));
        assert_eq!(server.engine.inner.read().unwrap().traces.len(), 100);
        let _ = std::fs::remove_dir_all(&server.dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_exporter_s_idle_connection_does_not_hold_up_shutdown() {
        let server = start("stop", None).await;
        let mut client = connect(server.address).await;
        assert_eq!(call(&mut client, EXPORT, &[], framed(0, &[])).await.code, 0);
        server.stopping.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), server.serving).await.expect("the server should stop while an exporter is connected").unwrap();
        assert!(TcpStream::connect(server.address).await.is_err(), "nothing listens there any more");
        let _ = std::fs::remove_dir_all(&server.dir);
    }

    #[test]
    fn a_message_with_other_than_printable_ascii_is_escaped() {
        assert_eq!(escaped("100% d\u{e9}j\u{e0}\nvu"), "100%25 d%C3%A9j%C3%A0%0Avu");
    }
}
