---
sidebar_position: 7
title: Troubleshooting
---

# Troubleshooting

Find the symptom, then the cause. Most answers are in switchman's own error
body: every error it writes on the chat route is OpenAI-shaped JSON with a
`code` and a `message` that names each backend and why it was not used.

```json
{"error":{"message":"every candidate failed before any content reached the client: gpu-0: connect failed; gpu-1: status 503","type":"server_error","param":null,"code":"candidates_exhausted"}}
```

For anything the body does not explain, raise switchman's own log level to
see each attempt: `RUST_LOG=info,switchman=debug` adds the `routed`,
`attempt failed` and `stream broke after commit` lines (see
[Observability](./observability.md#logs)).

## Quick reference

| Status | `code` | Written by | Jump to |
|---|---|---|---|
| exits at start | | switchman | [Exits at startup](#exits-at-startup-refusing-to-serve) |
| `400` | `malformed_body`, `missing_model`, `duplicate_key`, `bad_request` | switchman | [400](#400-bad-request) |
| `401` | `unauthorized` | switchman | [401](#401-unauthorized) |
| `403` | `origin_not_allowed` | switchman | [403](#403-origin_not_allowed) |
| `404` | `model_not_found` | switchman | [404](#404-model_not_found) |
| `413` | `request_too_large` | switchman | [413](#413-request_too_large) |
| `503` | `overloaded` | switchman | [503 overloaded](#503-overloaded) |
| `503` | `no_eligible_backend` | switchman | [503 no eligible backend](#503-no_eligible_backend) |
| `502` | `candidates_exhausted` | switchman | [502](#502-candidates_exhausted) |
| `504` | | not switchman | [504](#504-gateway-timeout) |
| `400`, `413`, `422` in the backend's own format | | the backend | [Backend errors passed through](#backend-errors-passed-through) |

## Exits at startup: refusing to serve

```text
switchman: refusing to serve: listen `0.0.0.0:8080` is not a loopback address and no auth.token is set; set auth.token or bind a loopback address
```

`listen` is not a loopback address and no token is configured. The
container image always listens on `0.0.0.0:8080`, so it always needs one.

- Set `SWITCHMAN_AUTH__TOKEN`. An empty value (`SWITCHMAN_AUTH__TOKEN=` in an
  env file, or `token = ""`) counts as no token.
- Or bind a loopback address (`127.0.0.1:8080`, `[::1]:8080`,
  `localhost:8080`) for a workstation-only setup.

`--check-config` does not apply this rule, so a configuration can pass it
and still be refused here.

## Exits at startup: invalid configuration

```text
switchman: invalid configuration
<reason naming the key>
```

The configuration parsed but a value is wrong, or a key is unknown. The
process exits `1` before it listens.

| Reason mentions | Cause | Fix |
|---|---|---|
| an unknown field | A misspelled or removed key in the file, or a stray `SWITCHMAN_*` variable. Every section refuses unknown keys | Fix the spelling; remove old `SWITCHMAN_*` variables |
| the config file path | `--config` or `SWITCHMAN_CONFIG` names a file that does not exist or cannot be read. In the container, check the mount path and that user `65532` can read it | Fix the path or the file mode |
| `log.level` | Not one of `error`, `warn`, `info`, `debug`, `trace` | Use one of those; per-crate directives go in `RUST_LOG` |
| `otel.span_filter` | Empty, or not `RUST_LOG` directive syntax | Use a directive such as `switchman=info` |
| `metrics.path` | Does not start with `/`, has characters other than letters, digits, `/`, `-`, `_`, `.`, or is `/healthz` or `/readyz` | Pick another path |
| `must be at least 1` | A zero for a limit, timeout, breaker or session setting | Use a positive number |
| `routing.router` | Unknown, or one of the specified but unbuilt routers `least-latency`, `capability-match`, `cost-aware` | Use `static-priority` or `least-in-flight` |
| `session.headers` | An empty list | Name at least one header |
| `backends[<name>]` | That backend's name is duplicated, its `url` is not `http://` or `https://` with a host (userinfo in the URL is refused), it lists no models, or its `api_key` cannot be sent as a header value | Fix that backend |
| `backends: name is required` | A backend with an empty name | Name it |

Run `switchman --check-config` with the same file and environment to test a
fix without starting the server; see [Upgrading](./upgrading.md#validate-with---check-config).

## 400 bad request

Written by switchman before any backend is contacted:

| `code` | Cause |
|---|---|
| `malformed_body` | The body is not a JSON object shaped like a chat completion request |
| `missing_model` | The request has no `model` |
| `duplicate_key` | A top-level key appears twice; `param` names it |
| `bad_request` | The body could not be read, or could not be rewritten for the backend |

Fix the client's request. These are not retried or failed over.

## 401 unauthorized

`missing or invalid bearer token`, with a `WWW-Authenticate: Bearer` header.
A token is configured and the request did not present it.

- The client must send `Authorization: Bearer <token>`: the scheme, exactly
  one space, then the token. The scheme is case-insensitive; the token is
  compared exactly.
- A token read from a file often carries a trailing newline. Strip it before
  putting it in `SWITCHMAN_AUTH__TOKEN` or the client's config.
- `/healthz`, `/readyz` and `/metrics` never answer `401`; if they do, the
  `401` came from a proxy in front of switchman.

The check runs before the body is read, so a `401` says nothing about the
request body.

## 403 origin_not_allowed

`requests from a web page are refused`. The request carried an `Origin`
header. switchman refuses every request with an `Origin` on the chat route,
whatever its value, so a web page cannot use a browser to post to a proxy on
your network. There is no setting to allow an origin today.

Call switchman from a server-side client instead: a chat UI's backend, a CLI,
an agent. A browser extension or a single-page app that calls the API
directly from the browser is refused by design.

## 404 model_not_found

`no configured backend serves the model <name>`. No backend lists the
requested `model` in its `models`. Names are matched exactly against
`models[].name`, the name clients use; `upstream` is only what is sent to the
backend. With no `[[backends]]` configured at all, every request gets this.

A `404` with body `not found` (plain text, not JSON) means the path itself
is wrong: switchman serves only `/v1/chat/completions`, `/healthz`,
`/readyz` and the metrics path.

## 413 request_too_large

`request body exceeds the limit`. The body is larger than
`limits.request_body_bytes`, default 8 MiB. Long conversations with images
or large tool outputs reach it. Raise it:

```sh
SWITCHMAN_LIMITS__REQUEST_BODY_BYTES=33554432   # 32 MiB
```

A `413` in a different JSON shape came from the backend and passed through;
see [below](#backend-errors-passed-through).

## 503 overloaded

`too many requests in flight`, with `Retry-After: 1`. switchman already has
`limits.in_flight` (default 256) chat requests open. A streaming response
holds its slot until the stream ends or the client disconnects, so long
generations fill the cap. Clients should retry after a second; raise
`limits.in_flight` if your backends can take more.

## 503 no_eligible_backend

`no backend is eligible: <backend>: <reason>; ...`. Some backend serves the
model, but none could be tried. Today the reason is `breaker_open`: every
backend that serves this model has an open circuit breaker.

A breaker opens after `breaker.failures` (default 3) failed attempts in a row
on that backend and stays open for `breaker.open_seconds` (default 30), then
lets one trial attempt through. One success closes it. Fix what is failing
the backend (see the reasons in earlier `502` bodies or the
`attempt failed` debug lines), then wait out `open_seconds`. Restarting
switchman closes every breaker, but the backend will open it again if it is
still failing.

## 502 candidates_exhausted

`every candidate failed before any content reached the client: <backend>: <reason>; ...`.
switchman tried each candidate, each failed before it sent anything the
client would see, and nothing was left. Read the reasons:

| Reason | Meaning | Look at |
|---|---|---|
| `connect failed` | The TCP or TLS connection was refused or failed | The backend's `url`; from a container, `127.0.0.1` is the container itself |
| `connect timed out` | No connection within `routing.connect_timeout_seconds` (default 5) | Network path, backend host load |
| `status <n>` | The backend answered a status other than `2xx`, `400`, `413` or `422`: such as `401` (wrong `api_key`), `404` (wrong path or model name), `429`, or any `5xx` | The backend's logs; `upstream` model names; `api_key` |
| `no answer before the attempt timeout` | Nothing that commits arrived within `routing.attempt_timeout_seconds` (default 600), or a body that is not streamed was still arriving when it ran out | A slow prompt prefill on a large context; raise the timeout |
| `connection broke before commit` | The backend closed the connection mid-answer, before any content | Backend crashes, OOM kills |
| `error frame before commit` | A streamed response sent an error event before any content | The backend's logs |
| `body read failed` | The response body could not be read | The backend, the network |
| `error body over the limit` | A non-`2xx` body over 64 KiB | The backend's error handling |
| `frame over the limit` | One stream frame was too large to read before commit | The backend's stream output |
| `circuit_open` | The backend's breaker opened during this request, so it was skipped | Earlier failures on that backend |

Each failed attempt also counts towards that backend's breaker, so a burst of
`502`s is usually followed by `503 no_eligible_backend`.

`routing.retries_per_candidate` (default 0, capped at 8) retries the same
backend before moving on. The message lists one reason per attempt.

## 504 gateway timeout

switchman never writes a `504`. A backend's own `504` is a failed attempt and
fails over, ending as `502 candidates_exhausted` with `status 504` if nothing
else succeeds. A `504` at the client comes from something in front of
switchman, usually a reverse proxy with a read timeout shorter than a long
generation. Raise that proxy's timeout; switchman puts no limit on a stream
after it commits.

## Backend errors passed through

A backend that answers `400`, `413` or `422` is saying the request is wrong
everywhere, so switchman commits to that answer and passes its status and
body to the client unchanged, in the backend's format. It does not try
another backend. Fix the request: a context-length overflow from vLLM
arrives this way, for example.

## Stream cut after commit

Once a backend sends the first content or tool-call delta, the request is
committed to it ([ADR-0002](/architecture/adrs/ADR-0002-fail-over-only-before-commit)).
From then on the backend's bytes pass through unchanged and no other backend
can take over. If that backend's stream breaks, switchman ends the response
with an error where it broke, without inventing a byte: the client sees the
connection or HTTP/2 stream end without the `data: [DONE]` marker. An error
event the backend sends after commit also passes through as-is.

Causes, in the order to check them:

- The backend crashed or was restarted mid-generation. Look at its logs at
  the time; the `stream broke after commit` debug line marks it on
  switchman's side.
- switchman was restarted, and the stream outlived the 8-second drain
  ([Graceful shutdown](./health-checks.md#graceful-shutdown)).
- A proxy or load balancer between the client and switchman, or between
  switchman and the backend, has an idle or read timeout.
- The client disconnected. switchman then drops the upstream request too.

Clients should treat a stream that ends without its end marker as failed and
retry the whole request.

## No traces exported

Work down this list:

1. **Tracing is off.** `otel.enabled` is `false`, or
   `SWITCHMAN_OTEL__ENABLED=false` is set. `--check-config` shows the
   resolved value.
2. **The endpoint is wrong.** The default, `http://127.0.0.1:4318`, is the
   container's own loopback. Set `SWITCHMAN_OTEL__ENDPOINT` to the collector.
   Give the base URL only: switchman appends `/v1/traces`, so an endpoint
   ending in `/v1/traces` posts to `/v1/traces/v1/traces`.
3. **The collector does not speak OTLP/JSON over HTTP.** switchman sends
   JSON over HTTP, usually on port 4318. Port 4317 is OTLP over gRPC and will
   not accept it.
4. **The filter excludes switchman.** `otel.span_filter` replaces its
   default: `hyper=trace` alone exports no switchman spans. Use
   `switchman=info,hyper=trace`.
5. **No chat request has been made.** Only `POST /v1/chat/completions`
   creates spans; health checks and scrapes do not.
6. **The exporter failed to build.** switchman prints
   `switchman: could not build the otlp span exporter: ...; serving without traces`
   on stderr at startup and then serves without traces.

While the collector is unreachable or rejecting, switchman logs
`failed to export trace batch: otlp endpoint unreachable or rejecting` at
most every 30 seconds, with the endpoint's scheme and host. Failed batches
are dropped, not retried. Setting `RUST_LOG` or `log.level` never affects
export.

## arm64 panic reading the auxiliary vector

The amd64 image, run under QEMU emulation on an arm64 host (Docker Desktop on
an Apple Silicon Mac, for example), can compile and then panic at startup
while reading the process's auxiliary vector for the `process_*` metrics.

The image is built and supported for `linux/amd64` hosts only. Options:

- Run the image on an amd64 host.
- Build and run the binary natively on the arm64 host:
  `cargo build --release --locked -p switchman`.
- `--check-config` works under emulation, since it exits before metrics
  start, so you can still validate a configuration there.

The process-metrics collector runs only when metrics are enabled, so
`SWITCHMAN_METRICS__ENABLED=false` skips it; this is untested under
emulation and costs you `/metrics`.
