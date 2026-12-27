---
status: proposed
date: 2026-12-25
decision-makers: [joestump]
---

# ADR-0001: Pure decision core behind a thin async shell, verified with Verus

## Context and Problem Statement

switchman routes LLM requests between a client and local backends (vLLM, Ollama,
llama.cpp). Its value is in the decisions it makes: which backend, whether policy
allows the request, when to fail over. Its core workload is an SSE streaming proxy
on `tokio` and `axum`, and no deductive verification tool checks that code. How do
we get proofs for the logic that matters instead of spreading unverified code
everywhere?

## Decision Drivers

* Routing, policy and failover mistakes are silent: a wrong backend or a duplicated
  stream looks like a normal response.
* One verification tool. The maintainer explicitly rejected three or four tools, one
  per layer.
* A homelab project: one maintainer, small dependency budget, CI in `rust:1.96`.
* The shell is where the mechanical work lives (read bytes, write bytes), and it is
  the part tools cannot check.

## Considered Options

* One tool (Verus) on a pure decision core, a thin async shell around it
* A different tool per layer (Verus, Kani, Loom, Stateright)
* Lean 4 for the decision core
* TLA+ or Stateright design specs only, no code proofs

## Decision Outcome

Chosen option: "One tool (Verus) on a pure decision core", because it puts every
surface that matters inside one verifier and reduces the rest to mechanical glue.

Everything that decides lives in the crate `switchman-core`: pure, synchronous
functions, no I/O, no trait objects that return futures. The async `switchman`
binary reads bytes, calls the core with plain values, and writes bytes. Time,
network and randomness enter the core as arguments (a health and latency snapshot
passed by value, a clock reading), never as effects.

Verification is Verus, pinned to the weekly release `release/0.2026.12.20.7c69201`.
Rolling releases are not used: Verus deletes a rolling archive when the next one ships,
and CI could then no longer download it.

Functions carry preconditions, postconditions and invariants where the proof pays
for itself (the failover state machine, policy outcome composition); the rest of
the core is held to the discipline by the crate boundary and plain tests. The
failover state machine is the only part proven so far. The router and policy code
does not exist yet, and being in the core makes it provable, not proven.

### What Verus cannot cover

* `async`, `tokio` and `axum`: the shell is not verified. An open Verus issue
  records tracked types being dropped from `Future` opaque impls across crates, so
  even proof-carrying futures crossing crate boundaries are not reliable today.
* The toolchain: the pinned release ships binaries for x86-linux and arm64-macos
  and pins Rust `1.100.1`, while the workspace builds on `1.96`. Verification is a
  separate job from `make lint` and `make test`, not part of them.
* The classifiers and protocol clients (`rmcp`, `a2a-client-lf`, HTTP): they do
  I/O, so they live in the shell and are unverified.

### What is given up

* Proof effort on the shell. The shell is kept thin enough to review by eye.
* Proofs of liveness or timing. Deadlines, the circuit breaker's decay and the
  retry budget can be verified as pure functions of their inputs, not as real-time
  behaviour. Of these, only the retry budget is proven today.
* A single toolchain. Contributors who want to run the proofs install a second one.

### Consequences

* Good, because one verifier and one proof language can cover routing, policy
  outcome handling and failover.
* Good, because the core's tests are plain synchronous tests: no runtime, no
  timeouts, deterministic.
* Good, because the shell is replaceable without touching a proof.
* Bad, because the proof boundary is also an API boundary: everything the core
  needs must be passed in as values, which makes signatures wider.
* Bad, because async code in the core is forbidden, so anything inherently
  concurrent (a classifier call, an upstream request) is forced into the shell.
* Neutral, because Kani remains an acceptable later downgrade if Verus's toolchain
  pin becomes unusable; Kani is weaker and, per its docs, also does not verify
  concurrent code.

### Confirmation

* `switchman-core` has no dependency on `tokio`, `axum`, `reqwest` or any I/O crate;
  its `Cargo.toml` is checked in review.
* The failover state machine (ADR-0002) carries Verus specifications of its
  invariant.
* A CI job on the pinned Verus release verifies the core. It is advisory until
  branch protection requires it.

## Pros and Cons of the Options

### One tool (Verus) on a pure decision core

[Verus](https://github.com/verus-lang/verus) checks Rust code directly, with
pre and postconditions written next to the functions.

* Good, because the proof is about the binary's actual code, not a model of it.
* Good, because one language and one tool.
* Good, because the discipline (pure core, thin shell) pays off even where there
  is no proof yet.
* Bad, because the pinned toolchain diverges from the build toolchain.
* Bad, because the async shell is and stays unverified.

### A different tool per layer

Verus on the core, [Kani](https://crates.io/crates/kani-verifier) on unsafe or
bit-level code, [Loom](https://crates.io/crates/loom) for interleavings,
[Stateright](https://crates.io/crates/stateright) for protocol models.

* Good, because each tool does what it is best at.
* Bad, because four tools mean four toolchains or checkers, four sets of
  annotations and four things for a contributor to install.
* Bad, because the seams between the tools are themselves unverified.
* Bad, because it was explicitly rejected by the maintainer.

### Lean 4

Write the decision core as a Lean 4 program, prove it, extract or bind to Rust.

* Good, because its proof language is the strongest option listed.
* Bad, because it proves a model, not the Rust binary; the binding (FFI, extracted
  code) is unverified.
* Bad, because it adds a second language and a second build to a one-binary tool.

### TLA+ or Stateright design specs only

Model the system before coding: Stateright's `Model` trait (`init_states`,
`actions`, `next_state`, `properties`) or a TLA+ spec, with no code proofs.

* Good, because design errors (a failover that duplicates a stream) are found
  before any code exists.
* Good, because it has no toolchain impact.
* Bad, because nothing ties the spec to the implementation; the code can drift.
* Bad, because it cannot state per-function invariants in the code itself.

## Architecture Diagram

```mermaid
flowchart LR
    subgraph shell["switchman binary (unverified: tokio, axum)"]
        H[HTTP and SSE adapters] --> CL[Classifiers: async, see content]
        H --> RV["Build request view, labels, snapshot"]
        RV --> C
        C --> UP[Upstream attempt]
    end
    subgraph core["switchman-core (pure, sync, no I/O)"]
        R[Router: candidates] --> SM[Failover state machine]
        P[CEL policy: allow, deny, error] --> SM
    end
    C[Core calls] --> R
    C --> P
    V[Verus, pinned release] -. proven today .-> SM
```

## More Information

* ADR-0002 extends this decision: the failover state machine is the first part of
  the core to be verified.
* SPEC-0001 (request-routing) and SPEC-0002 (policy-evaluation) specify the core
  functions described here.
* [Verus on GitHub](https://github.com/verus-lang/verus)
