---
sidebar_position: 1
title: Reference
---

# Reference

The exact surface of switchman as it runs today: every configuration key,
the command line, and every HTTP route. Each page is written from the
source, and each section names the file it comes from.

| Page | Covers |
|---|---|
| [Configuration](./configuration.mdx) | Every key in TOML and as an environment variable: type, default, validation, the layering order, secrets |
| [Command line](./cli.md) | `--config`, `--check-config`, `--version`, `--help`, exit codes, output streams, `RUST_LOG`, signals |
| [HTTP API](./http-api.md) | `POST /v1/chat/completions`, `/healthz`, `/readyz`, `/metrics`: request and response shapes, auth, status codes, error bodies, fail-over as a client sees it |

## Built today, and not yet

switchman is pre-alpha. These pages describe the binary built from `main`:

| Runs today | Specified, not built |
|---|---|
| Layered configuration (defaults, TOML file, `SWITCHMAN_*` variables) | CEL policy over request labels ([ADR-0004](/architecture/adrs/ADR-0004-cel-policy-over-labels-never-content)) |
| `POST /v1/chat/completions`, streamed and not, with fail-over only before commit ([ADR-0002](/architecture/adrs/ADR-0002-fail-over-only-before-commit)) | Classifiers that produce labels ([ADR-0006](/architecture/adrs/ADR-0006-pluggable-classifiers-produce-labels)) |
| `static-priority` and `least-in-flight` routers | `least-latency`, `capability-match` and `cost-aware` routers (named, refused at startup) |
| Per-backend circuit breakers, per-candidate retries, session soft pins ([ADR-0009](/architecture/adrs/ADR-0009-keep-a-session-on-its-backend-with-a-soft-pin)) | Routing on `context_length` (the key is accepted; routing does not read it yet) |
| Bearer token, `Origin` refusal, body limit, in-flight cap, security headers, on HTTP/1.1 and h2c | `GET /v1/models` |
| `/healthz`, `/readyz`, Prometheus `/metrics`, JSON logs, OTLP/JSON span export | Health probes of backends; continuing a client's inbound trace |

The design behind each behaviour is in the [architecture section](/architecture):
the [configuration spec](/architecture/specs/configuration/spec), the
[request-routing spec](/architecture/specs/request-routing/spec), the
[protocol-adapters spec](/architecture/specs/protocol-adapters/spec) and the
[decision-tracing spec](/architecture/specs/decision-tracing/spec). Where a
spec and these pages disagree, these pages describe what the binary does.

## Sources

| Surface | Source |
|---|---|
| Configuration | [`crates/switchman/src/config.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/config.rs), [`docs/switchman.example.toml`](https://github.com/stump-wtf/switchman/blob/main/docs/switchman.example.toml) |
| Command line | [`crates/switchman/src/main.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/main.rs), [`crates/switchman/tests/check_config.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/tests/check_config.rs) |
| Routes and inbound controls | [`crates/switchman/src/server.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/server.rs), [`crates/switchman/src/transport.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/transport.rs) |
| Chat completions | [`crates/switchman/src/adapters/chat.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/adapters/chat.rs), [`crates/switchman/src/adapters/sse.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/adapters/sse.rs), [`crates/switchman/src/proxy.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/proxy.rs), [`crates/switchman/src/upstream.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/upstream.rs) |
