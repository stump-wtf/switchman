---
status: proposed
date: 2026-12-25
decision-makers: [joestump]
related: [ADR-0005]
---

# ADR-0008: Speak the internals of /v1/chat, MCP and A2A

## Context and Problem Statement

Switchman must understand the internals of three protocols to route well: OpenAI-
compatible `/v1/chat`, MCP and A2A. A proxy that only shoves bytes cannot do cost-aware
routing, tool-capability matching or skill-based routing. The question is which type
libraries to use for each protocol, and exactly what the router reads from each.

## Decision Drivers

* `/v1/chat` is the core workload: SSE streaming proxy, with token cost and tool
  definitions visible in the payload.
* MCP backend tool listings are a routing constraint, not merely a label (decision 8 in
  the brief).
* A2A routing happens on the skills an agent card declares; the router can act as a
  registry.
* The official Rust SDKs exist and are maintained upstream: `rmcp` for MCP, and
  `a2aproject/a2a-rs` for A2A.

## Considered Options

* Hand-written `/v1/chat` types plus the official `rmcp` and `a2a-lf` crates
* A multi-provider LLM client crate that normalises away the protocol
* Treating all three as opaque byte streams

## Decision Outcome

Chosen option: "hand-written `/v1/chat` types plus the official `rmcp` and `a2a-lf`
crates", because each protocol then has real types the router can read, without betting
the whole routing model on one normalising crate's opinion of what the protocols mean.

The `/v1/chat` types are hand-written with `serde`. There is no A2A alternative worth
listing beyond the official SDK and hand-rolling, and hand-writing the chat types keeps
them exact: fields switchman cares about map one-to-one onto the wire format.

What the router reads from each protocol, and what it does with it:

* `/v1/chat` (hand-written serde types):
  * Parse the request for model, message roles, tool definitions and token estimates;
    these feed the request view that routers and CEL policy see.
  * Parse SSE `usage` chunks for exact cost; cost-aware routing (ADR-0005) uses these
    figures instead of estimates alone.
* MCP (`rmcp`, official Rust SDK, client role):
  * Use the client to learn a backend's tool listing.
  * Treat the tool listing as a routing constraint: a backend that does not expose the
    required tools is not a candidate, not merely deprioritised. This holds whichever
    router is configured (ADR-0005).
  * Treat a missing listing as unknown, not as empty: a plain model server has no tool
    listing and stays a candidate.
* A2A (`a2a-lf` 0.4.x core types + `a2a-client-lf` 0.3.x client, from the official
  `a2aproject/a2a-rs`):
  * Read the skills an agent card declares.
  * Route on those skills; the router can act as a registry of agents and their skills.

### Consequences

* Good, because routing decisions rest on real protocol data: tools, skills, roles,
  token counts and exact usage.
* Good, because the official SDKs track the specs, so switchman does not own protocol
  conformance for MCP or A2A.
* Bad, because three type systems (hand-written plus two crates) means three sets of
  structs to keep in step with upstream changes.
* Neutral, because the A2A crates carry different minor versions but share one set of
  core types (see Risks).

### Confirmation

Confirmed by SPEC-0005 (protocol-adapters). Tests assert that a `/v1/chat` request
yields the expected request-view fields, that an MCP tool listing becomes a candidate
filter, and that an A2A agent card's skills reach the router.

## Pros and Cons of the Options

### Hand-written `/v1/chat` types plus official `rmcp` and `a2a-lf`

Serde types for chat, `rmcp` for MCP, `a2a-lf` plus `a2a-client-lf` for A2A.

* Good, because each protocol's internals are available as typed data exactly where the
  router needs them.
* Good, because `rmcp` implements MCP spec `2026-07-28` and is compatible with
  `2025-11-25`.
* Good, because the A2A crates are the official `a2aproject/a2a-rs`, Apache-2.0.
* Bad, because maintaining three type surfaces is more work than one.

### A multi-provider LLM client crate that normalises away the protocol

One crate presents all providers as a single normalized request/response model.

* Good, because one API to code against across providers.
* Bad, because normalisation is lossy: tool listings, agent-card skills and SSE `usage`
  details are exactly the internals switchman routes on, and a normaliser decides which
  survive.
* Bad, because the routing model would bend to the crate's abstractions instead of the
  protocols'.

### Treating all three as opaque byte streams

Parse nothing; forward bytes and hope.

* Good, because the simplest proxy imaginable.
* Bad, because cost-aware routing, capability match and skill routing all become
  impossible: there are no typed fields to read.
* Bad, because SSE frame semantics (role-only and keepalive frames vs. content deltas)
  are needed for the commit rule in ADR-0002 anyway.

## Risks

* The A2A pair is on different minors, `a2a-lf` 0.4.4 and `a2a-client-lf` 0.3.1, but the
  two agree on core types: `a2a-client-lf` 0.3.1 depends on `a2a-lf ^0.4.4`, and Cargo
  resolves both to a single `a2a-lf` 0.4.4. A later `a2a-lf` 0.5 would split the types, so
  upgrade the two together and check that `cargo tree -i a2a-lf` still shows one version.

## Architecture Diagram

```mermaid
flowchart TD
    subgraph shell[switchman shell]
        CH["/v1/chat: hand-written serde types<br/>model, roles, tools, token estimates<br/>SSE usage chunks -> exact cost"]
        MCP[MCP: rmcp client<br/>backend tool listing]
        A2A[A2A: a2a-lf + a2a-client-lf<br/>agent card skills]
    end
    CH --> RV[request view]
    MCP -->|tool listing as routing constraint| CAND[ordered candidates]
    A2A -->|skills| CAND
    RV --> CAND
    CAND --> SM[failover state machine<br/>commit at first content byte]
```

## More Information

* ADR-0005: pluggable routing returns an ordered candidate list (capability match and
  cost-aware routers consume this data).
* ADR-0002: failover only before the first content byte (SSE frame semantics matter for
  commit).
* SPEC-0005 implements this decision.
* `rmcp`: https://crates.io/crates/rmcp , https://modelcontextprotocol.io
* A2A: https://crates.io/crates/a2a-lf , https://crates.io/crates/a2a-client-lf ,
  https://github.com/a2aproject/a2a-rs , https://a2a-protocol.org
