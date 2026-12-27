# Vigil

Observability for AI agents, in one small binary.

An agent can call the same tool seven times in a row, get an error back from a tool and answer the customer anyway, or burn through a context window, and still report success. Ordinary monitoring sees a 200 and moves on. Vigil reads the agent's traces, finds those runs, groups them into issues, and shows what each one cost.

![Overview](docs/overview.png)

It is written in Rust, stores data in its own append-only log, and serves its dashboard from the same 3 MB executable. There is no database to run and no front-end build.

## Try it

```bash
cargo run --release -- serve --demo
```

Open http://127.0.0.1:4319. `--demo` fills the store with a day of simulated agents and keeps new runs arriving; the dashboard labels this as simulated traffic. Leave the flag off to start empty.

## Send it your own agent's traces

Vigil accepts OpenTelemetry traces over HTTP as JSON and understands the [GenAI semantic conventions](https://opentelemetry.io/docs/specs/semconv/gen-ai/), so any SDK or framework that emits them works without a Vigil-specific library:

```bash
export OTEL_EXPORTER_OTLP_PROTOCOL=http/json
export OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=http://127.0.0.1:4319/v1/traces
```

Protobuf-encoded and compressed requests are refused with a 415 and a message saying which setting to change. Start with `--key <secret>` to require `Authorization: Bearer <secret>` on ingest; an `x-vigil-key: <secret>` header is accepted as well, for exporters that cannot set `Authorization`.

## What it finds

| Finding | What happened |
|---|---|
| Loop | The same tool was called several times in a row with identical arguments (needs the exporter to record tool arguments) |
| Swallowed tool error | A tool never succeeded, and the run still ended as a success |
| Tool retry / tool error | A tool failed and was retried, or failed outright |
| Model retry / model error | The model provider returned an error (overloaded, rate limited) |
| Truncated answer | The model stopped because it hit its output limit |
| Empty answer | The model returned nothing |
| Context pressure | A single call's input passed the context threshold |
| Runaway run | More model calls in one run than the limit |
| Expensive run | One run cost more than the limit |
| Slow tool | One tool call took longer than the limit |

Findings that share a cause are grouped into one issue, with a count, first and last seen, and a 24-hour trend. An issue you mark resolved reopens by itself if it happens again.

![A run](docs/run.png)

![Issues](docs/issues.png)

## How it works

```
OTLP/HTTP JSON ──> parser ──> write-ahead log (CRC per record, 32 MB segments)
                                   │
                                   └─> in-memory index ──> detectors ──> issues
                                              │
                          HTTP API + live event stream ──> dashboard
```

- **Storage** (`src/wal.rs`). Every batch is appended to a segment file as a length, a CRC-32 and the payload. On start the log is replayed into memory. A record cut short by a crash is detected and trimmed, and the rest of the data is kept. Old segments are deleted once the log passes `--max-disk-mb`.
- **Durability.** A batch is written before the request is answered and flushed to disk within 200 ms, so a power cut can lose at most that window. A killed process loses nothing that was acknowledged.
- **Percentiles** (`src/hist.rs`). Latency goes into a log-linear histogram with 16 buckets per doubling, which keeps the median and 95th percentile within about 6% using 1,024 counters, and merges exactly across time buckets.
- **Cost** (`src/pricing.rs`). Token counts are priced from a table matched by the longest model-name prefix. A model with no price is shown as unpriced and never guessed. Put a `prices.json` in the data folder to replace the table.
- **Detectors** (`src/detect.rs`). Each is a pure function over one run's spans and returns a finding with a fingerprint; the engine groups by fingerprint.
- **Dashboard** (`ui/`). Plain HTML, CSS and JavaScript compiled into the binary. Charts are drawn as SVG by hand. Text from traces is always inserted as text, never as HTML.

## Measured

On an Apple-silicon laptop, release build, one client sending one run per request over HTTP:

| | |
|---|---|
| Ingest | 3,000 runs (24,410 spans) in 0.60 s |
| Disk | 12.2 MB for those runs, about 500 bytes a span |
| Recovery | After `kill -9` and a log cut mid-record: 24,398 of 24,410 spans loaded, the one torn record dropped |
| Binary | 2.9 MB |

These are single runs on one machine, not a benchmark suite.

## Commands

```
vigil serve [--port 4319] [--host 127.0.0.1] [--data ./vigil-data] [--demo]
            [--key <secret>] [--max-traces 200000] [--max-disk-mb 2048]
vigil send  [--url http://127.0.0.1:4319] [--count 50] [--key <secret>]
```

`vigil send` posts simulated runs to a running Vigil over HTTP, which is a quick way to check an installation end to end.

## API

| | |
|---|---|
| `POST /v1/traces` | OTLP/HTTP JSON ingest |
| `GET /api/overview?range=24h&service=` | Headline figures, time series, per-model and per-agent totals |
| `GET /api/traces?range=&service=&status=&model=&q=&min_ms=&issue=&before=&limit=` | Runs, newest first. `status` is `error`, `flagged` or `ok`; `before` is a start time in Unix milliseconds, for paging back; `limit` is at most 500 |
| `GET /api/traces/{id}` | One run with its spans and findings |
| `GET /api/issues?status=open&service=` | Grouped findings. `status` is `open`, `resolved` or `all` |
| `POST /api/issues/resolve` | `{"fingerprint": "...", "resolved": true}` |
| `GET /api/meta` | Version, agents and models seen, runs and spans held, disk use, and the detector limits |
| `GET /api/stream` | Server-sent events, one per run that changes |

## Tests

```bash
cargo test
```

47 tests cover the command line, the log (ordering, torn records, flipped bits in the newest and in older segments, rollover and pruning), the histogram's error bound, pricing, the OTLP parser, every detector, issue grouping and reopening, and an end-to-end test that starts the server, sends a run over HTTP, reads it back through the API, restarts, and reads it again. Another checks that an open live stream does not hold up shutdown.

## Limits

- All runs held are also kept in memory, so one node holds what fits in RAM (`--max-traces` caps it). There is no clustering.
- Ingest is OTLP JSON only; protobuf and gRPC are not implemented.
- The dashboard has no sign-in. Bind it to localhost or put it behind a proxy that does.
- The built-in price table covers current Claude models; add others in `prices.json`.

## License

MIT
