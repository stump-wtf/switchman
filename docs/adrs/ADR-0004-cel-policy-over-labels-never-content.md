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
  the [`cel`](https://crates.io/crates/cel) crate, 0.16.1.

## Considered Options

* CEL via `cel`
* Rego
* Cedar
* A custom DSL

## Decision Outcome

Chosen option: "CEL via `cel`", because it is a bounded, familiar
expression language with a pure evaluation function that fits the decision core.

### What an expression sees

Policy evaluates over two things and nothing else:

* **Request view**: the content-free summary of the request: protocol and method, the
  model, agent, MCP server or tool it names, stream flag, tool names, message roles and
  message count, token estimate, auth identity and selected headers. A field that the
  protocol does not have is absent, and reading it without a `has()` guard is an `error`.
* **Labels**: the classifiers' output.

Message content never reaches the policy evaluator. This is a type-level split in
the core: the request view has no field for content, and policy takes the view
and the labels by value.

### Outcomes and fail-closed behaviour

An expression yields one of:

* `allow`
* `deny`, with a reason string that is traced and returned to the client
* `error`: the expression raised, hit its deadline or returned a value of the
  wrong type.

`error` is treated as **deny**: policy fails closed. Evaluation runs under a
deadline; an expression that exceeds it yields `error`. With several policies
applicable to a request, any `deny` or `error` denies, and the reasons are
combined.

### Limiting backends

A policy may also name the backends a request is allowed to use, with a second
expression over the same two inputs, for example
`has(labels.topic) && labels.topic == 'code' ? ['gpu'] : ['gpu', 'cpu']`. Policy runs
before routing, so the expression limits and does not order: the order belongs to the
router (ADR-0005). A name that is not a configured backend is an `error`, and an empty
list is a `deny`.

### Consequences

* Good, because content cannot leak into a policy expression, a trace or a log
  by accident; it is not in the input type.
* Good, because every expression terminates and the language has no state.
* Good, because evaluation is a pure function of (view, labels), so it lives in
  the decision core.
* Bad, because anything that depends on content needs a classifier first, even
  for a simple keyword rule.
* Bad, because terminating is not the same as cheap: three nested `all` macros over
  a 200-element list ran for 3 seconds on a laptop. The shell therefore passes in an
  interrupt handle that `cel` polls on every loop iteration; with a 10 ms deadline
  the same expression stopped at 10 ms. The deadline stays cooperative: a single
  function call outside a loop finishes before it is noticed.
* Bad, because the interpreter is third-party code that Verus proofs cannot cover;
  the core can prove how outcomes are handled, never that an expression is correct.

### Confirmation

* The core's policy input type has no content field; review of `switchman-core`.
* Tests in SPEC-0002: an expression that raises denies; an expression that
  exceeds the deadline denies; a result of the wrong type denies; an unknown
  variable denies; an unknown backend name denies.
* Policy result, and the reason for a deny, are span attributes (ADR-0007).

## Pros and Cons of the Options

### CEL via `cel`

[CEL](https://github.com/google/cel-spec) (Common Expression Language) is a
non-Turing-complete expression language. `cel` 0.16.1 is a pure Rust implementation.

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

## Why `cel` and not `cel-interpreter`

They are the same project: `cel-interpreter` stopped at 0.10.0 in July 2025 and `cel`
continues it. The two were run side by side on 2026-12-25, and the differences matter
to a policy that must fail closed:

| Behaviour | `cel-interpreter` 0.10.0 | `cel` 0.16.1 |
|---|---|---|
| `labels['risk'] != 'high'` when no classifier set `risk` | `true`: an allow rule fails **open** | error: fails closed |
| `labels.risk != 'high'` in the same case | error: fails closed | error: fails closed |
| Compiling a malformed expression such as `a &&` | panics | returns a parse error |
| Stopping a running evaluation | not possible | interrupt handle and iteration budget |

## Risks

`cel` is not at 1.0 and had four breaking minor releases in 2026 (0.13 to 0.16). Pin the
exact version, and keep the rows of the table above as tests so that an upgrade cannot
bring back a policy that fails open.

## Architecture Diagram

```mermaid
flowchart LR
    REQ[Client request] --> PV["Build request view<br/>protocol, model, agent, server, tools, roles, count, tokens, auth, headers"]
    REQ --> CL["Classifiers (async, in shell)<br/>the only layer that sees content"]
    CL --> L[labels]
    PV --> PE["CEL policy evaluation (core)<br/>under a deadline"]
    L --> PE
    PE -- true --> A[allow]
    PE -- false --> D["deny(reason)"]
    PE -- raise, timeout, non-boolean --> E[error]
    E -. fail closed .-> D
    A -->|permitted backends| RT[Routing: ordered candidates]
    D --> R403[Return error to client]
```

## More Information

* ADR-0006 defines classifiers and labels; ADR-0005 routing, which receives the
  same request view and labels.
* SPEC-0002 (policy-evaluation) specifies the requirements; SPEC-0003
  (classification) supplies the labels.
* [CEL specification](https://github.com/google/cel-spec)
