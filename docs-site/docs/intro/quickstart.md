---
sidebar_position: 2
title: Quickstart
description: Build switchman, point it at a local model server and send a first chat request.
---

# Quickstart

Build the binary, give it one backend, and send a chat request through it.
This takes about ten minutes, most of it the first `cargo build`.

## What you need

- **Rust 1.96 or newer.** The workspace uses edition 2024 and pins
  `rust-version = "1.96"`. Install it with [rustup](https://rustup.rs).
- **git**, and optionally **make**.
- **An OpenAI-compatible model server** on your network: Ollama, vLLM or
  llama.cpp's `llama-server`. Any server that answers
  `POST /v1/chat/completions` works.
- **curl** for the first request.

switchman runs on Linux and macOS. It handles shutdown signals with Unix APIs
and does not build for Windows.

## 1. Build it

```sh
git clone https://github.com/stump-wtf/switchman
cd switchman
cargo build --release --locked -p switchman
```

The binary is `target/release/switchman`. `make build` runs
`cargo build --workspace --locked`, a debug build at `target/debug/switchman`,
if you prefer that.

Check that it starts and see every setting it would run with:

```sh
./target/release/switchman --check-config
```

With no file and no environment it prints the built-in defaults as TOML and
exits `0`:

```toml
listen = "127.0.0.1:8080"
backends = []

[auth]

[limits]
request_body_bytes = 8388608
in_flight = 256

[routing]
router = "static-priority"
retries_per_candidate = 0
connect_timeout_seconds = 5
attempt_timeout_seconds = 600

[breaker]
failures = 3
open_seconds = 30

[session]
headers = ["x-session-id"]
ttl_seconds = 3600
max_entries = 10000
spill_in_flight = 4

[otel]
enabled = true
endpoint = "http://127.0.0.1:4318"
span_filter = "switchman=info"

[log]
level = "info"

[metrics]
enabled = true
path = "/metrics"
```

An invalid configuration exits `1` and prints `switchman: invalid configuration`
and the reason on stderr, naming the key at fault.

## 2. Describe your backend

Create `switchman.toml` with one `[[backends]]` table per model server. Each
backend needs a unique `name`, an `http` or `https` base `url`, and at least
one model.

```toml
[[backends]]
name = "ollama"
url = "http://127.0.0.1:11434/v1"
models = [{ name = "llama3.2" }]
```

A model has up to three fields:

| Field | Required | Meaning |
|---|---|---|
| `name` | yes | The model name clients send in the request's `model` field. |
| `upstream` | no | The name the backend knows the model by. switchman rewrites `model` to it before sending. Defaults to `name`. |
| `context_length` | no | The model's context window in tokens. Accepted and recorded; no routing decision uses it yet. |

`upstream` lets clients use one stable name while each backend uses its own:

```toml
models = [{ name = "qwen3", upstream = "qwen3:8b" }]
```

### Base URLs for common servers

switchman appends the chat path to `url`. A base that ends in `/v1` gets
`/chat/completions`; any other base gets `/v1/chat/completions`. So
`http://127.0.0.1:11434/v1` and `http://127.0.0.1:11434` both reach
`http://127.0.0.1:11434/v1/chat/completions`.

| Server | Default listen | `url` to configure | Model name it expects |
|---|---|---|---|
| Ollama | port `11434` | `http://127.0.0.1:11434/v1` | An installed model tag, as `ollama list` shows it, such as `llama3.2` or `qwen3:8b`. |
| vLLM (`vllm serve`) | port `8000` | `http://127.0.0.1:8000/v1` | The served model name: the model path given to `vllm serve`, or `--served-model-name`. |
| llama.cpp (`llama-server`) | port `8080` | `http://127.0.0.1:8081/v1` | The model it was started with; see the server's `GET /v1/models`. |

`llama-server` and switchman both default to port `8080`. Start
`llama-server --port 8081` (or move switchman with `listen`) so they do not
collide.

### Two backends, one model

Failover needs more than one backend serving the same model. Table order is
the static priority order:

```toml
[[backends]]
name = "gpu-0"
url = "http://127.0.0.1:8000/v1"
models = [{ name = "qwen3", upstream = "Qwen/Qwen3-8B" }]

[[backends]]
name = "laptop"
url = "http://127.0.0.1:11434/v1"
models = [{ name = "qwen3", upstream = "qwen3:8b" }]
```

If a backend needs its own key, add `api_key = "..."`. switchman sends it as
`Authorization: Bearer <api_key>` to that backend in place of anything the
client sent. Without an `api_key`, no `Authorization` header reaches the
backend at all.

Check the file before you run it:

```sh
./target/release/switchman --config switchman.toml --check-config
```

## 3. Run it

```sh
SWITCHMAN_OTEL__ENABLED=false ./target/release/switchman --config switchman.toml
```

Trace export is on by default and posts to `http://127.0.0.1:4318`. With no
OpenTelemetry collector there, failed exports log a warning (at most one
every 30 seconds), so the command above turns it off. Leave it on once you have a collector; see
[Concepts](./concepts.md#tracing).

The config path can also come from the environment:
`SWITCHMAN_CONFIG=switchman.toml ./target/release/switchman`.

switchman logs one JSON object per line on stdout. The first says where it
listens:

```json
{"timestamp":"2027-01-02T04:03:40.288562Z","level":"INFO","message":"listening","listen":"127.0.0.1:8080","target":"switchman","line_number":162}
```

In another terminal, check that it is up:

```sh
curl http://127.0.0.1:8080/healthz    # ok
curl http://127.0.0.1:8080/readyz     # ready
```

Stop it with Ctrl-C or `SIGTERM`. It stops accepting connections and gives
requests in progress up to 8 seconds to finish.

## 4. Send a chat request

A request that is not streamed returns the backend's JSON body unchanged,
except that `model` in the request was rewritten to the backend's `upstream`
name:

```sh
curl http://127.0.0.1:8080/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{
    "model": "llama3.2",
    "messages": [{"role": "user", "content": "Say hello in five words."}]
  }'
```

For a streamed answer, set `"stream": true` and tell curl not to buffer with
`-N`. The backend's server-sent events arrive as the backend wrote them, ending
with `data: [DONE]`:

```sh
curl -N http://127.0.0.1:8080/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{
    "model": "llama3.2",
    "stream": true,
    "messages": [{"role": "user", "content": "Count to five."}]
  }'
```

```text
data: {"id":"...","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"role":"assistant"}}]}

data: {"id":"...","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"One"}}]}

...

data: [DONE]
```

Any OpenAI-compatible client library works the same way: set its base URL to
`http://127.0.0.1:8080/v1`.

### When it goes wrong

Errors that switchman writes itself use OpenAI's error shape, with a stable
`code`:

```sh
curl http://127.0.0.1:8080/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{"model": "no-such-model", "messages": []}'
```

```json
{"error":{"code":"model_not_found","message":"no configured backend serves the model `no-such-model`","param":null,"type":"not_found_error"}}
```

| Status | `code` | Cause |
|---|---|---|
| `400` | `malformed_body` | The body is not a JSON chat completion request. |
| `400` | `missing_model` | The body has no `model`. |
| `400` | `duplicate_key` | A top-level `model`, `stream`, `messages` or `tools` key appears twice. |
| `404` | `model_not_found` | No configured backend lists the model. No backend was contacted. |
| `502` | `candidates_exhausted` | Every candidate failed before any content reached the client. The message names each backend and why, for example `gpu-0: connect failed; laptop: status 503`. |
| `503` | `no_eligible_backend` | Backends serve the model, but none could take the request (their breakers are open). |

A `400`, `413` or `422` from the backend itself is not switchman's error: it
reaches the client unchanged, and switchman does not try another backend,
because the same request would fail everywhere.

## 5. Serve beyond loopback

Without a token, switchman only serves a loopback address. Bind anything else
and it refuses at startup, exit code `1`:

```text
$ SWITCHMAN_LISTEN=0.0.0.0:8080 ./target/release/switchman --config switchman.toml
switchman: refusing to serve: listen `0.0.0.0:8080` is not a loopback address and no auth.token is set; set auth.token or bind a loopback address
```

Set a token, preferably from the environment so it stays out of the file:

```sh
export SWITCHMAN_AUTH__TOKEN="$(openssl rand -hex 32)"
SWITCHMAN_LISTEN=0.0.0.0:8080 SWITCHMAN_OTEL__ENABLED=false \
  ./target/release/switchman --config switchman.toml
```

Clients now send it as a bearer token:

```sh
curl http://switchman-host:8080/v1/chat/completions \
  -H "Authorization: Bearer $SWITCHMAN_AUTH__TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"model": "llama3.2", "messages": [{"role": "user", "content": "hi"}]}'
```

Replace `switchman-host` with the machine's name or address. With a token set:

- A request without it, or with the wrong one, gets `401` with
  `WWW-Authenticate: Bearer`, before the body is read.
- A request carrying an `Origin` header gets `403 origin_not_allowed`, token or
  not. Browsers send `Origin`; switchman refuses web pages by design.
- `/healthz`, `/readyz` and `/metrics` stay open, so probes and Prometheus
  need no token.

An empty token (`SWITCHMAN_AUTH__TOKEN=`) counts as no token. `--check-config`
prints a set token as `"<set>"`, never its value.

## 6. Run it in a container

The repository's `Dockerfile` builds one static binary into a `scratch` image
that runs as an unprivileged user and listens on `0.0.0.0:8080`. Build it
locally:

```sh
make image      # docker build --platform linux/amd64 -t switchman:dev .
```

The image is `linux/amd64` only. On an arm64 machine the build runs under
emulation and is slow, and the server may fail to start under Docker Desktop's
emulation; `--check-config` still runs there.

Because the image binds a non-loopback address, it needs a token. Mount your
config and pass the token:

```sh
docker run --rm -p 8080:8080 \
  -e SWITCHMAN_AUTH__TOKEN="$SWITCHMAN_AUTH__TOKEN" \
  -e SWITCHMAN_OTEL__ENABLED=false \
  -v "$PWD/switchman.toml:/etc/switchman/switchman.toml:ro" \
  switchman:dev --config /etc/switchman/switchman.toml
```

Inside a container, `127.0.0.1` is the container itself. Point each backend
`url` at an address the container can reach, such as the host's LAN address,
or `host.docker.internal` under Docker Desktop.

The image has no shell and no `HEALTHCHECK`; probe `/healthz` over HTTP from
your orchestrator.

## Next

- [Concepts](./concepts.md) explains candidates, attempts, commit and pins.
- [Reference](../reference/index.md) lists every key and route.
- [Operations](../ops/index.md) covers deployment, metrics and traces.
- The complete example configuration is
  [`docs/switchman.example.toml`](https://github.com/stump-wtf/switchman/blob/main/docs/switchman.example.toml).
