# Design: Policy Evaluation

## Context

[ADR-0004](../../../adrs/ADR-0004-cel-policy-over-labels-never-content.md) chooses CEL,
via `cel-interpreter` 0.10, evaluated over a content-free request view and classifier
labels. [SPEC-0002](spec.md) specifies the outcomes, the fail-closed rule, the deadline,
the rewrite operations and the startup checks. The evaluation function sits in the pure
decision core (ADR-0001); the shell compiles the policy and owns the clock.

Checked facts the design relies on: `cel-interpreter` 0.10.0 exposes
`Program::compile(&str) -> Result<Program, ParseErrors>`, `Program::execute(&Context)`
and `Program::references()`, which reports the variables a program uses. It has no
evaluation cost limit, deadline or cancellation hook. Measured on 0.10.0:

- `Program::compile` panics on some malformed input (`a &&`, `1 +`) instead of
  returning `ParseErrors`. The shell must catch the unwind to report a configuration
  error.
- `labels.key` on a missing key is an error, but `labels['key']` is null. An allow
  expression `labels['risk'] != 'high'` is therefore `true` when `risk` is absent.
- `has(labels.key)` and `'key' in labels` work. The optional form `labels[?'key']` does
  not parse.

## Goals / Non-Goals

### Goals

- One pure function: (compiled policy, request view, labels, candidates) to outcome.
- Content unreachable by construction, not by convention.
- Mistakes surface at startup, not on a live request.
- A dry-run that uses the exact server code path.

### Non-Goals

- Multiple users or per-identity policy files.
- Rule engines with ordering between rules (first-match chains).
- Policy changes without restart.

## Decisions

### One policy object, four optional CEL expressions

**Choice**: a policy is named expressions: `allow` (bool, default `true`), `reason`
(string, default `"denied by policy"`), `route` (list of backend names, optional) and
`label` declarations. No rule chain.

**Rationale**: a single boolean plus a route expression is enough for a homelab, and
"deny wins" is trivial when there is only one allow expression. The reason is a separate
expression so it can cite the values that triggered the denial.

**Alternatives considered**:
- Ordered rules with `when` and `effect`: rejected, ordering semantics and shadowing
  cost more than they give one user.
- Separate `filter`, `reorder`, `pin` expressions: rejected; three overlapping
  expressions would need precedence rules. One expression returning a validated list
  covers all three operations.

### Rewrite is "return a list of names", validated by the core

**Choice**: `route` returns a list of strings. The core checks membership and
uniqueness, maps names back to candidates (keeping each candidate's original reason
plus a `policy` marker) and refuses anything else.

**Rationale**: CEL list comprehensions (`candidates.filter(...)`) already express
filter, reorder and pin. Helper functions would need registration, which this
specification forbids. Validation in the core is a pure function Verus can check.

**Alternatives considered**:
- Mutation through custom CEL functions: rejected, custom functions widen the
  language and are not verified.

### Startup check uses `references()` against a declared set

**Choice**: at startup every expression is compiled and its referenced variables are
compared with the declared roots and label keys. CEL resolves fields dynamically at
run time, so a field check on the typed view is done by the shell against the view
definition, and unknown label keys against the declaration list.

**Rationale**: CEL has no static type checker in this crate; `references()` is the
hook that exists. Declaring label keys turns a classifier typo into a startup error.

### Absent label values

**Choice**: a declared label that no classifier produced reads as an absent value.
Authors guard it with `has(labels.key)`, and an unguarded read yields the `error`
outcome.

**Rationale**: classifiers fail soft ([SPEC-0003](../classification/spec.md)), so
absence is normal and policy must decide what it means. On 0.10.0 only field access
(`labels.key`) gives the `error` outcome. Index access gives null and can fail open, so
with that version the startup check must reject index access on `labels`. The renamed
crate `cel` 0.16.1 raises an error for both forms.

### Deadline is cooperative, measured by the shell

**Choice**: evaluation is pure and synchronous, so the core cannot be interrupted. The
shell records the start time, runs evaluation, and the core compares an injected
`now` reading against the deadline before and after each expression and before the
rewrite is applied. A budget spent on one expression leaves less for the next.

**Rationale**: without a cancellation hook in the crate, a hard stop mid-expression is
not available; the cooperative check bounds the number of expressions run past the
deadline to at most one.

**Alternatives considered**:
- Running evaluation on a dedicated thread and abandoning it on timeout: rejected, it
  would allow a runaway evaluation to keep a core thread and the pure-core rule
  (no threads in the core) would be bent in the shell.
- A per-expression instruction or cost limit: not available in the crate as documented.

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
    E -->|no route expression| K[allow, candidates unchanged]
    E -->|route returns list| VAL{valid subset, unique?}
    VAL -->|no| Er
    VAL -->|empty| D
    VAL -->|yes| K2[allow, rewritten candidates]
    K --> S[SPEC-0001 state machine]
    K2 --> S
    D --> HTTP[4xx to client, no backend]
    Er --> HTTP
    P -.-> CLI[dry-run subcommand, same core function]
```

The request view and labels are the only edges into evaluation. Message content has no
path to it: the view is built by the protocol adapter, and the only holder of content
besides the adapter is the classifier layer.

## Risks / Trade-offs

- **Cooperative deadline** → one expression can run past the deadline, by seconds if it nests list macros (three nested `all` over 200 elements took 2 s). Mitigation: expressions are short and user-authored; the deadline still refuses the request.
- **Dynamic field access in CEL** → a typo inside `request` may surface at run time rather than startup. Mitigation: the shell checks field paths against the view definition; see Open Questions.
- **Fail closed on a bug** → a broken policy takes the proxy down for requests rather than letting one through. Intended.
- **Reason string returned to clients** → may disclose configuration. Accepted for a single-user proxy; the trace always carries it.

## Migration Plan

Greenfield; nothing to migrate.

## Open Questions

- Should switchman use `cel` 0.16.1, the renamed successor of `cel-interpreter`? It raises an error on a missing key in both access forms, returns a parse error where 0.10.0 panics, and has an interrupt handle that would allow a hard deadline. See the risks in [ADR-0004](../../../adrs/ADR-0004-cel-policy-over-labels-never-content.md).
- Do policies rewrite the candidate list at all? ADR-0004 gives policy two inputs, `request` and `labels`, and evaluates it before routing. The rewrite operations need the candidate names in scope (`candidates.filter(...)`) and a list that already exists, so policy would have to run after routing. Either `candidates` becomes a third input for the `route` expression only, or the rewrite operations go.
- Can field paths inside `request` be checked statically at startup, given dynamic resolution, or must the view be exposed as a map built from a fixed key list?
- Is the cooperative deadline sufficient, or should evaluation move to a dedicated cancellable task in the shell at the cost of a core thread?
- Default deadline value; the configuration specification owns the key, this one fixes only its existence.
