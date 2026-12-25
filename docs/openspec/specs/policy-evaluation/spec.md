---
status: draft
date: 2026-12-25
implements: [ADR-0004]
requires: [SPEC-0003]
---

# SPEC-0002: Policy Evaluation

## Graph Edges

- **Implements:** [ADR-0004](../../../adrs/ADR-0004-cel-policy-over-labels-never-content.md): CEL policy over labels and request metadata, never content
- **Requires:** [SPEC-0003](../classification/spec.md): classification produces the labels policy reads

## Overview

Policy evaluation is the single place where a request is allowed, denied, or steered to
specific backends. A policy is a set of Common Expression Language (CEL) expressions,
evaluated with the `cel` crate over the content-free **request view** and
the classifier **labels** (ADR-0004). It runs before any backend is contacted. Its
output is an allow or deny decision plus an optional rewrite of the candidate list that
[SPEC-0001](../request-routing/spec.md) consumes. Evaluation is a pure, synchronous
function in the decision core; the shell compiles the policy at startup and enforces
the deadline.

## Requirements

### Requirement: CEL over Request View and Labels

A policy SHALL be written in CEL. Its only inputs SHALL be two bound values: `request`
(the request view: model, stream flag, tool names, message roles and count, token
estimate, auth identity, selected headers) and `labels` (the classifier output). The
policy MAY reference no other request-derived value. Custom functions MUST NOT be
registered.

#### Scenario: Deny a large non-streaming request

- **WHEN** the policy is `!(request.stream == false && request.token_estimate > 8000)` as its allow expression and the request has 9000 estimated tokens with streaming off
- **THEN** the outcome is deny

### Requirement: Message Content Never in Scope

The request view type SHALL NOT contain message text, tool definitions' bodies or any
other content field. Message roles MAY be exposed as a list of strings. Policy
expressions MUST NOT be able to reach message content by any path. Startup SHALL fail
when an expression references a variable other than `request` or `labels`.

#### Scenario: Expression names messages

- **WHEN** the configuration contains an expression reading `request.messages[0].content`
- **THEN** startup fails with a configuration error naming the unknown field

### Requirement: Outcomes

Evaluation SHALL produce exactly one of three outcomes: `allow`, `deny` with a
non-empty reason string, or `error` with a non-empty detail string. The reason and
detail MUST be recorded on the trace and the reason SHOULD be safe to return to the
client.

#### Scenario: Deny carries a reason

- **WHEN** the allow expression evaluates to `false` and the reason expression yields `"tools not permitted for this identity"`
- **THEN** the outcome is deny with that reason and no backend is contacted

### Requirement: Fail Closed

An `error` outcome (a runtime failure such as a type mismatch, a missing label value
or an exceeded deadline) SHALL be treated as a denial. The client MUST receive an
error response and no backend MAY be contacted. The error detail MUST be recorded.

#### Scenario: Type mismatch at run time

- **WHEN** an expression orders a string label against an integer (`labels.topic > 1`)
- **THEN** the outcome is error, the request is refused and the detail is recorded on the trace

#### Scenario: Missing label in an allow rule

- **WHEN** the allow expression is `labels['risk'] != 'high'` and no classifier produced the declared label `risk`
- **THEN** the outcome is error and the request is refused, as it is for `labels.risk != 'high'`

#### Scenario: Equality across types is not an error

- **WHEN** an expression tests a string label for equality with an integer (`labels.topic == 1`)
- **THEN** the comparison is `false`, as CEL defines it, and evaluation continues

### Requirement: Evaluation Deadline

Each evaluation SHALL run under a configured deadline. When the deadline passes before
evaluation completes, the outcome SHALL be `error` with detail `deadline_exceeded`,
and the request SHALL be refused. A new evaluation MUST start with a full budget.

The deadline is cooperative. It SHALL be checked before and after each expression and on
every iteration of a list macro inside one. An expression stopped this way SHALL yield
`error` even when another operand of `||` or `&&` would decide the result.

#### Scenario: Deadline passes

- **WHEN** evaluation has not completed when the deadline elapses
- **THEN** the request is refused with detail `deadline_exceeded` and no backend is contacted

#### Scenario: Deadline passes inside one expression

- **WHEN** the allow expression nests list macros that would run for seconds and the deadline is 10 ms
- **THEN** evaluation stops at the deadline instead of finishing the expression, and the request is refused with detail `deadline_exceeded`

### Requirement: Candidate List Rewrite Operations

A policy MAY rewrite the candidate list only through three well-defined operations,
each expressed as a CEL expression that returns a list of backend names drawn from the
incoming candidates:

- **filter**: return a subset of the candidates, in any order.
- **reorder**: return all candidates in a different order.
- **pin**: return exactly one candidate.

The result MUST be validated by the core: every returned name MUST be in the incoming
list, and no name MAY appear twice. A result that fails validation SHALL produce the
`error` outcome. A backend the router did not offer MUST NOT be added by policy. When
the result is an empty list, the request SHALL be refused with a terminal error and
no attempt made.

#### Scenario: Filter to labeled backends

- **WHEN** candidates are `[a, b]` and the route expression keeps only `b`
- **THEN** the state machine receives `[b]`

#### Scenario: Pin a backend the router did not offer

- **WHEN** the route expression returns `["c"]` and `c` is not a candidate
- **THEN** the outcome is `error` and the request is refused

#### Scenario: Deny wins over rewrite

- **WHEN** the allow expression is false and the route expression returns a valid list
- **THEN** the outcome is deny and the rewritten list is discarded

### Requirement: Unknown Label Is a Startup Error

Label keys SHALL be declared in configuration before they can be used. At startup the
shell MUST compile every expression and check each variable, label key and request field
it references against the declared set. An index on `labels` that is not a string literal
cannot be checked and SHALL fail startup too. An expression referencing an undeclared label key, an unknown field or a
wrong type SHALL fail startup with the expression and the offending name in the error.
Such a mistake MUST NOT be detected first at request time.

#### Scenario: Typo in a label key

- **WHEN** an expression reads `labels.topics` and only `topic` is declared
- **THEN** startup fails naming `labels.topics`

#### Scenario: Label key computed at run time

- **WHEN** an expression reads `labels[request.model]`
- **THEN** startup fails naming the expression

#### Scenario: Runtime value absent

- **WHEN** a declared label was not produced for this request and the expression reads it
- **THEN** the label reads as absent, which the expression MUST handle, and an unhandled absent value yields the `error` outcome

### Requirement: Dry-Run Evaluation in the CLI

The binary SHALL provide a CLI subcommand that evaluates the policy against a supplied
request view and labels without contacting any backend and without starting the HTTP
listener. It SHALL print the outcome, the reason or detail, and the resulting candidate
list. It MUST use the same core evaluation function as the server. The flag names are
owned by the configuration specification ([SPEC-0006](../configuration/spec.md)).

#### Scenario: Check a rule before reloading

- **WHEN** the operator runs the dry-run subcommand with a request view where `stream` is true
- **THEN** the command prints `allow` or `deny` with the reason and exits non-zero on deny or error

### Requirement: Error Handling Standards

Policy failures MUST be distinct sentinel variants (compile error, unknown reference, invalid rewrite, deadline exceeded, runtime error), each wrapped with the expression name and the offending detail. No failure MAY be swallowed or defaulted to allow. Failures MUST be reported as structured fields on the trace.

#### Scenario: Invalid reorder

- **WHEN** the route expression returns `[b, b]`
- **THEN** the error records the expression name, the list returned and the rule broken (`duplicate`)

## Design Notes

No security section: this is an internal library and CLI capability. The HTTP surface
that exposes it is specified in [SPEC-0001](../request-routing/spec.md).
