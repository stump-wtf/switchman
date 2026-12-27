---
status: proposed
date: 2026-12-25
decision-makers: [joestump]
related: [ADR-0002, ADR-0005, ADR-0006]
---

# ADR-0008: Pluggable protocol adapters over one HTTP transport

## Context and Problem Statement

Switchman must understand the internals of the protocols it carries to route well. A
proxy that only shoves bytes cannot do cost-aware routing, send a tool call to a server that
has the tool or keep an agent's task with the agent that runs it. Three protocols matter
now: OpenAI-compatible `/v1/chat`, MCP and A2A. More will follow, and the existing ones keep
changing: MCP published three revisions in 2025 and another in 2026.

All of them run over HTTP/1.1 or HTTP/2. They differ in what a message means, not in how
it travels. How does switchman inspect and manage several protocols without building each
one into the router?

## Decision Drivers

* Adding or upgrading a protocol must not change the decision core, a router, a policy or
  the tracing code.
* Connections, HTTP versions, authentication, body limits, timeouts and cancellation are
  the same problem for every protocol and must be solved once.
* `/v1/chat` is the core workload: an SSE streaming proxy, with token cost and tool
  definitions visible in the payload.
* One switchman should give models, agents and tools the same token, policy and trace.
* What a backend can do, such as the tools an MCP server lists, is a routing constraint, not
  merely a label.
* A model can answer the same request twice. An agent or a tool may act twice.
* The official Rust SDKs exist and are maintained upstream: `rmcp` for MCP, and
  `a2aproject/a2a-rs` for A2A.

## Considered Options

* A framework of pluggable protocol adapters over one shared HTTP transport
* Each protocol wired directly into the shell
* A multi-provider LLM client crate that normalises away the protocol
* Treating every protocol as an opaque byte stream

## Decision Outcome

Chosen option: "a framework of pluggable protocol adapters over one shared HTTP
transport", because the protocols share everything below the message and nothing above it.
One interface at that line keeps each protocol's rules in one place and the rest of
switchman free of them.

### The transport is shared

The shell owns HTTP once, for every adapter: the listener, HTTP/1.1 and HTTP/2, the bearer
token, the body limit, the connection pool to the backends, timeouts, cancellation and
`traceparent`. An adapter never opens a socket. If an SDK needs an HTTP client, the
adapter passes it the shared one. Without TLS there is no version negotiation, so HTTP/2 is
used only by a client that starts with it and to a backend that is configured for it.

HTTP is also the boundary of the framework. MCP's stdio transport and WebSocket protocols
are out of scope.

### The adapter interface

An adapter is an implementation of one trait, compiled in and registered in the binary by
name, like routers (ADR-0005) and classifiers (ADR-0006). It has two halves, and an
adapter may implement either or both:

| Half | Job | What it returns |
|---|---|---|
| Inspect traffic | Declare the routes it serves | Method and path |
| Inspect traffic | Read the request | The content-free request view, the content for classifiers only, whether the request is safe to repeat, and the task it belongs to |
| Inspect traffic | Read each frame of a streamed response, or the body of any other | Whether it is the first content, an error answer of the backend's own, a failure, the end or none of these, and any usage and task IDs |
| Inspect traffic | Change a field for a backend, or write an error | Bytes in the protocol's own format |
| Manage backends | Discover what a backend can do, and refresh it | Capability constraints, such as the tools it has |

Everything after an adapter is protocol-neutral. The core sees request views, labels,
capability constraints and state machine events, never a protocol type. Two adapters MUST
NOT declare the same route; an overlap is a startup error, not a matter of order.

Adapters do not make decisions. They do not choose a backend, retry, or read policy. The
shell turns what they report into the events of the state machine (ADR-0002):

| Event | The shell reports it when |
|---|---|
| `Commit` | it starts to send a request that the adapter marked as not safe to repeat |
| `Commit` | the adapter says that a frame is the first content |
| `Commit`, then `Completed` | the adapter says that a frame or an error response is the backend's own error answer |
| `Commit` | the first body byte of a successful response that is not streamed arrives |
| `UpstreamError` | the adapter says that a frame or an error response is a failure, the connection cannot be made or breaks, or the attempt times out before commit |
| `Completed` | the adapter says that a frame ends the response, or the body of a successful response that is not streamed ends |
| `Skipped` | the circuit breaker is open when an attempt is due |

### The first three adapters

All three carry client traffic in the first version. They are built in this order:
`/v1/chat`, A2A, MCP.

| | `/v1/chat` | A2A | MCP |
|---|---|---|---|
| Route | `/v1/chat/completions`, and `GET /v1/models` | `/a2a/{agent}` | `/mcp/{server}` |
| Types | Hand-written `serde` types | `a2a-lf` 0.4.x and `a2a-client-lf` 0.3.x, the official SDK | `rmcp`, the official SDK |
| Reads from traffic | Model, message roles, tool definitions, token estimate; SSE deltas and exact `usage` | Method, agent, task and context ID | Method, server, tool name |
| Candidates | Every eligible backend | Backends that serve the agent | Backends that serve the server and are not known to lack the tool |
| Safe to repeat | Always | Reads only | Everything but tool calls, and calls to tools marked read-only |
| Bound to one backend | Never | Once a task or context exists | Never |
| Learned from backends | Nothing yet | Agent card | Tool listing |

* The chat types are hand-written so that the fields switchman cares about map one-to-one
  onto the wire format.
* `{agent}` and `{server}` are names the operator gives to one or more backends. Backends
  with the same name are interchangeable, so they are failover candidates for each other.
* Each agent and MCP server has a path of its own instead of one merged endpoint. An A2A
  message does not name a skill, so behind a merged endpoint switchman could not tell which
  agent is meant. Merging MCP servers would mean renaming tools that share a name.
* A client picks an agent by the skills in its card. switchman serves the card with its own
  address and authentication in place of the backend's. Skills therefore do not decide
  between backends.
* A tool listing is a routing constraint for MCP tool calls: a backend that does not list the
  called tool is not a candidate, not merely deprioritised. This holds whichever router is
  configured (ADR-0005). A missing listing is unknown, not empty, so a backend whose listing
  failed stays a candidate.
* A tool listing says nothing about chat requests. The `tools` in a chat request are
  functions that the client runs, such as a coding agent's `bash`; the model only asks for
  them. An MCP listing names tools that the server runs. Comparing the two would refuse
  backends whose model can serve the request.
* A task belongs to the agent that created it, so later requests for it go to the same
  backend and never fail over. switchman has no database and remembers this in memory only.
* A request that is not safe to repeat commits when it is sent (ADR-0002).

### Consequences

* Good, because a new protocol is one adapter and one registration line. The core, the
  routers, policy and tracing stay as they are.
* Good, because authentication, limits, timeouts and cancellation behave the same for every
  protocol.
* Good, because routing decisions rest on real protocol data: tools, tasks, roles, token
  counts and exact usage.
* Good, because the official SDKs track the MCP and A2A specifications.
* Bad, because switchman now holds state about tasks. After a restart it no longer knows
  which of several backends has a task, and the client is told that the task is not found.
* Bad, because the request view and the few response effects have to fit every protocol. A
  protocol with a new concept, such as a long-running A2A task, may force them to grow.
* Bad, because adding an adapter requires rebuilding the binary, as with routers.
* Bad, because a shared connection pool ties the SDKs together: they must agree on the major
  version of the HTTP client.
* Neutral, because adapters live in the shell and are not verified (ADR-0001). Reading a
  frame is a pure function, so it can be tested on recorded traffic.

### Confirmation

Confirmed by SPEC-0005 (protocol-adapters). One set of contract tests runs against every
adapter that is registered: no content in the request view, no frame that commits before
the first content or an error answer, errors in the protocol's own format, and no
connection outside the shared transport. A test adapter for an invented protocol is
registered in the tests, and passes through routing, policy and tracing without a change to
any of them.

## Pros and Cons of the Options

### A framework of pluggable protocol adapters over one shared HTTP transport

One trait, one transport. Hand-written types for chat, `rmcp` and the `a2a-lf` crates behind
the other two adapters.

* Good, because each protocol's internals are available as typed data exactly where they
  are needed, and nowhere else.
* Good, because it is the pattern already chosen for routers and classifiers.
* Good, because the SDKs allow it: the MCP client and both A2A bindings in `a2a-client-lf`
  accept a ready-made `reqwest::Client`.
* Good, because MCP `2026-07-28` helps intermediaries: on HTTP, clients repeat the method and
  the tool name in the `Mcp-Method` and `Mcp-Name` headers, so that a proxy can route without
  parsing the body.
* Bad, because the interface is designed before any adapter exists. Building A2A second is
  its first real test, and will probably change it.

### Each protocol wired directly into the shell

Three separate code paths, each with its own handler and client.

* Good, because it is the least code for the first protocol.
* Bad, because authentication, limits, timeouts, cancellation and tracing are written three
  times and drift apart.
* Bad, because protocol types leak into routing and policy, and every new protocol touches
  all of them.

### A multi-provider LLM client crate that normalises away the protocol

One crate presents all providers as a single normalized request/response model.

* Good, because there is one API to code against across providers.
* Bad, because normalisation is lossy: tool listings, agent-card skills and SSE `usage`
  details are exactly the internals switchman routes on, and a normaliser decides which
  survive.
* Bad, because the routing model would bend to the crate's abstractions instead of the
  protocols'.

### Treating every protocol as an opaque byte stream

Parse nothing; forward bytes and hope.

* Good, because it is the simplest proxy imaginable.
* Bad, because cost-aware routing, capability match and task ownership all become
  impossible: there are no typed fields to read.
* Bad, because SSE frame semantics (role-only and keepalive frames against content deltas)
  are needed for the commit rule in ADR-0002 anyway.

## Risks

* A2A has three standard bindings: JSON-RPC, HTTP+JSON, and gRPC, which requires HTTP/2.
  Only JSON-RPC is carried at first, so an agent without it cannot be a backend.
* Only MCP revision `2026-07-28` is carried at first. It has no sessions. Clients and servers
  that speak only `2025-11-25` or older need session handling that is not designed yet.
* On HTTP/2 many requests share one connection, so losing it fails several attempts at once.
  A circuit breaker that counts failures should count that as one.
* The A2A pair is on different minors, `a2a-lf` 0.4.4 and `a2a-client-lf` 0.3.1, but the
  two agree on core types: `a2a-client-lf` 0.3.1 depends on `a2a-lf ^0.4.4`, and Cargo
  resolves both to a single `a2a-lf` 0.4.4. A later `a2a-lf` 0.5 would split the types, so
  upgrade the two together and check that `cargo tree -i a2a-lf` still shows one version.

## Architecture Diagram

```mermaid
flowchart TD
    CL[client] <-->|HTTP/1.1 or HTTP/2| T
    subgraph shell[switchman shell]
        T["shared HTTP transport<br/>listener, auth, limits, connection pool,<br/>timeouts, cancellation, traceparent"]
        subgraph fw[protocol adapter framework]
            CH["/v1/chat adapter<br/>hand-written types"]
            MCP["MCP adapter<br/>rmcp"]
            A2A["A2A adapter<br/>a2a-lf, a2a-client-lf,<br/>task ownership"]
            NEXT["next protocol"]
        end
        T <--> fw
    end
    subgraph core[decision core, protocol-neutral]
        CAND[eligible backends and router] --> SM[failover state machine]
    end
    fw -->|request view| CAND
    fw -->|tools a backend lacks, task owner| CAND
    fw -->|response effects as events| SM
    T <-->|HTTP/1.1 or HTTP/2| B[backends: model servers, MCP servers, agents]
```

## More Information

* ADR-0001: the core stays pure; adapters and the transport live in the shell.
* ADR-0002: failover only before commit, and the three causes of commit. An adapter says
  what a request, frame or error response is; the state machine decides what follows from it.
* ADR-0005: pluggable routing returns an ordered candidate list. Eligibility and the
  capability match and cost-aware routers consume what adapters report.
* ADR-0006: classifiers are the only consumer of the content an adapter reads.
* SPEC-0005 implements this decision.
* MCP: https://modelcontextprotocol.io/specification/2026-07-28/basic/transports ,
  https://crates.io/crates/rmcp
* A2A: https://a2a-protocol.org , https://crates.io/crates/a2a-lf ,
  https://crates.io/crates/a2a-client-lf , https://github.com/a2aproject/a2a-rs
