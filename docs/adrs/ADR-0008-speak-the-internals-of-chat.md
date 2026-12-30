---
status: proposed
date: 2026-12-25
decision-makers: [joestump]
related: [ADR-0002, ADR-0005, ADR-0006]
---

# ADR-0008: Speak the internals of chat through a pluggable adapter

## Context and Problem Statement

switchman proxies OpenAI-compatible chat to local model servers, and it must understand
the internals of the requests it carries to route well. A proxy that only shoves bytes
cannot do cost-aware routing or leave out a backend whose context is too short for the
prompt. Chat runs over HTTP/1.1 or HTTP/2. How does switchman inspect and manage the
protocol without building it into the router?

## Decision Drivers

* Changing the chat format, or adding a field that matters for routing, must not change
  the decision core, a router, a policy or the tracing code.
* Connections, HTTP versions, authentication, body limits, timeouts and cancellation are
  not the protocol's business and must be solved once.
* `/v1/chat` is the core workload: an SSE streaming proxy, with token cost and tool
  definitions visible in the payload.
* One switchman should give every model the same token, policy and trace.
* What a backend can do, such as the models it serves and their context length, is a
  routing constraint, not merely a label.
* A chat completion can be sent twice without harm: the model only produces text, and
  the tools a request defines are run by the client.

## Considered Options

* A pluggable protocol adapter over one shared HTTP transport
* The chat protocol wired directly into the shell
* A multi-provider LLM client crate that normalises away the protocol
* Treating the protocol as an opaque byte stream

## Decision Outcome

Chosen option: "a pluggable protocol adapter over one shared HTTP transport", because
everything below the message is shared and everything above it belongs to the protocol.
One interface at that line keeps the protocol's rules in one place and the rest of
switchman free of them.

### The transport is shared

The shell owns HTTP once: one listener, which speaks HTTP/1.1 and HTTP/2 on the same
port, the bearer token, the body limit, the connection pool to the backends, timeouts,
cancellation and `traceparent`. The adapter never opens a socket. Without TLS there is
no version negotiation, so HTTP/2 is used only by a client that starts with it and to a
backend that is configured for it.

HTTP is also the boundary of the adapter. Anything that does not travel over HTTP is out
of scope.

### The adapter interface

An adapter is an implementation of one trait, compiled in and registered in the binary by
name, like routers (ADR-0005) and classifiers (ADR-0006). It has two halves, and an
adapter may implement either or both:

| Half | Job | What it returns |
|---|---|---|
| Inspect traffic | Declare the routes it serves | Method and path |
| Inspect traffic | Read the request | The content-free request view, the content for classifiers only, and whether the request is safe to repeat |
| Inspect traffic | Read each frame of a streamed response, or the body of any other | Whether it is the first content, an error answer of the backend's own, a failure, the end or none of these, and any usage |
| Inspect traffic | Change a field for a backend, or write an error | Bytes in the protocol's own format |
| Manage backends | Discover what a backend can do, and refresh it | Capability constraints, such as the models it serves |

Everything after the adapter is protocol-neutral. The core sees request views, labels,
capability constraints and state machine events, never a protocol type. A route belongs
to one adapter: an overlap with a route another adapter declares, or with one the shell
serves itself, is a startup error, not a matter of order.

The adapter does not make decisions. It does not choose a backend, retry, or read policy.
The shell turns what it reports into the events of the state machine (ADR-0002):

| Event | The shell reports it when |
|---|---|
| `Commit` | it starts to send a request that the adapter marked as not safe to repeat |
| `Commit` | the adapter says that a frame is the first content |
| `Commit`, then `Completed` | the adapter says that a frame or an error response is the backend's own error answer |
| `Commit` | the first body byte of a successful response that is not streamed arrives |
| `UpstreamError` | the adapter says that a frame or an error response is a failure, the connection cannot be made or breaks, or the attempt times out before commit |
| `Completed` | the adapter says that a frame ends the response, or the body of a successful response that is not streamed ends |
| `Skipped` | the circuit breaker is open when an attempt is due |

### The chat adapter

The chat adapter carries client traffic in the first version.

| | `/v1/chat` |
|---|---|
| Route | `POST /v1/chat/completions`, and `GET /v1/models` |
| Types | Hand-written `serde` types |
| Reads from traffic | Model, message roles, tool definitions, token estimate; SSE deltas and exact `usage` |
| Candidates | Every eligible backend |
| Safe to repeat | Always |
| Learned from backends | Nothing yet |

* The chat types are hand-written so that the fields switchman cares about map one-to-one
  onto the wire format.
* The `tools` in a chat request are functions that the client runs, such as a coding
  agent's `bash`; the model only asks for them. They are therefore not a capability a
  backend must have: every backend that serves the model and has the context length the
  request needs is a candidate, whichever router is configured (ADR-0005).
* A request that is not safe to repeat commits when it is sent (ADR-0002). The chat
  adapter marks every request as safe to repeat, so chat commits on content or on the
  backend's own error answer.

### Consequences

* Good, because the protocol's rules are in one place. The core, the routers, policy and
  tracing stay as they are.
* Good, because authentication, limits, timeouts and cancellation are written once.
* Good, because routing decisions rest on real protocol data: the model, tool
  definitions, roles, token counts and exact usage.
* Bad, because the request view and the few response effects are a fixed vocabulary. A
  chat extension that matters for routing, such as a new usage field, may force them to
  grow.
* Bad, because adding an adapter requires rebuilding the binary, as with routers.
* Neutral, because the adapter lives in the shell and is not verified (ADR-0001). Reading
  a frame is a pure function, so it can be tested on recorded traffic.

### Confirmation

Confirmed by SPEC-0005 (protocol-adapters). One set of contract tests runs against every
adapter that is registered: no content in the request view, no frame that commits before
the first content or an error answer, errors in the protocol's own format, and no
connection outside the shared transport. A test adapter for an invented protocol is
registered in the tests, and passes through routing, policy and tracing without a change
to any of them.

## Pros and Cons of the Options

### A pluggable protocol adapter over one shared HTTP transport

One trait, one transport, hand-written types for chat.

* Good, because the protocol's internals are available as typed data exactly where they
  are needed, and nowhere else.
* Good, because it is the pattern already chosen for routers and classifiers.
* Good, because the hand-written types have no dependency beyond `serde`, so the
  connection pool has nothing to agree on with an SDK.
* Bad, because the trait is designed around one adapter. A second would be its first
  real test, and would probably change it.

### The chat protocol wired directly into the shell

A chat handler with its own client, in one code path.

* Good, because it is the least code.
* Bad, because the connection handling has no boundary to review: limits, timeouts,
  cancellation and tracing are mixed with protocol parsing.
* Bad, because protocol types leak into routing and policy, so a change to the wire
  format touches all of them.

### A multi-provider LLM client crate that normalises away the protocol

One crate presents all providers as a single normalized request/response model.

* Good, because there is one API to code against across providers.
* Bad, because normalisation is lossy: tool definitions, model names and SSE `usage`
  details are exactly the internals switchman routes on, and a normaliser decides which
  survive.
* Bad, because the routing model would bend to the crate's abstractions instead of the
  protocol's.

### Treating the protocol as an opaque byte stream

Parse nothing; forward bytes and hope.

* Good, because it is the simplest proxy imaginable.
* Bad, because cost-aware routing and capability match both become impossible: there are
  no typed fields to read.
* Bad, because SSE frame semantics (role-only and keepalive frames against content deltas)
  are needed for the commit rule in ADR-0002 anyway.

## Risks

* Hand-written types track the chat format by hand. A field that vLLM, Ollama or llama.cpp
  adds, and that matters for routing or cost, has to be added and covered by a test on
  recorded traffic.
* On HTTP/2 many requests share one connection, so losing it fails several attempts at
  once. A circuit breaker that counts failures should count that as one.

## Architecture Diagram

```mermaid
flowchart TD
    CL[client] <-->|HTTP/1.1 or HTTP/2| T
    subgraph shell[switchman shell]
        T["shared HTTP transport<br/>listener, auth, limits, connection pool,<br/>timeouts, cancellation, traceparent"]
        subgraph fw[protocol adapter framework]
            CH["/v1/chat adapter<br/>hand-written types"]
        end
        T <--> fw
    end
    subgraph core[decision core, protocol-neutral]
        CAND[eligible backends and router] --> SM[failover state machine]
    end
    fw -->|request view| CAND
    fw -->|response effects as events| SM
    T <-->|HTTP/1.1 or HTTP/2| B[backends: model servers]
```

## More Information

* ADR-0001: the core stays pure; the adapter and the transport live in the shell.
* ADR-0002: failover only before commit, and the three causes of commit. An adapter says
  what a request, frame or error response is; the state machine decides what follows from it.
* ADR-0005: pluggable routing returns an ordered candidate list. Eligibility and the
  capability match and cost-aware routers consume what the adapter reports.
* ADR-0006: classifiers are the only consumer of the content an adapter reads.
* SPEC-0005 implements this decision.
