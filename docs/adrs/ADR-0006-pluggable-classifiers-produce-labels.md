---
status: proposed
date: 2026-12-25
decision-makers: [joestump]
related: [ADR-0004]
---

# ADR-0006: Pluggable classifiers turn content into labels

## Context and Problem Statement

Policy evaluates over the request view plus classifier labels and never sees message
content (ADR-0004), and routing consumes the same labels. Something has to read the
actual message content and turn it into labels. The question is where that something
lives, how pluggable it is, and what its output contract looks like.

## Decision Drivers

* Content touches only one layer; every other layer (policy, routing, tracing) works
  from the content-free request view and labels.
* Classification can be expensive: embedding models, small local models, or remote
  endpoints are all plausible, so classification is async.
* The decision core is pure and synchronous with no trait objects returning futures
  (ADR-0001), so async classification cannot live there.
* Labels are the join point: policy (CEL) and routers both consume them, so their shape
  matters to more than one consumer.

## Considered Options

* A classifier trait producing labels, async, living in the binary outside the core
* Routing on raw content inside the router or policy layer
* One hard-coded heuristic
* No classifier layer at all

## Decision Outcome

Chosen option: "a classifier trait producing labels, the only layer that sees content",
because it makes content a private detail of one layer and gives policy and routing a
single, stable output contract.

A classifier sees message content and emits labels. It is the only layer that touches
content. It is async and lives in the binary, outside the decision core: the shell runs
classifiers concurrently where useful, collects their labels, and hands the labels plus
the request view to the core, which stays pure and synchronous.

Candidate built-ins:

* keyword/rule: match patterns over roles and text, emit labels for matches
* embedding similarity: embed the request, compare against stored label exemplars
* a local small model: run a small on-device model to produce labels
* a remote endpoint: call an external classification service

All four fit the same trait: input is content from the request, output is labels. They
can be combined, and a deployment can run none of them, in which case policy and routing
see an empty label set.

Why not route or classify on raw content elsewhere: keeping content handling in one
layer means the request view can stay genuinely content-free, CEL expressions stay
bounded and inspectable, and swapping classification strategies (rules to embeddings to
a small model) does not touch policy or routing code.

### Consequences

* Good, because classification strategy is pluggable without changing policy or routing.
* Good, because the async cost of classification is contained in the shell; the core
  stays pure and verifiable.
* Good, because labels give tracing (ADR-0007) a compact record of what classifiers
  decided.
* Bad, because label naming becomes a de facto contract between classifiers, policy
  expressions and routers; renames are breaking changes.
* Bad, because content-dependent behavior is invisible to anyone reading only the
  request view or a CEL expression.

### Confirmation

Confirmed by SPEC-0003 (classification). Tests assert the label contract: each
built-in maps fixed content to expected labels, and policy evaluation over the same
request view plus labels is deterministic.

## Pros and Cons of the Options

### A classifier trait producing labels

An async trait in the binary; built-ins for keyword/rule, embedding similarity, a local
small model and a remote endpoint; labels flow to policy and routing.

* Good, because one layer owns content, so the content-free guarantee of the request view
  and CEL policy is structural, not a convention.
* Good, because async classifiers compose: the shell can run several and merge labels.
* Good, because new classifiers are just trait impls registered in the binary, matching
  the compiled-in approach used for routers (ADR-0005).
* Bad, because label schemas need care to stay a stable contract.

### Routing on raw content inside the router or policy layer

Routers and CEL expressions read message content directly.

* Good, because there is one fewer layer and no label indirection.
* Bad, because every consumer of content re-implements content inspection, and the
  request view stops being content-free by implication.
* Bad, because CEL expressions over raw text get long, opaque and hard to audit, which
  is exactly what the bounded policy language was chosen to avoid.

### One hard-coded heuristic

A single built-in heuristic, not pluggable.

* Good, because the simplest possible thing: no trait, no registration, no config.
* Bad, because homelab needs differ (moderation vs. capability tagging vs. cost hints)
  and one heuristic cannot serve them.
* Bad, because changing it means a code change with no path to embedders or remote
  services.

### No classifier layer

Skip classification; policy and routing see only the request view.

* Good, because zero moving parts and zero latency added.
* Bad, because content-derived decisions (for example, "this request needs a
  tool-capable backend" inferred from the conversation) have nowhere to live.
* Bad, because it discards the fourth pillar of the project: a pluggable classifier
  layer.

## Architecture Diagram

```mermaid
flowchart LR
    REQ[request with content] --> CL[classifier trait, async, in the binary]
    CL --> B1[keyword/rule]
    CL --> B2[embedding similarity]
    CL --> B3[local small model]
    CL --> B4[remote endpoint]
    B1 --> LAB[labels]
    B2 --> LAB
    B3 --> LAB
    B4 --> LAB
    REQ --> RV[request view<br/>content-free]
    RV --> CORE[decision core<br/>pure, synchronous]
    LAB --> CORE
    CORE --> POL[CEL policy: allow / deny / error]
    CORE --> RT[routers: ordered candidates]
```

## More Information

* ADR-0004: CEL policy over labels and request metadata, never content (labels are its
  input).
* ADR-0005: pluggable routing returns an ordered candidate list (routers consume the
  same labels).
* SPEC-0003 implements this decision.
