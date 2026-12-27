# Design: Policy Evaluation

## Context

[ADR-0004](../../../adrs/ADR-0004-cel-policy-over-labels-never-content.md) chooses CEL,
via the `cel` crate, evaluated over a content-free request view and classifier
labels. [SPEC-0002](spec.md) specifies the outcomes, the fail-closed rule, the deadline,
the backend list and the startup checks. The evaluation function sits in the pure
decision core (ADR-0001); the shell compiles the policy and owns the clock.

Checked facts the design relies on, measured on `cel` 0.16.1:

- `Program::compile` returns an error on malformed input (`a &&`, `1 +`, `labels[`) and
  does not panic.
- `labels.key` and `labels['key']` both raise an error when the key is missing.
  `has(labels.key)` and `'key' in labels` are the guards.
- `Context::set_interrupt` stops a running list macro; nothing polls the handle outside
  one.
- `Program::expression()` exposes the syntax tree.

## Goals / Non-Goals

### Goals

- One pure function: (compiled policy, request view, labels, configured backend names) to
  outcome.
- Content unreachable by construction, not by convention.
- Mistakes surface at startup, not on a live request.
- A dry-run that uses the exact server code path.

### Non-Goals

- Multiple users or per-identity policy files.
- Rule engines with ordering between rules (first-match chains).
- Policy changes without restart.

## Decisions

### One policy object, three optional CEL expressions

**Choice**: a policy is named expressions: `allow` (bool, default `true`), `reason`
(string, default `"denied by policy"`) and `backends` (list of backend names, optional),
plus the `label` declarations. No rule chain.

**Rationale**: a single boolean plus a backend list is enough for a homelab, and
"deny wins" is trivial when there is only one allow expression. The reason is a separate
expression so it can cite the values that triggered the denial.

**Alternatives considered**:
- Ordered rules with `when` and `effect`: rejected, ordering semantics and shadowing
  cost more than they give one user.
- A separate expression to pin one backend: rejected, a list of one does it.

### Policy limits the backends before routing

**Choice**: `backends` reads `request` and `labels` like every other expression and returns
the names a request may use. The core checks that each name is configured and appears once,
and passes the set to the eligibility step of [SPEC-0001](../request-routing/spec.md).

**Rationale**: [ADR-0004](../../../adrs/ADR-0004-cel-policy-over-labels-never-content.md)
gives policy two inputs and runs it before routing. Returning names needs no third input:
`labels.topic == 'code' ? ['b', 'c'] : ['a', 'b', 'c']` evaluates to a list on `cel`
0.16.1. The router then balances over exactly the backends that remain.

**Alternatives considered**:
- `candidates` as a third input, evaluated after routing: rejected. It breaks the input rule
  of ADR-0004, splits policy into a part before and a part after routing, and unbalances
  least-in-flight (24 and 8 instead of 16 and 16 in the model described in SPEC-0001's
  [design](../request-routing/design.md)).
- A list whose order overrides the router: rejected, the order would have two owners. A
  router already receives the labels and can order by them.
- Custom CEL functions that change a list: rejected, custom functions widen the language
  and are not verified.

### Startup check walks the syntax tree against a declared set

**Choice**: at startup the shell compiles every expression and walks its syntax tree.
It compares each root with `request` and `labels`, each label key with the declaration
list, and each direct field of `request` with the view definition. `labels.key` and
`labels['key']` are the same key; any other index on `labels` is refused.

**Rationale**: the crate has no static type checker, and `Program::references()` reports
only the roots (`labels`, not `labels.topics`), so it cannot find a typo in a key. The
tree behind `Program::expression()` can. Declaring label keys turns a classifier typo
into a startup error.

### Absent label values

**Choice**: a declared label that no classifier produced reads as an absent value.
Authors guard it with `has(labels.key)`, and an unguarded read yields the `error`
outcome.

**Rationale**: classifiers fail soft ([SPEC-0003](../classification/spec.md)), so
absence is normal and policy must decide what it means. `cel` raises an error for both
`labels.key` and `labels['key']`, so a forgotten guard refuses the request instead of
allowing it.

### Deadline is cooperative, polled inside loops

**Choice**: the shell owns the clock and passes the core an interrupt handle that turns
true at the deadline. The core checks it before and after each expression and before the
backend list is applied, and hands it to `cel`, which polls it on every iteration of a list
macro. The core maps an interrupted evaluation to `deadline_exceeded`. A budget spent on
one expression leaves less for the next.

**Rationale**: only list macros can make a short expression expensive, and those are
where `cel` polls. Three nested `all` over 200 elements ran for 3 s without a handle and
stopped at 10 ms with a 10 ms deadline. `cel` does not let `||` or `&&` absorb an
interruption, so a timeout cannot turn into an allow.

**Alternatives considered**:
- Running evaluation on a dedicated thread and abandoning it on timeout: rejected, it
  would allow a runaway evaluation to keep a core thread and the pure-core rule
  (no threads in the core) would be bent in the shell.
- An iteration budget alone (`RuntimeOptions::with_max_iterations`): deterministic, but it
  limits loops rather than time. It can be added beside the deadline later.

## Architecture

```mermaid
flowchart TD
    A[TOML policy section] -->|startup| C[compile expressions]
    C -->|ParseErrors| X[refuse to start]
    C --> R[references vs declared roots and labels]
    R -->|unknown name| X
    R --> P[compiled Policy]
    P --> E{evaluate per request}
    V[request view, content-free] --> E
    L[labels from SPEC-0003] --> E
    E -->|allow false| D[deny with reason]
    E -->|runtime failure or deadline| Er[error, fail closed]
    E -->|no backends expression| K[allow, every backend permitted]
    E -->|backends returns list| VAL{configured, unique?}
    VAL -->|no| Er
    VAL -->|empty| D
    VAL -->|yes| K2[allow, only the listed backends]
    K --> S[SPEC-0001 eligibility and router]
    K2 --> S
    D --> HTTP[4xx to client, no backend]
    Er --> HTTP
    P -.-> CLI[dry-run subcommand, same core function]
```

The request view and labels are the only edges into evaluation. Message content has no
path to it: the view is built by the protocol adapter, and the only holder of content
besides the adapter is the classifier layer.

## Risks / Trade-offs

- **Cooperative deadline** → a single function call outside a list macro finishes before the deadline is noticed. A regular expression and a substring search over an 8 MiB string took 2.6 ms against a 1 ms deadline. Accepted: the request view holds no content, so its strings are short, and the late result still refuses the request.
- **Dynamic field access in CEL** → a typo inside `request` may surface at run time rather than startup. Mitigation: the shell checks field paths against the view definition; see Open Questions.
- **A mistyped backend name** → names are values, not references, so the startup check cannot see them. The request that evaluates to one is refused, and the dry run finds it before that.
- **Fail closed on a bug** → a broken policy takes the proxy down for requests rather than letting one through. Intended.
- **Reason string returned to clients** → may disclose configuration. Accepted for a single-user proxy; the trace always carries it.

## Migration Plan

Greenfield; nothing to migrate.

## Open Questions

- Field names reached through a macro variable (`request.tools.exists(t, t.nme == 'x')`) are not covered by the startup check and fail closed at run time. Is that enough, or should the check follow macro variables?
- Default deadline value; the configuration specification owns the key, this one fixes only its existence.
