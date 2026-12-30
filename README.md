# switchman

A lightweight LLM router for people running local, open-source models in a
homelab. What LLDAP is to LDAP and PocketID are to Keycloak: one binary and a
small config file, no database, no admin console.

**Status: pre-alpha.** What runs today: layered configuration, a verified
failover state machine, health and readiness endpoints, JSON logs, a
Prometheus scrape, and the inbound controls for every route a protocol
adapter declares: bearer token, the `Origin` rule, the body size limit, the
in-flight cap and security headers, on HTTP/1.1 and HTTP/2 alike. It proxies
`POST /v1/chat/completions` to the configured backends and fails over only
until an attempt commits; after that the backend's bytes pass through as
they came. Policy, classification, session pinning and tracing spans land in
later changes.

## What it will do

- **Route** OpenAI-compatible `/v1/chat` requests across local backends such
  as vLLM, Ollama and llama.cpp, with routing algorithms as plugins.
- **Policy** written in CEL, evaluated over request metadata and classifier
  labels. Policy never reads message content.
- **Classify** requests through a pluggable classifier layer that turns
  content into labels.
- **Trace** every request, classification, policy decision and upstream
  attempt with OpenTelemetry.
- **Fail over** between backends only until the attempt commits: when the
  backend's answer begins, or as soon as a request that must not run twice is
  sent. After that errors pass through.
- **Understand** the one protocol it proxies: the OpenAI-compatible
  `/v1/chat` protocol.

## Configuration

Configuration is layered, each layer overriding the one before it:

1. Built-in defaults.
2. An optional TOML file, given with `--config` or `SWITCHMAN_CONFIG`. A file
   you name explicitly must exist.
3. Environment variables: `SWITCHMAN_LISTEN`, and `SWITCHMAN_<SECTION>__<KEY>`
   for nested settings such as `SWITCHMAN_OTEL__ENDPOINT`.
4. Flags.

Unknown settings are rejected, so a typo fails at startup instead of being
silently ignored. A complete, commented file is in
[`docs/switchman.example.toml`](docs/switchman.example.toml); the sections are:

| Section | Holds |
|---|---|
| `auth` | `token`, the bearer token clients present. A secret |
| `limits` | `request_body_bytes`, `in_flight` |
| `routing` | `router` (`static-priority` or `least-in-flight`), `retries_per_candidate`, `connect_timeout_seconds`, `attempt_timeout_seconds` |
| `breaker` | `failures`, `open_seconds` |
| `session` | `headers`, `ttl_seconds`, `max_entries`, `spill_in_flight` |
| `otel` | `enabled`, `endpoint` (OTLP/JSON, default `http://127.0.0.1:4318`), `span_filter` (which spans are exported) |
| `backends` | One `[[backends]]` table per upstream: `name`, `url`, optional `api_key`, and `models` |

Without `auth.token` the binary serves loopback addresses only: a `listen`
such as `0.0.0.0:9000` without a token is refused at startup with one line
on stderr. `--check-config` still prints such a configuration, because the
rule belongs to the server. Once a token is set, every route an adapter
declares answers `401` without it, before the body is read; a request that
carries an `Origin` header answers `403`, since no origin is allowed by
default; a body over `limits.request_body_bytes` answers `413`; and a request
over `limits.in_flight` answers `503` until a stream in progress ends.

`auth.token` and a backend's `api_key` are secrets. `--check-config` prints
`<set>` for each and never the value, and no log line or error carries one.
Backends are set in the file; `[[backends]]` cannot yet be given from the
environment.

The binary runs with no file at all:

```sh
switchman --check-config
SWITCHMAN_LISTEN=0.0.0.0:8080 switchman --check-config
```

## Running

```sh
switchman                     # serve on 127.0.0.1:8080
SWITCHMAN_LISTEN=0.0.0.0:9000 SWITCHMAN_AUTH__TOKEN=... switchman
```

On the listen address it serves:

| Path | Purpose |
|---|---|
| `/v1/chat/completions` | OpenAI-compatible chat proxy, streaming and not. Failed over between backends until an answer begins. |
| `/healthz` | Liveness: the process is up. |
| `/readyz` | Readiness: it accepts traffic. |
| `/metrics` | Prometheus scrape, text format. Off with `SWITCHMAN_METRICS__ENABLED=false`. |

The specifications do not define `/metrics`; it keeps its existing behaviour
and is served without a token. Everything else is a 404 until an adapter
declares it.

Every response carries `Content-Security-Policy: default-src 'none'`,
`X-Frame-Options: DENY`, `X-Content-Type-Options: nosniff` and
`Referrer-Policy: no-referrer`. Both HTTP/1.1 and HTTP/2 (prior knowledge)
are accepted on the same port. The process stops cleanly on SIGINT or SIGTERM and
finishes requests already in flight.

### Container

A multi-stage `Dockerfile` builds one static musl binary and puts it in a
`scratch` image with only the CA bundle, running as an unprivileged user.
It supports `linux/amd64` only. `make image` builds for that platform on
any host. On an arm64 machine the build runs under emulation and is slow,
and the server may not start there: under Docker Desktop's QEMU emulation
it panics reading the auxiliary vector for the process metrics.
`--check-config` does run.

```sh
make image            # switchman:dev
docker run --rm -p 8080:8080 -e SWITCHMAN_AUTH__TOKEN=secret switchman:dev
```

The image listens on `0.0.0.0:8080`, and the server refuses a non-loopback bind
without `auth.token`, so the container exits at startup unless a token is
given. Pass one with `-e SWITCHMAN_AUTH__TOKEN=...`, as above.

The image has no shell, so it defines no Docker `HEALTHCHECK`; probe
`/healthz` over HTTP from your orchestrator.

CI builds the image on every pull request, and publishes it from `main` once
lint, test and the secret scan pass. The image is public, so pulling it needs
no login:

```sh
docker run --rm -p 8080:8080 -e SWITCHMAN_AUTH__TOKEN=secret \
  gitea.stump.rocks/stump.wtf/switchman:latest
```

| Tag | Moves |
|---|---|
| `latest` | Every push to `main`. |
| `sha-<commit>` | Never; the short hash of the commit it was built from. |

Both tags are `linux/amd64` only, matching the deploy target. Before publishing, CI scans
the image with Trivy and fails on a fixable CRITICAL or HIGH finding.

### Logs

One JSON object per line on stdout, nothing else written there, so it drops
straight into Loki, Vector or anything else that reads JSON. The level is
`log.level` (`SWITCHMAN_LOG__LEVEL`), default `info`. `RUST_LOG` overrides it
and takes per-crate directives, such as `RUST_LOG=info,tokio=warn`. Startup
configuration errors print to stderr as plain text, since logging is not up
yet.

### Traces

Spans go to `{otel.endpoint}/v1/traces` as OTLP/JSON when `otel.enabled` is
true. Which spans are exported is `otel.span_filter`
(`SWITCHMAN_OTEL__SPAN_FILTER`), in the same directive syntax as `RUST_LOG`.
The default is `switchman=info`: switchman's own spans at `INFO` and above,
and none from hyper, h2 or tokio, which open a `TRACE` span for nearly
everything they do. A bare level such as `trace` exports every span. The
setting replaces the default and does not add to it: `hyper=trace` alone
exports hyper's spans and none of switchman's, so write
`switchman=info,hyper=trace` to have both.

The two filters are independent. `log.level` and `RUST_LOG` decide what goes
to stdout and nothing else; `otel.span_filter` decides what is exported and
nothing else. Setting `log.level = "warn"` or `RUST_LOG=warn` quiets the
logs and leaves the traces as they were. An invalid `otel.span_filter` fails
at startup and under `--check-config`, naming the key.

```json
{"timestamp":"2026-12-25T18:00:00.123456Z","level":"INFO","message":"request","method":"GET","path":"/metrics","status":"200","duration_ms":0.31,"target":"switchman::server","line_number":65}
```

The request `path` is the route pattern, never the URL, so logs and metrics
cannot be filled with unbounded paths.

### Metrics

| Metric | Kind | Labels | Meaning |
|---|---|---|---|
| `switchman_build_info` | gauge | `version` | Always 1; carries the version. |
| `switchman_uptime_seconds` | gauge | | Time since start. |
| `switchman_http_requests_total` | counter | `method`, `path`, `status` | Requests handled. |
| `switchman_http_request_duration_seconds` | histogram | `method`, `path` | Request latency, buckets from 1 ms to 120 s. |
| `process_*` | mixed | | CPU, memory, open file descriptors and threads. |

Routing, policy and upstream metrics arrive with the proxy. Prometheus
scrape config:

```yaml
scrape_configs:
  - job_name: switchman
    static_configs:
      - targets: ["switchman:8080"]
```

## Layout

| Crate | Role |
|---|---|
| `switchman-core` | The decision core: pure, synchronous, no I/O. Written to be proved with Verus. |
| `switchman` | The binary: CLI, configuration, logging, metrics and the async listener, and later the server that adapts to the core. |

## Development

Requires Rust 1.96 or newer.

```sh
make check   # lint and test
make lint    # cargo fmt --check and clippy with warnings denied
make test    # cargo test
make verify  # Verus proofs of the failover state machine (see the Makefile)
make image   # local container image
```

The core makes no log or metric calls of its own. The shell that will drive it logs and counts, one event per transition of the failover machine.

CI runs the same targets in a pinned `rust:1.96` image, plus a gitleaks scan,
and builds, scans and (from `main`) publishes the container image.
The Verus job is advisory until branch protection requires it.

The decision core is verified with [Verus](https://github.com/verus-lang/verus).
Proved, for any sequence of events: `start` and `step` are total (no panic);
once a request commits to a backend it stays on it, and the outcome names that
same backend; a request only ever commits to the candidate it is attempting; an
attempt always points at a real candidate; the number of attempts is bounded by
candidates times (retries plus one); skipping a candidate moves on to the next
one with its full retry budget, counts as no attempt, and is refused once the
request has committed or finished; no event leaves a finished request. Not
proved: anything outside `switchman-core`, including the shell that feeds
events to the machine. In particular the shell must report a skip only instead
of an attempt, never during one.

## License

MIT
