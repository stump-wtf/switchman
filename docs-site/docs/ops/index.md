---
sidebar_position: 1
title: Operations
---

# Operations

switchman is one static binary with no database and no state on disk. You run
it as a container (or a plain process), hand it a TOML file and a token, probe
`/healthz`, scrape `/metrics`, and point its OTLP/JSON exporter at a
collector. This section covers each of those, then how to upgrade it and how
to find the cause of a symptom.

switchman is pre-alpha: it has no releases and no compatibility promise yet.
Everything here describes the code on `main` at
[github.com/stump-wtf/switchman](https://github.com/stump-wtf/switchman).

| Page | What it answers |
|---|---|
| [Deployment](./deployment.md) | Building the image, running it with a token and a config file, Compose, the amd64-only caveat |
| [Health checks](./health-checks.md) | `/healthz` versus `/readyz`, probing from an orchestrator, graceful shutdown and drain |
| [Observability](./observability.md) | JSON logs and their fields, Prometheus metrics, OTLP/JSON traces and their filters |
| [Upgrading](./upgrading.md) | Applying config changes, `--check-config` in CI, strict keys, pinning a build |
| [Data and backups](./data-and-backups.md) | What state exists, what to back up, what a restart resets |
| [Troubleshooting](./troubleshooting.md) | Symptom by symptom: startup refusals, `401`, `403`, `413`, `503`, `502`, cut streams, missing traces |
| [Architecture](./architecture/index.md) | The pure decision core, the async shell, and how the Verus proofs are checked |

## What a running switchman looks like

```mermaid
flowchart LR
  client[OpenAI-compatible client] -->|POST /v1/chat/completions| sw[switchman :8080]
  orch[Orchestrator] -->|GET /healthz, /readyz| sw
  prom[Prometheus] -->|GET /metrics| sw
  sw -->|attempts, fail over before commit| b1[Backend: vLLM]
  sw --> b2[Backend: Ollama / llama.cpp]
  sw -->|OTLP/JSON POST /v1/traces| otel[OTel collector]
  sw -->|JSON lines on stdout| logs[Log shipper]
```

One listener serves everything: the chat proxy, the health endpoints and the
metrics scrape share the address in `listen`, over HTTP/1.1 and HTTP/2 with
prior knowledge (h2c). There is no separate admin port.

## The settings that matter in production

| Setting | Environment variable | Default | Why it matters |
|---|---|---|---|
| `listen` | `SWITCHMAN_LISTEN` | `127.0.0.1:8080` (the image sets `0.0.0.0:8080`) | Any non-loopback address requires `auth.token` |
| `auth.token` | `SWITCHMAN_AUTH__TOKEN` | unset | Bearer token every chat request must present |
| `limits.in_flight` | `SWITCHMAN_LIMITS__IN_FLIGHT` | `256` | Requests over it get `503 overloaded` |
| `limits.request_body_bytes` | `SWITCHMAN_LIMITS__REQUEST_BODY_BYTES` | `8388608` (8 MiB) | Bodies over it get `413` |
| `log.level` | `SWITCHMAN_LOG__LEVEL` | `info` | Overridden by `RUST_LOG` when that is set |
| `metrics.enabled` | `SWITCHMAN_METRICS__ENABLED` | `true` | Serves `metrics.path` (`/metrics`) |
| `otel.enabled` | `SWITCHMAN_OTEL__ENABLED` | `true` | Exports spans to `otel.endpoint` |
| `otel.endpoint` | `SWITCHMAN_OTEL__ENDPOINT` | `http://127.0.0.1:4318` | Spans go to `{endpoint}/v1/traces` |

Every key, its type and its validation is in the [Reference](../reference/index.md).
Defaults above are read from
[`config.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/config.rs).
