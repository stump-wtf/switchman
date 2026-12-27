---
status: proposed
date: 2026-12-25
decision-makers: [joestump]
extends: [ADR-0001]
related: [ADR-0002]
---

# ADR-0005: Pluggable routing returns an ordered candidate list

## Context and Problem Statement

Switchman serves homelab users running local models on vLLM, Ollama and llama.cpp, often
with several backends offering the same or different capabilities. Homelab routing needs
differ wildly (prefer the cheapest, prefer the least loaded, prefer a specific box), so
routing must be pluggable. The question is what shape a router takes: what it returns,
and how much of the failover story belongs to it.

## Decision Drivers

* Routing must be a pure function so it lives in `switchman-core` and stays verifiable
  under Verus (ADR-0001); no tokio, no I/O in the routing path.
* Failover semantics are already decided (ADR-0002): the state machine owns `Routing`,
  `Attempting(n)`, `Committed(backend)` and `Done`, and failover is legal only in
  `Attempting`.
* Built-ins should cover the common homelab strategies without user code: static
  priority, least-latency (EWMA), least-in-flight, cost-aware, capability match.
* The decision core is pure, synchronous, and has no trait objects returning futures,
  so pluggability must work without async in the core.

## Considered Options

* A router as a pure function returning an ordered candidate list, with compiled-in trait
  implementations registered in the binary
* Routers that pick one backend and own failover themselves
* WASM plugins loaded at runtime
* A routing DSL in the config file

## Decision Outcome

Chosen option: "a router as a pure function returning an ordered candidate list, with
compiled-in trait implementations", because it makes routing and failover two separate,
testable concerns, and it needs no runtime loading machinery a single-binary homelab tool
does not need.

A router is a pure function from (request view, labels, a snapshot passed by value) to an
ordered list of candidates. The snapshot holds each backend's health, latency and number
of requests in flight. Each candidate names a backend and carries the reason it was
chosen. The state machine (ADR-0002) then walks that list: it tries candidates in order,
and moves to the next one or gives up only while in `Attempting`. Once it commits to a
backend, the rest of the list is not used.

Why ordered candidates separate routing from the failover state machine:

* Routing answers "which backends could serve this, in what order, and why". It is a pure
  function of the current snapshot, so it is deterministic and verifiable.
* Failover answers "what happens after an attempt fails". That is inherently sequential:
  it depends on how many attempts have happened, whether a commit has occurred, and
  whether the circuit breaker, retry budget or timeout allow another try. Those are
  state-machine facts, not snapshot facts.
* If a router picked one backend and owned failover, every router would reimplement the
  same retry loop, and the commit invariant ("once `Committed`, the backend never
  changes") would be per-router code instead of core code. Ordering decouples them: the
  state machine consumes the list the same way regardless of which router produced it.

A router sees eligible backends only. Before it runs, the core leaves out every backend
that policy does not permit (ADR-0004), that is unavailable, that is known to lack the
context length the request needs or the tool an MCP call names (ADR-0008), or that does
not serve the request's protocol or model. The tools a chat
request defines are not checked: the client runs them. These checks do not depend on
the router: exactly one router runs per request, so a check that lived in one of them
would be missing from the others, and least-in-flight would offer an idle backend that
cannot serve the request.

Built-in routers:

* static priority: order backends by a configured priority list
* least-latency: order by exponential weighted moving average (EWMA) latency, with
  backends that have not been observed yet first, so that each one gets tried
* least-in-flight: order by the number of requests switchman has open on each backend, so
  concurrent requests spread out. It is the only built-in that balances load: the others
  give requests that arrive together the same first candidate
* cost-aware: order by token cost, using the cost data the protocol layer supplies
* capability match: put backends known to have the required capability first (for
  example, an MCP backend whose tool listing contains the called tool), ahead of
  backends whose capability is unknown

The pluggability mechanism is a trait implemented by these built-ins and registered as
trait objects in the binary. WASM and a config DSL were considered and rejected below;
compiled-in trait implementations are recommended first.

### Consequences

* Good, because routing is a pure, synchronous function in `switchman-core`, so it can be
  verified with Verus. It is not verified yet: only the failover state machine (ADR-0002)
  carries proofs today, and no router has been written.
* Good, because the failover state machine is written once and exercised identically for
  every router.
* Bad, because adding a new routing strategy requires rebuilding the binary; there is no
  runtime hot-swap.
* Bad, because routers see only what the request view, labels and snapshot carry;
  a router that needs richer input forces those structures to grow.
* Bad, because a pure router cannot reserve a backend. For least-in-flight the shell has to
  take the snapshot, call the router and count the chosen backend as one step, or
  simultaneous requests all read the same counts.

### Confirmation

Confirmed by SPEC-0001 (request-routing). Tests assert that each built-in returns a
total order over candidates for a fixed snapshot, that the same input produces the same
order, that no built-in returns a backend that was left out as ineligible, and that the
state machine walks any order without violating the commit invariant.

## Pros and Cons of the Options

### A pure router returning an ordered candidate list, compiled-in trait implementations

The router is a pure function over (request view, labels, snapshot by value). Built-ins are compiled in; the binary registers them as trait objects.

* Good, because purity keeps the router in the decision core, where Verus can check it
  (ADR-0001).
* Good, because the ordered list composes naturally with the ADR-0002 state machine:
  failover is "move to the next candidate", not router-private logic.
* Good, because trait objects registered in the binary need no loader, sandbox or ABI
  boundary; a restart applies config, consistent with the 12-factor stance.
* Bad, because new strategies need a rebuild.

### Routers that pick one backend and own failover

Each router returns a single backend and manages its own retries.

* Good, because each router controls its full behavior, including how many retries it
  wants per backend.
* Bad, because the retry loop is then duplicated per router and the commit invariant
  becomes per-router code.
* Bad, because "pick one and own failover" collides with the state machine: two owners of
  "what happens after a failed attempt" invites divergent behavior between routers.

### WASM plugins loaded at runtime

Routers ship as WASM modules loaded at startup or on demand.

* Good, because users can add strategies without rebuilding.
* Bad, because a WASM boundary means an ABI, a sandbox and a second failure mode at load
  time, all of which a single-binary homelab tool must then operate and debug.
* Bad, because passing the request view, labels and snapshot across the boundary forces
  serializable stand-ins instead of the core's real types.

### A routing DSL in the config file

Routing rules expressed in a small language inside the TOML config.

* Good, because users edit one file and restart, with no code at all.
* Bad, because a custom DSL means switchman owns a parser and an error surface; the brief
  already rejected custom DSLs for policy for the same reason, and CEL covers policy
  without one (ADR-0004).
* Bad, because EWMA-style stateful ordering is awkward to express declaratively.

## Architecture Diagram

```mermaid
flowchart LR
    POL[backends permitted by policy] --> EL[eligible backends<br/>with their snapshot:<br/>permitted, available,<br/>not known to lack a capability]
    S[health, latency and<br/>in-flight snapshot<br/>passed by value] --> EL
    RV[request view] --> EL
    EL --> R
    RV --> R[router trait impl<br/>static priority / least-latency<br/>least-in-flight / cost-aware<br/>capability match]
    L[labels<br/>from classifiers] --> R
    R -->|ordered candidates<br/>backend + reason| SM[failover state machine]
    SM -->|Routing| SM
    SM -->|"Attempting(n): try next candidate<br/>or give up"| SM
    SM -->|"Committed(backend)"| OUT[stream to client]
```

## More Information

* ADR-0001: pure decision core behind a thin async shell (this router lives in the core).
* ADR-0002: failover only before commit (the state machine this list feeds).
* SPEC-0001 implements this decision.
