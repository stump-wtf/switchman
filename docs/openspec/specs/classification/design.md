# Design: Classification

## Context

[ADR-0006](../../../adrs/ADR-0006-pluggable-classifiers-produce-labels.md) makes
classifiers pluggable and the only layer that touches content. [SPEC-0003](spec.md)
specifies the trait, the merge rule, soft failure, the deadline and the keyword rule
classifier. Classification is async and lives in the shell; the decision core is pure
and synchronous (ADR-0001), so the core sees only the finished label set.

Constraint: content must not leak into the core, the trace or a label value. This is
enforced by types where possible and by review elsewhere.

## Goals / Non-Goals

### Goals

- One trait every classifier implements.
- Labels as a plain, bounded value type the core can verify over.
- A classifier can slow down or die without affecting the request beyond its labels.
- A concrete, boring keyword classifier that works on day one.

### Non-Goals

- Embedding, local-model and remote classifiers (named, not specified).
- Training, tuning or persistence of classifier state.
- Per-user classifier selection.

## Decisions

### Labels are a map of declared string keys to string values

**Choice**: `Labels` is a map from key to value, both strings, plus an optional
confidence that the core ignores and the trace records. The set of legal keys is
declared in configuration so policy can be checked at startup
([SPEC-0002](../policy-evaluation/spec.md)).

**Rationale**: CEL compares strings naturally, and a closed vocabulary keeps a label
from becoming a smuggled quote of content.

**Alternatives considered**:
- Free-form typed values (numbers, lists): rejected, they widen what policy can
  compute on and complicate the startup check.
- A flat list of tags: rejected, two classifiers would collide on every tag.

### Content is passed as a borrowed, read-only value and dropped before the core runs

**Choice**: the shell parses the request once. Classifiers receive the content parts
by shared reference together with the request view. When all classifiers have
finished or timed out, the content handle goes out of scope and only the request view
and labels are passed on. The upstream request body is the original client bytes,
re-serialized from the parsed request, never a core value.

**Rationale**: the core's types have no content field, so no function there can read
it. Keeping the split at the shell boundary means no "content" type exists in the core
at all.

**Alternatives considered**:
- A content wrapper type with audited accessors in the core: rejected, it would put
  the most sensitive type in the most verified crate for no benefit.

### Classifiers run concurrently; merge is sequential and deterministic

**Choice**: enabled classifiers are spawned together and awaited under their own
deadlines. Results are merged in configuration order, first emitter of a key wins,
and a collision is recorded.

**Rationale**: latency is the sum of none but the slowest classifier, bounded by the
deadline. Merging by configuration order rather than completion order keeps the label
set reproducible for the same input.

**Alternatives considered**:
- Sequential execution in configured order with short-circuit: rejected, it adds the
  latencies and makes the order do double duty as a priority.

### Failure is isolated at the task boundary

**Choice**: each classifier runs in its own task; the await catches errors, a panic
becomes a join error, and both are turned into a per-classifier failure that yields
no labels.

**Rationale**: a classifier is optional enrichment. Refusing the request because an
optional heuristic crashed would be disproportionate; policy can require a label when
it matters and will then deny.

### Keyword rule classifier matches text parts only

**Choice**: rules are configured as name, key, value, keywords and mode (`any`,
`all`), matched case-insensitively against the text content of messages. Tool call
arguments, tool results and system metadata are not scanned.

**Rationale**: text parts are what users write; scanning JSON tool arguments would
produce accidental matches on field names. Substring matching is cheap, needs no
model and is predictable.

**Alternatives considered**:
- Regular expressions: rejected as the first built-in; they are harder to bound in
  time and harder to read. MAY be added as a separate classifier later.
- Word-boundary matching: left as an open question; substring is the current choice.

## Architecture

```mermaid
flowchart LR
    C[Client request body] --> PA[protocol adapter parses]
    PA -->|request view, content-free| RV
    PA -->|content parts, read-only| CL
    subgraph Shell
        CL[classifier trait] --- KW[keyword rules]
        CL -.-> EMB[embedding, later]
        CL -.-> LM[local model, later]
        CL -.-> REM[remote, later, off by default]
        KW --> MG[merge in config order, deadline per task]
    end
    subgraph Decision core
        RV --> RT[router, SPEC-0001]
        LB[Labels] --> RT
        RV --> PO[policy, SPEC-0002]
        LB --> PO
    end
    MG -->|labels only| LB
    KW -.->|failure or timeout| TR[trace, no labels]
```

1. The adapter parses once and builds the request view and the content parts.
2. The shell spawns each enabled classifier with its deadline.
3. Results are merged in configuration order; failures contribute nothing and are
   traced.
4. The content parts are dropped. Routing and policy receive only the view and labels.

## Risks / Trade-offs

- **Total classification latency** → adds up to the deadline to every request even when nothing depends on it. Mitigation: classifiers are opt-in; with none configured the step is free.
- **Keyword rules misfire** → a wrong label steers a request. Mitigation: rules are visible in configuration, dry-run in [SPEC-0002](../policy-evaluation/spec.md) shows the outcome, and the trace records the labels.
- **A label value leaking content** → only by misconfiguration of a rule value, which is static text. A future model-backed classifier MUST emit from a fixed vocabulary.
- **A remote classifier sends content off the host** → off by default and requires explicit configuration.

## Migration Plan

Greenfield; nothing to migrate.

## Open Questions

- Should the keyword classifier support word-boundary matching or per-role matching (user messages only)?
- Should labels carry a confidence, and should policy be able to threshold on it?
- What vocabulary must an embedding or local-model classifier emit from, and who declares it?
- 500 ms is the accepted default deadline, but it is unmeasured for a local small model on modest hardware. Revisit it when such a classifier exists: a classifier that times out yields no labels, and a policy that reads one of them without a guard refuses the request.
