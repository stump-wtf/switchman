---
status: draft
date: 2026-12-25
implements: [ADR-0006]
---

# SPEC-0003: Classification

## Graph Edges

- **Implements:** [ADR-0006](../../../adrs/ADR-0006-pluggable-classifiers-produce-labels.md): pluggable classifiers turn content into labels

## Overview

Classifiers read the message content of a request and emit **labels**: small, typed
facts such as a topic or a language. Labels are the only thing downstream components
([SPEC-0002](../policy-evaluation/spec.md), [SPEC-0001](../request-routing/spec.md))
learn about content, which is what lets policy be expressed over metadata and never
over the text itself (ADR-0004). Classifiers are async and live in the shell, outside
the pure decision core; their output, the label set, is a plain value the core reads.
The label type and the merge rule live in the core so they can be verified.

## Requirements

### Requirement: Classifier Trait

A classifier SHALL implement a trait whose single method takes the request content and
the request view and returns a set of labels. The method SHALL be async and live in
the shell. A classifier MAY be invoked concurrently with other classifiers. A
classifier MUST NOT modify the request, contact a backend or return content in its
labels.

#### Scenario: Keyword classifier run

- **WHEN** the keyword classifier is given a request whose user text contains "postgres"
- **THEN** it returns the label `topic` with value `database`

### Requirement: Classifiers Are the Only Component That Reads Content

Message content SHALL be passed only to classifiers. The request view, the labels, the
candidate list and the policy inputs MUST NOT contain content. Routing, policy
evaluation and tracing MUST NOT receive content. A label value MUST be chosen from
values the classifier is configured to emit, never a substring of the content.

#### Scenario: Label is not a quote

- **WHEN** the keyword classifier matches the text "fix the postgres migration"
- **THEN** the emitted value is `database`, not the matched text

### Requirement: Zero or More Classifiers Run

The shell SHALL run every enabled classifier for a request. With none enabled, the
label set SHALL be empty and routing and policy SHALL run unchanged. Labels from all
classifiers SHALL be merged: when two classifiers emit the same key, the classifier
listed first in configuration SHALL win, and the collision SHALL be recorded on the
trace with both values.

#### Scenario: Key collision

- **WHEN** classifier `kw` (listed first) emits `topic = database` and classifier `emb` emits `topic = devops`
- **THEN** the merged label is `topic = database` and the trace records the dropped value

#### Scenario: No classifiers configured

- **WHEN** the classifier list is empty
- **THEN** the label set is empty and the request proceeds to routing

### Requirement: Classifier Failure Yields No Labels

A classifier that errors, panics, or exceeds its deadline SHALL contribute no labels.
The request MUST proceed with the labels of the other classifiers. The failure MUST be
recorded on the trace with the classifier name and cause. Policy, not the classifier
layer, decides whether the missing labels matter.

#### Scenario: One classifier fails

- **WHEN** classifier `kw` succeeds and classifier `emb` returns an error
- **THEN** the merged set contains only `kw`'s labels and the request continues

### Requirement: Classifier Deadline

Each classifier SHALL have a configured deadline, measured from the start of its
execution. On expiry the classifier's result MUST be discarded and treated as a
failure. Deadlines of concurrent classifiers SHALL run independently; one slow
classifier MUST NOT shorten another's budget. Default deadline: 500 ms.

#### Scenario: Deadline expiry

- **WHEN** a classifier with a 500 ms deadline has not returned after 500 ms
- **THEN** its task is cancelled, it contributes no labels and the trace records `deadline_exceeded`

### Requirement: Keyword Rule Classifier

The shell SHALL ship a keyword rule classifier. Each rule SHALL have a name, a label
key, a label value, a list of keywords and a match mode of `any` or `all`. Matching
SHALL be case-insensitive on the text parts of message contents only. A rule with mode
`any` SHALL match when at least one keyword is present; mode `all` when every keyword
is present. Each matched rule SHALL emit `key = value`. Multiple rules MAY match. No
rule MAY match empty text.

#### Scenario: Any-mode rule

- **WHEN** rule `db` has keywords `["postgres", "select"]`, mode `any`, and the text contains "SELECT * FROM t"
- **THEN** the label `topic = database` is emitted

#### Scenario: All-mode rule

- **WHEN** rule `rust-ci` has keywords `["cargo", "clippy"]`, mode `all`, and the text mentions only "cargo"
- **THEN** no label is emitted

#### Scenario: Tool arguments are not scanned

- **WHEN** a keyword appears only in a tool-call argument structure, not in a text part
- **THEN** the rule does not match

### Requirement: Later Classifiers Use the Same Trait

Embedding similarity, a local small model and a remote endpoint are named as later
built-ins. Each, when added, MUST implement the classifier trait of this
specification. A remote classifier, when added, MUST be disabled unless explicitly
configured with its endpoint, because it sends content off the host. None of the three
is required by this specification.

#### Scenario: Remote classifier not configured

- **WHEN** no remote endpoint is configured
- **THEN** no remote classifier runs and no content leaves the host

### Requirement: Error Handling Standards

Classifier failures MUST be captured at the task boundary (including panics) and
converted into a per-classifier error value carrying the classifier name and cause.
The error MUST be recorded as structured fields on the classification trace; it MUST
NOT propagate to the request outcome. The dropped labels MUST NOT be logged along with
content.

#### Scenario: Panic in a classifier

- **WHEN** a classifier task panics
- **THEN** the request continues without its labels and the trace records `classifier_panicked` with the classifier name

## Design Notes

No security section: this is an internal library capability with no endpoint of its
own. The content-leaving-the-host concern for a future remote classifier is stated as
a requirement above rather than as a web security control.
