---
sidebar_position: 4
title: Observability
---

# Observability

switchman writes one JSON object per line to stdout, serves a Prometheus
scrape on its main listener, and exports OpenTelemetry spans as OTLP/JSON
over HTTP. Logs and spans are filtered independently: quieting one never
switches off the other.

The code is in
[`observability.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/observability.rs),
[`tracing.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/tracing.rs),
[`server.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/server.rs)
and
[`proxy.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/proxy.rs).

## Logs

Every line on stdout is a JSON object. Nothing else is written to stdout,
and every level goes there, so a log shipper (Loki, Vector, Fluent Bit,
`docker logs`) can parse the stream as-is. The event's fields are flattened
into the top-level object, so `jq .status` reaches them directly.

```json
{"timestamp":"2026-12-25T18:00:00.123456Z","level":"INFO","message":"request","method":"GET","path":"/metrics","status":"200","duration_ms":0.31,"target":"switchman::server","line_number":82}
```

| Field | On | Meaning |
|---|---|---|
| `timestamp` | every line | RFC 3339, UTC |
| `level` | every line | `ERROR`, `WARN`, `INFO`, `DEBUG` or `TRACE` |
| `message` | every line | The event, such as `request` or `listening` |
| `target` | every line | The Rust module that logged it, such as `switchman::server` |
| `line_number` | every line | Source line of the event |
| *event fields* | per event | See the table below |

Errors that happen before logging starts (an invalid configuration, the
non-loopback refusal, a span exporter that cannot be built) go to **stderr**
as plain text, prefixed `switchman:`.

### Log lines worth knowing

| `message` | Level | Fields | When |
|---|---|---|---|
| `listening` | INFO | `listen` | The listener is bound; the address is the real one, so a `:0` port shows what was picked |
| `request` | INFO | `method`, `path`, `status`, `duration_ms` | Every request on every route, after the response head is ready |
| `proxied request` | INFO | `outcome` (`committed`), `winner`, `attempts` | A chat request committed to a backend |
| `proxied request ended without a backend` | INFO | `outcome` (`exhausted` or `rejected`), `code` | A chat request got switchman's own error, such as `candidates_exhausted` |
| `routed` | DEBUG | `candidates`, `pin` | The ordered candidate list and the session pin outcome |
| `attempt failed` | DEBUG | `backend`, `attempt`, `reason` | One attempt failed before commit |
| `stream broke after commit` | DEBUG | `reason` | The backend's stream ended with an error after commit |
| `failed to export trace batch: otlp endpoint unreachable or rejecting` | WARN | `error`, `endpoint`, `batch_size` | At most once every 30 seconds while the collector is failing |
| `connections still open at the drain deadline` | WARN | | Shutdown gave up waiting for open connections |
| `accept failed` | WARN | `error` | Usually out of file descriptors |
| `shutting down` | INFO | `signal` | SIGINT or SIGTERM arrived |

`path` is always the route pattern, never the URL: an unmatched request logs
`unmatched`, so a scanner probing random URLs cannot create unbounded
values. `method` is one of the nine standard methods or `other`. No log line
contains a token, a backend `api_key`, message content or a configured URL
with its credentials: the trace endpoint is logged as scheme and host only.

### Log level: `log.level` and `RUST_LOG`

| Source | Syntax | Precedence |
|---|---|---|
| `log.level` / `SWITCHMAN_LOG__LEVEL` | One of `error`, `warn`, `info`, `debug`, `trace` | Used when `RUST_LOG` is unset or does not parse |
| `RUST_LOG` | `tracing` directives, such as `info,switchman=debug,hyper=warn` | Wins when it is set and parses |

`RUST_LOG` is not a config key, is not shown by `--check-config`, and is read
only by the log layer. An invalid `log.level` fails at startup; an
unparseable `RUST_LOG` is silently ignored in favour of `log.level`. To see
per-attempt failures, raise switchman's own logs alone:

```sh
docker run ... -e RUST_LOG=info,switchman=debug switchman:dev
```

## Metrics

With `metrics.enabled = true` (the default), `GET /metrics` serves the
Prometheus text format (`text/plain; version=0.0.4`) on the main listener,
without a token. Set `metrics.path` to move it; set
`SWITCHMAN_METRICS__ENABLED=false` to turn the endpoint and the recorder off.

switchman records its metrics as `switchman.*`; the exporter turns dots into
underscores, so they scrape as `switchman_*`.

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `switchman_build_info` | gauge | `version` | Always `1`; `version` is the crate version |
| `switchman_uptime_seconds` | gauge | | Seconds since start, refreshed every 15 seconds |
| `switchman_http_requests_total` | counter | `method`, `path`, `status` | Requests handled on every route |
| `switchman_http_request_duration_seconds` | histogram | `method`, `path` | Time to the response head (not to the end of a stream); buckets from 1 ms to 120 s |
| `switchman_proxy_requests` | counter | `outcome` | Chat requests by how they ended: `committed`, `exhausted` (switchman's own error after routing) or `rejected` (the body could not be rewritten) |
| `switchman_proxy_attempts` | counter | `backend`, `result` | Attempts per backend, `result` is `committed` or `failed` |
| `switchman_session_pins_total` | counter | `outcome` | Session pin outcome per routed chat request: `new`, `kept`, `spilled` or `unavailable` |
| `process_*` | mixed | | CPU, memory, open file descriptors and threads of the process |

The histogram buckets are 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25,
0.5, 1, 2.5, 5, 10, 30, 60 and 120 seconds.

Requests refused by the inbound controls (`401`, `403`, `413`, `503
overloaded`) and malformed bodies (`400`) appear in
`switchman_http_requests_total` under their status, but not in the
`switchman_proxy_*` counters: they never reached routing.

Labels are bounded by design. `path` is the route pattern or `unmatched`,
`method` falls back to `other`, `backend` is a configured name, and no metric
is labelled by session, model or client.

### Scrape config

```yaml
scrape_configs:
  - job_name: switchman
    static_configs:
      - targets: ["switchman:8080"]
```

Useful queries:

```promql
# Share of chat requests that ended in switchman's own error
sum(rate(switchman_proxy_requests{outcome!="committed"}[5m]))
  / sum(rate(switchman_proxy_requests[5m]))

# Failed attempts per backend: the input to its circuit breaker
sum by (backend) (rate(switchman_proxy_attempts{result="failed"}[5m]))

# p95 time to the response head on the chat route
histogram_quantile(0.95, sum by (le) (rate(
  switchman_http_request_duration_seconds_bucket{path="/v1/chat/completions"}[5m])))
```

## Traces

With `otel.enabled = true` (the default) switchman exports spans as
**OTLP/JSON over HTTP** to `{otel.endpoint}/v1/traces`. It speaks no other
format: no gRPC, no protobuf. Every span carries the resource attribute
`service.name = switchman`.

| Setting | Env | Default |
|---|---|---|
| `otel.enabled` | `SWITCHMAN_OTEL__ENABLED` | `true` |
| `otel.endpoint` | `SWITCHMAN_OTEL__ENDPOINT` | `http://127.0.0.1:4318` |
| `otel.span_filter` | `SWITCHMAN_OTEL__SPAN_FILTER` | `switchman=info` |

Export runs on its own worker thread, off the request path:

- Spans are batched and sent every 500 ms.
- One export may take 2 seconds. There are no retries: a batch the collector
  does not take is dropped, and the next batch carries on.
- A failing collector produces the `failed to export trace batch` warning at
  most once every 30 seconds. Requests are never failed or slowed by it.
- At shutdown, in-flight spans are flushed for up to 3 seconds.
- With `otel.enabled = false`, nothing is built: no worker thread, no traffic
  to the endpoint.

To send headers with every export, such as the bearer token a receiver
asks for, set the standard `OTEL_EXPORTER_OTLP_HEADERS` (or
`OTEL_EXPORTER_OTLP_TRACES_HEADERS`) variable: a comma-separated list of
`name=value` pairs. It is read by the OTLP library, not by switchman's
configuration, so `--check-config` neither shows nor validates it:

```sh
OTEL_EXPORTER_OTLP_HEADERS="Authorization=Bearer <writer-token>"
```

Any OpenTelemetry Collector with the OTLP HTTP receiver on port 4318 accepts
it:

```yaml title="otel-collector.yaml"
receivers:
  otlp:
    protocols:
      http:
        endpoint: 0.0.0.0:4318
exporters:
  debug: {}
service:
  pipelines:
    traces:
      receivers: [otlp]
      exporters: [debug]
```

[Lattice](https://github.com/stump-wtf/lattice) reads these traces to judge
runs. switchman records what it decided and never sets
`lattice.eval.task_outcome`; judging is Lattice's job
([ADR-0007](/architecture/adrs/ADR-0007-trace-every-decision-with-opentelemetry)).

### The spans

Each chat request starts a new trace. Health, readiness and metrics requests
make no spans.

```mermaid
flowchart TD
  r["request (named chat {model})"] --> rt[routing]
  r --> a1["attempt 1"]
  r --> a2["attempt 2 (after a failover)"]
```

| Span | Attributes |
|---|---|
| `request` | `gen_ai.operation.name` (`chat`), `gen_ai.request.model`, `gen_ai.request.stream` (streaming requests only), `gen_ai.request.max_tokens`, `switchman.message.count`, `switchman.message.roles`, `switchman.prompt.tokens`, `switchman.tool.names`, `switchman.session.id` (a hash of the session header, never its value), `switchman.session.pin`, `switchman.candidate.skips`, `switchman.winner`, `gen_ai.response.time_to_first_chunk`, `switchman.policy.result` (always `allow` today) |
| `routing` | `switchman.candidates` (ordered backend names), `switchman.candidate.rejections` (JSON list of backend and reason) |
| `attempt` | `switchman.attempt.number`, `switchman.backend`, `switchman.attempt.time_to_first_chunk`, `gen_ai.provider.name` (`openai`), `gen_ai.request.model` (the name sent upstream), `server.address`, `server.port`, `switchman.committed`, `switchman.commit.cause` (`content`, `answer` or `sending`), `error.type`, `http.response.status_code`, `switchman.upstream.trace_id`, `gen_ai.response.model`, `gen_ai.response.id`, `gen_ai.response.finish_reasons`, `gen_ai.usage.input_tokens`, `gen_ai.usage.output_tokens` |

The `request` span's display name is `chat {model}`, such as `chat qwen`. It
ends when the response body ends, so a streamed answer is covered to its last
byte. Usage and finish reasons come from the backend's own frames and are
recorded only when the backend reported them. No attribute holds message
content, a credential or a raw session value.

Every upstream attempt carries a W3C `traceparent` header for its `attempt`
span, so a backend that traces can join the trace. switchman does **not**
read an inbound `traceparent` today: a client's trace context is not
continued.

### `otel.span_filter` is independent of the log level

The log layer and the span layer each carry their own filter:

| Decides | Set by | Does not affect |
|---|---|---|
| What goes to stdout | `log.level`, `RUST_LOG` | Span export |
| Which spans are exported | `otel.span_filter` | Logs |

So `RUST_LOG=warn` or `log.level = "warn"` quiets the logs and leaves the
traces as they were, and the default `switchman=info` exports switchman's own
spans while dropping the `TRACE` spans hyper, h2 and tokio open for nearly
everything.

`otel.span_filter` uses `RUST_LOG` directive syntax and **replaces** the
default. `hyper=trace` alone exports hyper's spans and none of switchman's;
write `switchman=info,hyper=trace` for both. A bare level such as `trace`
exports every span. An empty or unparseable filter fails at startup and
under `--check-config`, naming `otel.span_filter`.

## Not built yet

These appear in the ADRs and specifications but not in the running code.
Check the [specifications](/architecture) for their design.

| Item | State today |
|---|---|
| Policy (CEL) | Not built. `switchman.policy.result` is always `allow`, and the `policy` rejection reason is never produced |
| Classifiers | Not built; no classifier labels on spans |
| Continuing the client's trace | Inbound `traceparent` is not read |
| `switchman.auth.identity` | Omitted: a bearer token proves possession, not an identity |
| Routing, upstream and breaker metrics beyond the three `switchman_proxy_*`/`switchman_session_*` counters | Not recorded; read breaker skips from the `switchman.candidate.skips` and `switchman.candidate.rejections` span attributes |
| Logs over OTLP | Logs go to stdout only |
