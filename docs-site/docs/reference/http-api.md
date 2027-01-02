---
sidebar_position: 4
title: HTTP API
description: Every route switchman serves, with request and response shapes, authentication, status codes and error bodies.
---

# HTTP API

switchman serves four routes on one listener. Everything else is `404`.

| Method and path | Auth | Answers |
|---|---|---|
| `POST /v1/chat/completions` | Bearer token when `auth.token` is set | The backend's answer, streamed or whole, or an error in OpenAI's form |
| `GET /healthz` | none | `200 ok` |
| `GET /readyz` | none | `200 ready` |
| `GET /metrics` (`metrics.path`) | none | Prometheus text format, when `metrics.enabled` |

Sources: [`server.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/server.rs)
(public routes), [`transport.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/transport.rs)
(inbound controls), [`adapters/chat.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/adapters/chat.rs)
and [`adapters/sse.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/adapters/sse.rs)
(the chat protocol), [`proxy.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/proxy.rs)
(attempts and fail-over), [`upstream.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/upstream.rs)
(the client that talks to backends).

## Transport

- **Protocols.** HTTP/1.1 and HTTP/2 with prior knowledge (h2c) on the same
  port, with the same behaviour. There is no TLS listener; put a reverse
  proxy in front of switchman to terminate TLS.
- **Header timeout (HTTP/1.1).** A client has 10 seconds to send its request
  headers. The same bound closes an idle HTTP/1.1 keep-alive connection. An
  h2c connection has no header timeout: it stays open until the client
  closes it or switchman drains it at shutdown.
- **Security headers.** Every response, errors and streams included,
  carries:

  | Header | Value |
  |---|---|
  | `Content-Security-Policy` | `default-src 'none'` |
  | `X-Frame-Options` | `DENY` |
  | `X-Content-Type-Options` | `nosniff` |
  | `Referrer-Policy` | `no-referrer` |

## Authentication

With `auth.token` set, `POST /v1/chat/completions` requires:

```http
Authorization: Bearer <token>
```

- The scheme is matched in any case (`bearer` works); the token is compared
  exactly, in constant time.
- A missing or wrong token is answered `401` with `WWW-Authenticate: Bearer`,
  before the request body is read.
- The client's `Authorization` header is never sent to a backend. A backend
  with an `api_key` receives `Authorization: Bearer <api_key>` instead; one
  without receives no `Authorization` at all.
- `/healthz`, `/readyz` and the metrics path are never authenticated. Keep
  the listener off untrusted networks, or filter those paths at your
  reverse proxy, if the metrics should stay private.

Without `auth.token`, no request is asked for a token, and switchman refuses
to start on anything but a loopback address (see
[Configuration](./configuration.mdx#top-level)).

## POST /v1/chat/completions

An OpenAI-compatible chat completion, proxied to one backend that serves
the requested model.

### Checks, in order

A request passes these before any backend is contacted. The first that
fails answers the request.

| # | Check | Failure |
|---|---|---|
| 1 | Method is `POST` | `404`, empty body |
| 2 | Bearer token, when `auth.token` is set | `401 unauthorized` |
| 3 | No `Origin` header | `403 origin_not_allowed` |
| 4 | A free in-flight slot (`limits.in_flight`) | `503 overloaded`, `Retry-After: 1` |
| 5 | Body no larger than `limits.request_body_bytes` | `413 request_too_large` |
| 6 | Body reads completely | `400 bad_request` |
| 7 | Body is a chat completion request | `400 malformed_body`, `400 duplicate_key` or `400 missing_model` |

Any request with an `Origin` header is refused, because that is what a web
page's request carries: a page in the user's browser must not be able to
drive a proxy on `localhost`. Command-line tools and SDKs do not send it.

### Request body

switchman reads only four top-level fields and forwards the body otherwise
byte for byte.

| Field | Type | Read for |
|---|---|---|
| `model` | string, required | Choosing the backends that serve it |
| `stream` | boolean or `null` | Whether the answer is an SSE stream; `null` or absent is `false` |
| `messages` | array | A size estimate and a count of roles; contents are not kept. Each `content` must be a string or an array of parts |
| `tools` | array or `null` | A count and the function names |

- **Unknown fields are forwarded unchanged.** `temperature`, `max_tokens`,
  `stream_options`, `reasoning_effort` and any backend-specific field reach
  the backend exactly as sent.
- **Duplicates are refused.** If `model`, `stream`, `messages` or `tools`
  appears twice at the top level, the request is refused with
  `duplicate_key`, so switchman and the backend cannot read different
  values.
- **Model rewrite.** When the backend lists the model with an `upstream`
  name that differs, the `model` field is replaced with it. Every other
  field is written back as the exact text the client sent.

```sh
curl http://127.0.0.1:8080/v1/chat/completions \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -H "X-Session-Id: chat-42" \
  -d '{
    "model": "qwen4-35b-a3b",
    "messages": [{"role": "user", "content": "Say hello."}]
  }'
```

### Headers sent to the backend

The client's headers are forwarded by exclusion. Dropped: `Authorization`
(replaced by the backend's `api_key`, if any), `Cookie`, `Origin`, `Host`,
`Content-Length`, `Connection`, every header that `Connection` names, and
the hop-by-hop headers (`Keep-Alive`, `Proxy-Connection`,
`Proxy-Authenticate`, `Proxy-Authorization`, `TE`, `Trailer`,
`Transfer-Encoding`, `Upgrade`). Everything else, session headers included,
is sent as received.

While trace export is enabled, each attempt also carries a W3C
`traceparent` for its own span.

switchman never follows a redirect from a backend, never decompresses a
response and ignores the `HTTP_PROXY` family of variables for backend
connections.

### Response

Once a backend's answer commits, the client receives that backend's status,
its headers and its body unchanged, plus the security headers. Two kinds of
backend header are dropped: `Set-Cookie`, and every `Access-Control-*`
header (a local server's `Access-Control-Allow-Origin: *` would undo the
`Origin` rule), along with the hop-by-hop headers.

A non-streamed answer is the backend's JSON:

```json
{"id":"chatcmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"Hello."},"finish_reason":"stop"}],"usage":{"prompt_tokens":11,"completion_tokens":2,"total_tokens":13}}
```

A streamed answer (`"stream": true`) is the backend's
`text/event-stream`, frame for frame:

```text
data: {"choices":[{"delta":{"role":"assistant"}}]}

data: {"choices":[{"delta":{"content":"Hello."}}]}

data: [DONE]
```

### Fail-over, as a client sees it

switchman may try several backends for one request, but only until an
attempt **commits** ([ADR-0002](/architecture/adrs/ADR-0002-fail-over-only-before-commit)).
Before commit the client has received nothing, not even a status line;
after it, the client has that backend's answer and switchman never switches.

When an attempt commits:

| Backend answer | Commits when | Effect |
|---|---|---|
| `2xx`, not streamed | the first byte of the body arrives | The body is read to its end, then passed through whole. The read still counts against `routing.attempt_timeout_seconds`; see below |
| `2xx`, streamed | the first frame with content or a tool call arrives | Earlier frames that carry no content (a role-only delta, a keepalive comment, a usage-only chunk) are held and sent first, then the committing frame, then the rest of the stream as it arrives |
| `2xx`, streamed, ends with `data: [DONE]` or closes before any content | at the end | The held frames are the whole answer |
| `400`, `413`, `422` | the error body is read | The backend's error reaches the client unchanged: the request itself is wrong, and another backend would refuse it too |

What fails an attempt over to the next candidate:

- the connection cannot be made, or takes longer than
  `routing.connect_timeout_seconds`;
- the connection breaks before commit;
- no commit within `routing.attempt_timeout_seconds` or, for an answer that
  is not streamed, no complete body within it;
- any status other than `2xx`, `400`, `413` and `422`, such as `3xx`,
  `401`, `404`, `408`, `429` and `5xx`;
- an error body over 64 KiB;
- an `error` frame, or a frame that is not JSON, before any content;
- a single SSE frame over 1 MiB before commit.

Each failed attempt counts against the backend's circuit breaker. With
`routing.retries_per_candidate` above `0`, the same backend is tried again
that many times before the next candidate.

After commit, nothing switchman sees changes the response. An error frame
mid-stream, or a backend that hangs up, reaches the client as it happened:
the stream ends, and switchman does not append an error of its own. There is
no time limit on a committed stream. An answer that is not streamed is
different: switchman reads the whole body before sending any of it, and
that read is bounded by `routing.attempt_timeout_seconds`, so a body still
arriving when the timeout fires fails over instead. If the client disconnects, the
upstream request is dropped and no further candidate is tried.

### Errors switchman writes

Errors switchman writes itself use OpenAI's error form, so OpenAI clients
and SDKs surface them normally:

```json
{"error":{"code":"model_not_found","message":"no configured backend serves the model `x`","param":null,"type":"not_found_error"}}
```

| Status | `code` | `type` | `param` | When |
|---|---|---|---|---|
| `400` | `malformed_body` | `invalid_request_error` | `null` | The body is not a JSON object, or `model`, `stream`, `messages`, a message's `content` or `tools` has the wrong type |
| `400` | `duplicate_key` | `invalid_request_error` | the key | `model`, `stream`, `messages` or `tools` appears twice |
| `400` | `missing_model` | `invalid_request_error` | `"model"` | No `model` field |
| `400` | `bad_request` | `invalid_request_error` | `null` | The body could not be read to its end |
| `401` | `unauthorized` | `authentication_error` | `null` | Missing or wrong bearer token |
| `403` | `origin_not_allowed` | `permission_error` | `null` | The request carries an `Origin` header |
| `404` | `model_not_found` | `not_found_error` | `null` | No configured backend lists the model |
| `413` | `request_too_large` | `request_too_large` | `null` | Body over `limits.request_body_bytes` |
| `502` | `candidates_exhausted` | `server_error` | `null` | Every candidate was tried and failed before commit |
| `503` | `no_eligible_backend` | `server_error` | `null` | Backends serve the model, but none could be tried, such as every breaker being open |
| `503` | `overloaded` | `server_error` | `null` | `limits.in_flight` requests are already in flight; carries `Retry-After: 1` |

The `message` of `candidates_exhausted` and `no_eligible_backend` names each
backend and why it was not used, never a URL or message content:

```text
every candidate failed before any content reached the client: gpu-0: connect failed; gpu-1: status 503
no backend is eligible: gpu-0: breaker_open; gpu-1: not_served
```

| Reason in the message | Meaning |
|---|---|
| `connect failed` | The connection was refused or could not be made |
| `connect timed out` | No connection within `routing.connect_timeout_seconds` |
| `connection broke before commit` | The connection broke after it was made |
| `body read failed` | Reading the backend's body failed |
| `no answer before the attempt timeout` | `routing.attempt_timeout_seconds` passed before commit, or before a body that is not streamed was read to its end |
| `status <code>` | The backend answered with a status that fails over |
| `error frame before commit` | An `error` frame, or one that is not JSON, came first |
| `error body over the limit` | A non-`2xx` body over 64 KiB |
| `frame over the limit` | One SSE frame over 1 MiB |
| `circuit_open`, `breaker_open` | The backend's circuit breaker was open |
| `not_served` | The backend does not list the model |

An error from a backend is not one of these: a committed `400`, `413` or
`422`, and anything after commit, is the backend's body as it sent it.

### Session headers

A request that carries one of `session.headers` (by default
`X-Session-Id`) with a value of 1 to 256 bytes is routed first to the
backend that last served that session for the same model, unless that
backend is busier than the least busy candidate by `session.spill_in_flight`
or more ([ADR-0009](/architecture/adrs/ADR-0009-keep-a-session-on-its-backend-with-a-soft-pin)).
The pin only reorders candidates; it never makes a request fail. The header
is forwarded to the backend like any other.

## GET /healthz

Liveness. Always `200` while the process serves.

```text
HTTP/1.1 200 OK
content-type: text/plain; charset=utf-8

ok
```

## GET /readyz

Readiness. Always `200` with the body `ready` once the listener is up. It
does not probe backends: there is no backend health probe in this build, so
an instance whose backends are all down still reports ready.

Both health routes answer `HEAD` as well as `GET`; other methods get `405`.

## GET /metrics

Prometheus text format (`Content-Type: text/plain; version=0.0.4`) at
`metrics.path`, unauthenticated. With `metrics.enabled = false` the path is
not routed and answers `404`.

| Metric | Type | Labels | What it counts |
|---|---|---|---|
| `switchman_http_requests_total` | counter | `method`, `path`, `status` | Every HTTP request. `path` is the route pattern or `unmatched`; `method` is a standard method or `other` |
| `switchman_http_request_duration_seconds` | histogram | `method`, `path` | Time until the response head is ready: for a stream, the time to commit, not the length of the stream. Buckets from 1 ms to 120 s |
| `switchman_proxy_requests` | counter | `outcome` | Chat requests by outcome: `committed`, `exhausted` (switchman wrote the terminal error) or `rejected` |
| `switchman_proxy_attempts` | counter | `backend`, `result` | Attempts per backend: `committed` or `failed` |
| `switchman_session_pins_total` | counter | `outcome` | Routed chat requests by pin outcome: `new` (no pin, including requests with no session header), `kept`, `spilled`, `unavailable` (the pinned backend is not a candidate) |
| `switchman_build_info` | gauge | `version` | Always `1` |
| `switchman_uptime_seconds` | gauge | | Seconds since start, refreshed every 15 seconds |
| `process_*` | gauges and counters | | Process CPU, memory, threads and file descriptors |

A series appears after the first event that records it. Labels never carry
a raw path, a session value or message content.

```sh
curl -s http://127.0.0.1:8080/metrics | grep '^switchman_'
```

## Everything else

| Request | Answer |
|---|---|
| A path no route serves | `404`, `text/plain`, body `not found` |
| Any method but `POST` on `/v1/chat/completions` | `404`, empty body |
| A method other than `GET`/`HEAD` on `/healthz`, `/readyz` or the metrics path | `405` |

`GET /v1/models` is not served yet.

The protocol rules behind this page are in the
[protocol-adapters spec](/architecture/specs/protocol-adapters/spec) and the
[request-routing spec](/architecture/specs/request-routing/spec).
