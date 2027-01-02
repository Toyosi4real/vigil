# Vigil

Observability for AI agents, in one small binary.

An agent can call the same tool seven times in a row, get an error back from a tool and answer the customer anyway, or burn through a context window, and still report success. Ordinary monitoring sees a 200 and moves on. Vigil reads the agent's traces, finds those runs, groups them into issues, and shows what each one cost.

![Overview](docs/overview.png)

It is written in Rust, stores data in its own append-only log, and serves its dashboard from the same 9 MB executable. There is no database to run and no front-end build.

## Try it

```bash
cargo run --release -- serve --demo
```

Building it takes Rust and a C compiler. Open http://127.0.0.1:4319. `--demo` fills the store with a day of simulated agents and keeps new runs arriving; the dashboard labels this as simulated traffic. Leave the flag off to start empty.

## Send it your own agent's traces

Vigil accepts OpenTelemetry traces over HTTP, as protobuf or as JSON, and over gRPC, and understands the [GenAI semantic conventions](https://opentelemetry.io/docs/specs/semconv/gen-ai/), so any SDK or framework that emits them works without a Vigil-specific library. Spans that follow the [OpenInference](https://github.com/Arize-ai/openinference) conventions instead (`openinference.span.kind`, `llm.model_name`, `llm.token_count.*`, `tool.name`), or those of [OpenLLMetry](https://github.com/traceloop/openllmetry) (`traceloop.span.kind`, `llm.request.type`) and of the [Vercel AI SDK](https://ai-sdk.dev/docs/ai-sdk-core/telemetry) (`ai.operationId`, `ai.toolCall.*`), are read the same way:

```bash
export OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf   # http/json works too
export OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=http://127.0.0.1:4319/v1/traces
```

Exporters that speak gRPC have a port of their own, 4317, the one OpenTelemetry sets aside for it:

```bash
export OTEL_EXPORTER_OTLP_PROTOCOL=grpc
export OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=http://127.0.0.1:4317
```

An OpenTelemetry Collector sends over gRPC with its `otlp` exporter. That one expects TLS unless told otherwise, and Vigil has none of its own, so the exporter needs the two `tls` lines, as it does for any receiver without a certificate:

```yaml
exporters:
  otlp:
    endpoint: 127.0.0.1:4317
    tls:
      insecure: true
```

`--grpc-port` chooses another port and `--no-grpc` leaves it closed. If 4317 is taken, by a Collector on the same machine for instance, and you did not ask for it with `--grpc-port`, Vigil says so and starts without gRPC. Keys, size limits and what is stored are the same whichever way a run arrives.

The automated tests use a gRPC client written for them, on top of the HTTP/2 library Vigil itself uses. It was also tried by hand with a real OpenTelemetry Collector (0.167.0, its `otlp` exporter, gzip as it sends by default): with the two `tls` lines above all 40 of 40 runs sent through it arrived, and without them none did, because the exporter then insists on TLS. Newer Collectors call the same exporter `otlp_grpc`. It has not been tried with an OpenTelemetry SDK.

Requests may be compressed with gzip, as an OpenTelemetry Collector does unless told otherwise, or deflate. Ingest is open until a key exists. Create keys on the Admin page, or start with `--key <secret>` (or `VIGIL_INGEST_KEY` in the environment, which keeps the key out of the process list), and from then on a request must carry one as `Authorization: Bearer <key>`; an `x-vigil-key: <key>` header is accepted as well, for exporters that cannot set `Authorization`.

## What it finds

| Finding | What happened |
|---|---|
| Loop | The same tool was called several times in a row with identical arguments (needs the exporter to record tool arguments) |
| Swallowed tool error | A tool never succeeded, and the run still ended as a success |
| Tool retry / tool error | A tool failed and was retried, or failed outright |
| Model retry / model error | The model provider returned an error (overloaded, rate limited) |
| Truncated answer | The model stopped because it hit its output limit |
| Empty answer | The model returned nothing |
| Refused answer | The model declined to answer, or a content filter withheld what it wrote, and the call still counted as a success |
| Context pressure | A single call's input passed the context threshold |
| Runaway run | More model calls in one run than the limit |
| Expensive run | One run cost more than the limit |
| Slow tool | One tool call took longer than the limit |

Findings that share a cause are grouped into one issue, with a count, first and last seen, and a 24-hour trend. An issue you mark resolved reopens by itself if it happens again.

![A run](docs/run.png)

![Issues](docs/issues.png)

## Where did it go wrong?

A finding says what happened. The comparison shows where. Open it from any run or issue and Vigil puts the run beside a healthy run of the same agent and points at the first step where the two part ways.

![Run comparison](docs/compare.png)

- **Choosing the healthy run.** Vigil looks at up to 200 healthy runs of the same agent doing the same job, nearest in time first, and takes the one that begins with the most steps in common, then the one that lines up best overall, then the nearest. The view says which run it chose and why, and offers the runners-up.
- **Lining the runs up.** Each run is reduced to its model calls, tool calls and retrievals in order, and the two lists are aligned the way a diff aligns two texts (Needleman–Wunsch). A step that only one run has leaves a gap beside it and does not push everything after it out of line.
- **The first divergence.** Two steps that line up still differ if one failed, was cut off, was refused, returned nothing, repeated the call before it with identical arguments, was flagged by a detector, used another model, or asked for a tool where the other gave its answer. The first such row, or the first step only one run has, is the divergence, stated in a sentence: "The call to web_search was repeated here with the same arguments as the call before it. The healthy run did not repeat it."
- **From there on.** What each run did after that point (model calls, tool calls, failures, tokens, time), and the difference in cost, duration, tokens and calls between the two runs as a whole. Click any row for both steps' arguments, error, tokens and cost.
- **Any two runs.** Paste a run id to compare with a run of your choice, healthy or not, and swap sides.

It does not guess. When no healthy run of that agent is held it says so instead of comparing with something unlike it, and when a run has no model or tool calls recorded it says there are no steps to line up. Where tool arguments were not recorded, it notes that a repeated call cannot be told from a new one.

## Admin

The Admin page in the sidebar changes how Vigil behaves while it runs. Every change is checked before it is accepted, saved in the data folder so it holds after a restart, and listed in an audit trail.

- **Retention.** How long runs are kept, how many, and how large the log may grow, with the current disk use beside them. A preview says what a change would remove before you save it. "Prune now" removes runs once, older than a given age or all but the newest so many, and takes them out of the log so they are gone from disk as well; it shows what it would remove first, and new runs keep arriving while it works.
- **Detectors.** Switch each detector on or off and set its limit: how many repeats make a loop, what a run may cost, how slow a tool may be, how many model calls, how many input tokens. Before saving, a preview judges the runs of the last 24 hours again and shows, detector by detector, how many it flags now and how many it would. Saving applies the settings to every run held, not only to new ones.
- **Alerts.** Off until you give an address. From then on a critical issue that was not open before is sent there once, as JSON; see [Alerts](#alerts).
- **Model prices.** The table used for cost, row by row. Change a price, add one for a model that showed up in traffic without a price, or go back to the built-in table. Runs already held are priced again on the spot.
- **Ingest keys.** Create and revoke the keys ingest asks for, over HTTP and gRPC alike. A key is shown once, when it is made; Vigil keeps only its SHA-256 hash and last four characters, and compares keys without stopping at the first difference. With no keys, ingest is open, and the page says so.
- **Admin keys.** Give each person who may change settings a key of their own, under their name; see [Who can reach it](#who-can-reach-it).
- **Status.** Version, uptime, what ingest took in over the last minute and how many requests it refused, storage size, and the format versions of the settings file and the log.
- **Audit trail.** Each change with its time, who made it and what it changed, such as `loop_repeats: 3 → 2`. Keys never appear in it.

### Who can reach it

Set `VIGIL_ADMIN_KEY` (16 characters or more) and every admin request must carry it, or a person's own admin key; the page asks for one and keeps it for that browser tab only. With neither, Vigil refuses to start on anything but a loopback address, and the admin API answers only requests addressed to localhost from its own page, which keeps other sites and DNS tricks out.

```bash
export VIGIL_ADMIN_KEY="$(openssl rand -hex 24)"   # keep it: the Admin page asks for it
vigil serve --host 0.0.0.0
```

The key in `VIGIL_ADMIN_KEY` is one key for everybody, so what is done with it is listed in the audit trail as done by the "shared admin key". For a trail that names people, make each of them a key under "Admin keys" on the Admin page. It is shown once, when it is made; Vigil keeps its SHA-256 hash, its last four characters and the name. No two keys may have the same name. A change made with Ada's key is listed as Ada's.

- A person's key opens the Admin page, and where a read key is required it signs in to the dashboard as well: one sign-in, no second key to type, and the changes made in that browser carry the name.
- From the first such key on, the admin API asks for a key on localhost too, and Vigil may be started on a network address without `VIGIL_ADMIN_KEY`. The last one cannot be revoked while the network could reach a server that has no other lock.
- Revoking a key ends every sign-in made with it. If all of them are lost, start Vigil with `VIGIL_ADMIN_KEY` set and make new ones.
- Everyone with an admin key may change everything, other people's keys included; there are no lesser roles.

### Who can see the runs

Without a read key, anyone who can reach the dashboard can read every run, which is what you want on your own machine. Set `VIGIL_READ_KEY` (16 characters or more; separate several with commas) and every page and every answer of the API requires one:

```bash
export VIGIL_READ_KEY="$(openssl rand -hex 24)"
vigil serve
curl -H "Authorization: Bearer $VIGIL_READ_KEY" http://127.0.0.1:4319/api/meta
```

A browser is asked for the key once and stays signed in for 30 days, until "Sign out", or until the key is taken out of the variable and Vigil restarted. It holds a signed cookie, not the key. Only the sign-in page with its script and styles is served without one. Scripts and Prometheus (`/metrics`) send the key as a bearer token.

The kinds of key are separate. An ingest key only sends runs, and ingest stays open until one exists, whether or not there is a read key. A read key shows everything, and marks issues resolved. The admin API wants an admin key where there is one: `VIGIL_ADMIN_KEY`, which opens nothing else, or a person's own, which also reads. Where there is none, a read key is enough for it on localhost.

Vigil speaks plain HTTP, and gRPC without TLS, so on a network put both ports behind a proxy that adds TLS, or keys and runs can be read on the way.

### Alerts

Give an `https://` or `http://` address on the Admin page and Vigil posts to it when a critical issue (a loop, a swallowed tool error, a runaway or expensive run) appears that was not open before, or comes back after it was resolved. "Send a test" checks the address. Several issues at once make one message:

```json
{
  "event": "issues.opened",
  "text": "Vigil found a new critical issue: lookup_order failed but the run reported success (support-agent)",
  "total": 1,
  "issues": [{
    "fingerprint": "tool_swallowed|support-agent|lookup_order|upstream down", "kind": "tool_swallowed",
    "title": "lookup_order failed but the run reported success", "detail": "...", "service": "support-agent",
    "reopened": false, "runs": 1, "first_seen_ms": 1767000000000, "last_seen_ms": 1767000000000, "latest_run": "5b8e...",
    "path": "/#/traces/issue=tool_swallowed%7Csupport-agent%7Clookup_order%7Cupstream%20down"
  }]
}
```

`text` is the field chat tools show, and `path` leads to the issue's runs when added to the dashboard's address. An issue is held back for ten seconds and looked at again, so a failure whose retry arrives in the next batch is not announced; while its run is unfinished it is held for up to two minutes. A message that is refused or finds nobody there is tried again, after 15 seconds at first and at most every 10 minutes, for as long as the issue is open. What is waiting is kept in `alerts-waiting.json` in the data folder, so an alert that had not got through when the server stopped, or was killed, is sent after the next start. One that was being sent at that very moment may arrive twice. Redirects are not followed, and the audit trail names only the host, since a webhook's path is often its secret.

An https address must show a certificate from an authority the machine trusts, or nothing is sent and the Admin page says why. An authority of your own counts once the system trusts it, or when `SSL_CERT_FILE` names a PEM file with it; that file then stands in for the system's list. Where the system has no list, as in a bare container, Vigil uses the one it carries.

The settings live beside the log: `settings.json` (retention, detectors, the alert address, names and hashes of keys), `prices.json`, `alerts-waiting.json` and `audit.jsonl`. Each is written to a temporary file and renamed into place, so a crash leaves the old file or the new one, never half of each. A settings file that does not pass the checks stops Vigil from starting, with a message naming the file, instead of running on guessed values. Limits saved here take precedence over `--max-traces` and `--max-disk-mb`.

## How it works

```
OTLP (HTTP, gRPC) ──> parser ──> write-ahead log (CRC per record, 32 MB segments)
                                      │
                                      ├─> in-memory index ──> detectors ──> issues
                                      │          │
                                      └─ older runs, on demand
                                                 │
                             HTTP API + live event stream ──> dashboard
```

- **Storage** (`src/wal.rs`). Every batch is appended to a segment file as a length, a CRC-32 and the payload. On start the log is read through once. A record cut short by a crash is detected and trimmed, one that was damaged on the disk is stepped over, and the rest of the data is kept. Old segments are deleted once the log passes its size limit, or once everything in them is older than the age limit; runs that were only in those go with them.
- **Memory** (`src/engine.rs`, `src/shelf.rs`). For every run held, its summary, findings and the places of its records in the log are in memory, so lists, charts, search and issues never touch the disk. The steps themselves are kept for the runs that reported last, up to `--memory-mb` (1024 by default). Opening an older run, comparing it, adding to it, or judging all runs by new settings reads those steps back from the log. Reading the log at the start keeps to the same limit.
- **Pruning.** A prune closes the segment being written, so that new runs go to the next one, and then works through the closed segments: one that holds a pruned run gets a replacement without it, the others are left alone. The replacements take effect together once all are written. If Vigil is stopped before that, nothing was removed; if after, the next start finishes the job. Memory is given up a few runs at a time, so ingest never waits for the whole.
- **Durability.** A batch is written before the request is answered and flushed to disk within 200 ms, so a power cut can lose at most that window. A killed process loses nothing that was acknowledged. The data folder is locked while a server has it open, and a second server pointed at the same folder refuses to start.
- **Protobuf** (`src/protobuf.rs`). The few OTLP messages that carry traces are decoded by hand into the JSON form of the same request, so there is one reading of spans however they arrived. Compressed requests are unpacked by `src/inflate.rs`, to 64 MB at most.
- **gRPC** (`src/grpc.rs`). HTTP/2 comes from the hyper library, which the HTTP server already stands on. What gRPC adds for a call with one message each way, a five-byte prefix and a status in the trailers, is written by hand, so building Vigil takes no `protoc` and no generated code. From there on a batch takes the same steps as one over HTTP. A batch that could not be written is answered `UNAVAILABLE`, after which an exporter sends it again.
- **Percentiles** (`src/hist.rs`). Latency goes into a log-linear histogram with 16 buckets per doubling, which keeps the median and 95th percentile within about 6% using 1,024 counters, and merges exactly across time buckets.
- **Cost** (`src/pricing.rs`). Token counts are priced from a table matched by the longest model-name prefix, with input read from or written to the prompt cache at its own price. A model with no price is shown as unpriced and never guessed. The table can be changed on the Admin page, which saves it as `prices.json` in the data folder; a file written by hand works too.
- **Comparison** (`src/compare.rs`). Candidates are picked from the index, and their steps are read from the log where they are not in memory; ranking and step alignment are pure functions. Nothing is precomputed or stored. Runs longer than 1,500 steps are compared on their first 1,500.
- **Detectors** (`src/detect.rs`). Each is a pure function over one run's spans and returns a finding with a fingerprint; the engine groups by fingerprint. Findings are never stored, so new limits apply to old runs as well. Ingest goes on while old runs are judged again.
- **Alerts** (`src/alerts.rs`). Ingest notes the critical issues a batch opens; a thread of its own looks at them again once they have stood for a moment and sends one message, so a slow address holds up neither ingest nor a shutdown. What waits is written down before the batch that raised it is acknowledged. HTTPS is rustls with the system's certificate authorities.
- **Settings** (`src/settings.rs`, `src/admin.rs`, `src/keys.rs`). The saved settings, the audit trail, the admin API and its access rule, and key hashing. SHA-256 is implemented in the binary and tested against the published vectors, so keys add no dependency.
- **Sign-in** (`src/signin.rs`). One check stands before every route and lets through only what is named as open, so a new route is protected without anyone remembering to. The cookie holds when it runs out and an HMAC-SHA-256 made with the key's digest; nothing is stored on the server.
- **Dashboard** (`ui/`). Plain HTML, CSS and JavaScript compiled into the binary. Charts are drawn as SVG by hand. Text from traces is always inserted as text, never as HTML. Behind that, every response carries a Content-Security-Policy that lets the page load Vigil's own files and nothing else, and forbids showing it inside another site's frame.

## Measured

On an Apple-silicon laptop, release build, one client sending one run per request over HTTP:

| | |
|---|---|
| Ingest | 3,000 runs (24,410 spans) in 0.60 s; one run of 40,000 steps, sent 5,000 at a time, in 0.32 s |
| Disk | 12.2 MB for those runs, about 500 bytes a span |
| Recovery | After `kill -9` and a log cut mid-record: 24,398 of 24,410 spans loaded, the one torn record dropped |
| Start | 100,000 runs (700,000 spans, a 210 MB log) loaded and judged in 0.8 to 0.9 s |
| Larger than memory | 700,000 runs with long texts, a 60.5 GB log on a machine with 16 GB of memory, default settings but for `--max-traces` and `--max-disk-mb`: opened in 28 s, with 2.8 GB of memory at most. The oldest run was found by its id in 0.6 s and opened in 4 ms; judging every run by a new limit took 33 s |
| Index | About 2.5 KB of memory for each run of 7 or 8 steps, besides the steps themselves |
| Prune | 100,000 of 200,000 runs taken out of a 478 MB log in 1.3 to 2.7 s, while a client went on sending: its slowest request took 7, 12 and 19 ms in three tries, and the median one under 1 ms |
| Binary | 9.0 MB |

These are single runs on one machine, not a benchmark suite.

## Commands

```
vigil serve [--port 4319] [--grpc-port 4317 | --no-grpc] [--host 127.0.0.1] [--data ./vigil-data] [--demo]
            [--key <secret>] [--max-traces 200000] [--max-disk-mb 2048] [--memory-mb 1024]
vigil send  [--url http://127.0.0.1:4319] [--count 50] [--key <secret>]
```

`VIGIL_ADMIN_KEY` in the environment protects the Admin page and `/api/admin`; it is required to listen on a non-loopback address, unless people have admin keys of their own. `VIGIL_INGEST_KEY` is read by `serve` and `send` when `--key` is not given. `VIGIL_READ_KEY` makes every page and the read API require a key.

`vigil send` posts simulated runs to a running Vigil over HTTP, which is a quick way to check an installation end to end.

## API

| | |
|---|---|
| `POST /v1/traces` | OTLP/HTTP ingest, protobuf or JSON by the request's `Content-Type` |
| gRPC `opentelemetry.proto.collector.trace.v1.TraceService/Export` | The same over gRPC, on port 4317; gzip, deflate or uncompressed |
| `GET /api/overview?range=24h&service=` | Headline figures, time series, per-model and per-agent totals |
| `GET /api/traces?range=&service=&status=&model=&q=&min_ms=&issue=&sort=&cursor=&before=&limit=` | Runs, newest first, or with `sort` set to `duration`, `tokens` or `cost`, the largest first. `q` is looked for in the run's name, id, agent, conversation (`gen_ai.conversation.id` or `session.id`), error, models and finding titles, whatever the case; `status` is `error`, `flagged` or `ok`; `limit` is at most 500. While there is more, the answer carries a `next`; send it back as `cursor` for the following page. With `issue`, the fingerprint of one, the answer also names that issue. `before`, a start time in Unix milliseconds, starts the list further back where it is not sorted |
| `GET /api/traces/{id}` | One run with its spans and findings |
| `GET /api/compare/{id}?with=` | The run lined up against the most comparable healthy run of the same agent, or against the run named in `with`. `status` is `ok` (with `rows`, `divergence`, both runs' steps, and how the baseline was chosen), `no_baseline` or `not_enough`, the last two with a `message` saying why |
| `GET /api/issues?status=open&service=` | Grouped findings. `status` is `open`, `resolved` or `all` |
| `POST /api/issues/resolve` | `{"fingerprint": "...", "resolved": true}` |
| `GET /api/meta` | Version, agents and models seen, runs and spans held, how many of the runs are in memory, disk use, and the detector limits |
| `GET /api/stream` | Server-sent events, one per run that changes |
| `GET /metrics` | The same figures for Prometheus: what ingest took in, the log's size and health, runs held and in memory, open issues by severity, and each agent's runs, failures, findings, cost and 95th percentile over the last hour |

With `VIGIL_READ_KEY` set, everything but ingest requires `Authorization: Bearer <key>`, with a read key or a person's admin key, or the cookie of a sign-in, and answers 401 otherwise.

| | |
|---|---|
| `POST /api/sign-in` | `{"key": "..."}`. Takes a read key or a person's admin key and answers with the cookie that stands for it, or 401 when it is neither |
| `POST /api/sign-out` | Takes the cookie away again |

The admin API. With `VIGIL_ADMIN_KEY` set, or once someone has an admin key, send one as `Authorization: Bearer <key>` or `x-vigil-admin-key: <key>`. Bodies are JSON; a field Vigil does not know is refused, not ignored.

| | |
|---|---|
| `GET /api/admin/state` | Everything the Admin page shows: status, retention, detectors, prices, ingest keys (never the keys themselves) and the latest audit entries |
| `PUT /api/admin/retention` | `{"max_age_hours": 72, "max_runs": 200000, "max_disk_mb": 2048}`; `max_age_hours` may be `null` for no age limit |
| `POST /api/admin/retention/preview` | The same body; answers with the runs and log segments it would remove, and removes nothing |
| `POST /api/admin/prune` | `{"older_than_hours": 168}` or `{"keep_newest": 5000}`. Removes those runs for good, log included, without holding up ingest |
| `POST /api/admin/prune/preview` | The same body; answers with what would be removed |
| `PUT /api/admin/detectors` | Every detector's switch and limit, as `GET /api/admin/state` gives them under `detectors.limits` |
| `POST /api/admin/detectors/preview?hours=24` | The same body; runs flagged now and under those settings, per detector |
| `PUT /api/admin/alerts` | `{"url": "http://127.0.0.1:9000/alerts"}`. Where new critical issues are sent |
| `DELETE /api/admin/alerts` | Turns alerts off |
| `POST /api/admin/alerts/test` | Sends a test message to the saved address; 502 with the reason when it does not arrive |
| `PUT /api/admin/prices` | `{"prices": [{"prefix": "claude-sonnet-5", "input": 2, "output": 10, "cache_read": 0.2, "cache_write": 2.5}]}`, the whole table, in dollars per million tokens. Left out, `cache_read` is a tenth of `input` and `cache_write` one and a quarter times it |
| `DELETE /api/admin/prices` | Back to the built-in table |
| `POST /api/admin/keys` | `{"name": "production exporter"}`. The answer holds the new key, the only time it is given |
| `DELETE /api/admin/keys/{id}` | Revokes a key |
| `POST /api/admin/people` | `{"name": "Ada Obi"}`. Makes that person's admin key; the answer holds it, the only time it is given |
| `DELETE /api/admin/people/{id}` | Revokes a person's admin key and signs them out |
| `GET /api/admin/audit?limit=100` | The audit trail, newest first. `by` is who made the change, and is left out where no key was asked for |

## Tests

```bash
cargo test
```

190 tests cover the command line, the log (ordering, torn records, a damaged record with good ones after it, a disk that fills up partway through a write, batches larger than a record, flipped bits in the newest and in older segments, rollover, and pruning with runs arriving at every stage of it, cut short by a crash or refused by the disk), the histogram's error bound, pricing, the OTLP parser with the attribute names of each convention it reads, protobuf and compressed requests (whole, cut short and damaged), gRPC over a real socket (a run stored exactly as over HTTP, keys, size limits, each refusal's status, a hundred calls at once on one connection, and shutdown with an exporter connected), every detector, issue grouping and reopening, run comparison (the alignment, the choice of baseline, each kind of divergence, and the API's answers when there is nothing to compare with), paging through runs that started together, and an end-to-end test that starts the server, sends a run over HTTP, reads it back through the API, restarts, and reads it again. Another checks that an open live stream does not hold up shutdown.

The settings are tested the same way: what is refused on the way in and out of `settings.json`; detector switches and limits taking effect on runs already held and after a restart; a price change altering what a run costs and a reset restoring it; retention by age and by count, a prune that leaves the log holding only what remains, and the longest a batch waits while a large log is pruned; ingest refusing a missing, wrong, shortened or revoked key and accepting a good one in either header; SHA-256 and HMAC against their published vectors; and the admin API over HTTP, with and without an admin key, including requests addressed to another host name or sent from another site.

A store with next to no memory for steps is put through the same things as one with plenty (runs that arrive in pieces, restarts, new limits and prices, prunes) and must give the same answers each time.

The read key is tested on every route found in the source: each is refused without the key. So are the cookie (run out, altered, or made with a key since taken away), signing in and out, and the live stream. Admin keys are tested with two people who change settings with keys of their own and are each named in the trail, before and after a restart, and with one who signs in, changes something from the page, and is shut out once the key is revoked.

Alerts are tested against a listener on the same machine: a new critical issue announced once, a failure whose retry arrives held back, a message refused or redirected and tried again, nothing sent while alerts are off or for issues that were open before they were turned on, what waited at a stop sent once after the next start, an https address sent to only when its certificate is trusted and is for that address, and no webhook path in the audit trail or an error.

Thirteen of them run the built binary itself: `serve` on a port the system picks or on an IPv6 address, saying where it listens, answering there, turning away a second server on the same data folder and stopping on SIGTERM, even one sent the moment it is up, with or without anyone reading its output and with a client stalled halfway through a request; help and the version; each mistake on the command line named with a non-zero exit; a read key from the environment asked for, and refused when it is too short; a server on a network address that only people's own admin keys open; an alert queued when the server is killed reaching an https address after the next start; a log more than three times the size of the server's memory taken in, opened again and searched for its oldest run; and `send` delivering runs, or saying what to do when the server wants a key, refuses one, is not Vigil or is not there.

## Limits

- The index of every run held is in memory, a few kilobytes a run, so that is what bounds how many one node holds (`--max-traces` caps it). Search looks at a run's name, agent, error, models and findings, not at the text of its steps. There is no clustering.
- New detector limits or prices take as long to save as it takes to read the steps of every older run from the log.
- OTLP over gRPC is tested against a client of this project's own and was tried once by hand with a real OpenTelemetry Collector, not with an SDK. It has no TLS, so a Collector must be told `tls: insecure: true`, and it takes traces only, not metrics or logs.
- The dashboard is open to anyone who can reach it until `VIGIL_READ_KEY` is set. A read key shows the runs of every agent; there is no narrower one. Signing out clears the browser's cookie; to end a sign-in from the server's side, take its key away.
- Admin keys have names but no roles: each of them may change everything. The audit trail covers the Admin page; marking an issue resolved is not in it.
- Alerts go to one address, in one format. They are sent at least once, not exactly once.
- Pruning needs free disk space for the part of the log that stays, until the old segments are replaced.
- The built-in price table covers current Claude models; add others on the Admin page.

## License

MIT
