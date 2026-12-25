---
status: proposed
date: 2026-12-25
decision-makers: [joestump]
---

# ADR-0004: CEL policy over labels and request metadata, never content

## Context and Problem Statement

switchman needs a policy layer: who may use which model, with which tools, at
which cost. The policy is written by a homelab user in a config file. Which
language is it written in, and what may an expression see? The second question
matters most: an expression engine that can read message content makes every
policy a content filter and every expression a privacy and cost risk.

## Decision Drivers

* The language must be small enough to learn from one example and safe to put in
  a config file: non-Turing-complete, bounded.
* Policy must not see message content; only the classifier layer does (ADR-0006).
* A crash or timeout in policy must deny, never allow.
* CEL is already known from Kubernetes and Envoy, and the stack is decided:
  [`cel-interpreter`](https://crates.io/crates/cel-interpreter) 0.10.

## Considered Options

* CEL via `cel-interpreter`
* Rego
* Cedar
* A custom DSL

## Decision Outcome

Chosen option: "CEL via `cel-interpreter`", because it is a bounded, familiar
expression language with a pure evaluation function that fits the decision core.

### What an expression sees

Policy evaluates over two things and nothing else:

* **Request view**: the content-free summary of the request: model, stream flag,
  tool names, message roles and message count, token estimate, auth identity and
  selected headers.
* **Labels**: the classifiers' output.

Message content never reaches the policy evaluator. This is a type-level split in
the core: the request view has no field for content, and policy takes the view
and the labels by value.

### Outcomes and fail-closed behaviour

An expression yields one of:

* `allow`
* `deny`, with a reason string that is traced and returned to the client
* `error`: the expression raised, hit its deadline or returned a value that is
  not a boolean.

`error` is treated as **deny**: policy fails closed. Evaluation runs under a
deadline; an expression that exceeds it yields `error`. With several policies
applicable to a request, any `deny` or `error` denies, and the reasons are
combined.

### Consequences

* Good, because content cannot leak into a policy expression, a trace or a log
  by accident; it is not in the input type.
* Good, because every expression terminates and the language has no state.
* Good, because evaluation is a pure function of (view, labels), so it lives in
  the verified core.
* Bad, because anything that depends on content needs a classifier first, even
  for a simple keyword rule.
* Bad, because the deadline is enforced by switchman, around the call.
  `cel-interpreter` 0.10 has no hook to interrupt an evaluation, so an expression
  that is already running finishes before the deadline is noticed. Terminating is
  not the same as cheap: three nested `all` macros over a 200-element list took
  2 seconds on a laptop.
* Bad, because the interpreter is third-party code the Verus proofs do not cover;
  the core proves only how outcomes are handled, never that an expression is
  correct.

### Confirmation

* The core's policy input type has no content field; review of `switchman-core`.
* Tests in SPEC-0002: an expression that raises denies; an expression that
  exceeds the deadline denies; a non-boolean result denies; an unknown variable
  denies.
* Policy result, and the reason for a deny, are span attributes (ADR-0007).

## Pros and Cons of the Options

### CEL via `cel-interpreter`

[CEL](https://github.com/google/cel-spec) (Common Expression Language) is a
non-Turing-complete expression language. `cel-interpreter` 0.10.0 is a pure Rust
implementation.

* Good, because known from Kubernetes (admission and validation rules) and
  Envoy.
* Good, because an expression is one line: `has(request.auth) && request.auth.team == "family"`.
* Good, because evaluation is a library call with no I/O.
* Bad, because a deadline must be configured and enforced by the caller.
* Bad, because it is a third-party interpreter, not the reference C++ one;
  coverage of the spec and built-ins is the crate's, not Google's.

### Rego

The language of Open Policy Agent.

* Good, because purpose-built for policy, with a mature ecosystem.
* Bad, because it asks for a Datalog mindset (`default allow := false`, rules and
  sets) that is a hurdle for a homelab user with one rule.
* Bad, because the Rust engine ([`regorus`](https://crates.io/crates/regorus))
  is thinner and less used than the Go reference implementation.
* Bad, because data documents and partial evaluation are more machinery than
  this project needs.

### Cedar

The policy language of AWS Verified Permissions.

* Good, because it is designed for authorization, with a policy validator and a
  Rust implementation tested against a formal model.
* Bad, because it is authorization-shaped: principals, actions and resources.
  "Deny if the classifier labels this as code" and "model == x" are not natural
  Cedar policies.
* Bad, because fewer users have met it.

### A custom DSL

Design a small language and write a parser for it.

* Good, because the syntax fits the domain exactly and there is no dependency.
* Bad, because we would own a parser, its error messages, its type checking and
  its safety story.
* Bad, because nobody knows it in advance, unlike CEL.

## Risks

`cel-interpreter` stopped at 0.10.0 in July 2025. The same project now publishes
the interpreter as [`cel`](https://crates.io/crates/cel), at 0.16.1 on 2026-12-25.
The two were run side by side, and the differences matter to a policy that must
fail closed:

| Behaviour | `cel-interpreter` 0.10.0 | `cel` 0.16.1 |
|---|---|---|
| `labels['risk'] != 'high'` when no classifier set `risk` | `true`: an allow rule fails **open** | error: fails closed |
| `labels.risk != 'high'` in the same case | error: fails closed | error: fails closed |
| Compiling a malformed expression such as `a &&` | panics | returns a parse error |
| Stopping a running evaluation | not possible | interrupt handle and iteration budget |

This ADR decides for CEL, not for a crate version. Moving to `cel` before any
policy code is written is recommended and is the maintainer's call. If 0.10 stays,
SPEC-0002 has to reject index access on `labels` at startup.

## Architecture Diagram

```mermaid
flowchart LR
    REQ[Client request] --> PV["Build request view<br/>model, stream, tools, roles, count, tokens, auth, headers"]
    REQ --> CL["Classifiers (async, in shell)<br/>the only layer that sees content"]
    CL --> L[labels]
    PV --> PE["CEL policy evaluation (core)<br/>under a deadline"]
    L --> PE
    PE -- true --> A[allow]
    PE -- false --> D["deny(reason)"]
    PE -- raise, timeout, non-boolean --> E[error]
    E -. fail closed .-> D
    A --> RT[Routing: candidates]
    D --> R403[Return error to client]
```

## More Information

* ADR-0006 defines classifiers and labels; ADR-0005 routing, which receives the
  same request view and labels.
* SPEC-0002 (policy-evaluation) specifies the requirements; SPEC-0003
  (classification) supplies the labels.
* [CEL specification](https://github.com/google/cel-spec)
