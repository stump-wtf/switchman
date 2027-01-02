---
slug: /
sidebar_position: 1
title: What is switchman
description: A single-binary LLM router for homelabs running local models.
---

# switchman

switchman is a lightweight router for OpenAI-compatible chat traffic, built for
people who run local, open-source models in a homelab. It sits in front of
backends such as [vLLM](https://github.com/vllm-project/vllm),
[Ollama](https://ollama.com) and [llama.cpp](https://github.com/ggml-org/llama.cpp),
takes `POST /v1/chat/completions`, picks a backend for each request and fails
over to the next one if the first cannot start an answer.

It is one static binary and one small TOML file: no database, no admin console,
no plugins to install. What LLDAP is to LDAP, switchman aims to be to LLM
gateways.

:::warning[Pre-alpha]
switchman is pre-alpha. The configuration format, metrics and span attributes
can still change between commits, and there are no releases yet. Build it from
[the source on GitHub](https://github.com/stump-wtf/switchman).
:::

## Why it exists

A homelab with two GPUs and a laptop running Ollama has three places to send a
chat request, and no client knows which one is free or which one just fell
over. The hosted gateways solve this with a database, a dashboard and a
managed control plane. switchman solves the small version of it:

- **One endpoint for many backends.** Clients point at switchman; switchman
  knows which backend serves which model.
- **Failover that never corrupts an answer.** switchman retries another backend
  only until the first content of the answer has been sent to the client.
  After that point it never switches, so a client never receives half of one
  model's answer spliced onto another's
  ([ADR-0002](/architecture/adrs/ADR-0002-fail-over-only-before-commit)).
- **Sessions stay where their cache is.** A request that names a session goes
  back to the backend that served it last, so the backend's prompt cache is
  reused instead of re-processing the whole conversation
  ([ADR-0009](/architecture/adrs/ADR-0009-keep-a-session-on-its-backend-with-a-soft-pin)).
- **Every decision is traceable.** Routing and each upstream attempt are
  OpenTelemetry spans, so "why did this request go there" has an answer
  ([ADR-0007](/architecture/adrs/ADR-0007-trace-every-decision-with-opentelemetry)).
- **Decisions you can trust.** The failover state machine, the circuit breaker
  and the session-pin rule live in a pure core crate proved correct with
  [Verus](https://github.com/verus-lang/verus)
  ([ADR-0001](/architecture/adrs/ADR-0001-pure-decision-core-verified-with-verus)).

## What runs today

Everything in this table is in the code on `main` and covered by its tests.

| Area | What it does |
|---|---|
| Chat proxy | `POST /v1/chat/completions`, streaming (SSE) and not, to every configured backend. Fields switchman does not read are forwarded byte for byte; only `model` is rewritten, and only when a backend knows the model by another name. |
| Routing | Two routers: `static-priority` (configuration order) and `least-in-flight` (fewest requests in flight first). A backend that does not serve the requested model, or whose circuit breaker is open, is left out. |
| Failover | Fail over to the next candidate on a refused connection, a timeout, a non-success status (other than `400`, `413` and `422`, which reach the client as the answer) or an error frame, but only before the answer commits. Per-candidate retries, a connect timeout and an attempt timeout. |
| Circuit breaker | Per backend: opens after `breaker.failures` consecutive failed attempts, admits one trial attempt after `breaker.open_seconds`. |
| Session pinning | A soft pin keyed by model and a session header (`x-session-id` by default). A busy pinned backend spills the session to a quieter one. |
| Inbound controls | Bearer token, refusal of browser `Origin` requests, request body limit, a global in-flight cap and security headers, on HTTP/1.1 and HTTP/2 (prior knowledge) on one port. |
| Configuration | Defaults, then a TOML file, then `SWITCHMAN_*` environment variables. Unknown keys and unusable values fail at startup. `--check-config` prints the resolved result with secrets masked. |
| Observability | JSON logs on stdout, `/healthz`, `/readyz`, a Prometheus scrape at `/metrics`, and OTLP/JSON trace export of `request`, `routing` and `attempt` spans. |
| Verified core | Verus proofs of the failover state machine, the circuit breaker and in-flight rules, and the session-pin reorder. |

## What is specified but not built

These have ADRs and specifications, and the code leaves room for them, but
nothing runs yet. Do not plan a deployment around them.

| Area | Status |
|---|---|
| CEL policy ([ADR-0004](/architecture/adrs/ADR-0004-cel-policy-over-labels-never-content), [spec](/architecture/specs/policy-evaluation/spec)) | Not built. Every request is allowed; the request span records `switchman.policy.result = "allow"` as a placeholder. |
| Classifiers ([ADR-0006](/architecture/adrs/ADR-0006-pluggable-classifiers-produce-labels), [spec](/architecture/specs/classification/spec)) | Not built. No labels are produced. |
| Routers `least-latency`, `capability-match`, `cost-aware` | Named in the [routing spec](/architecture/specs/request-routing/spec); configuring one fails at startup with "is not implemented". |
| Context-length eligibility | `context_length` on a model is accepted and the prompt size is estimated, but no backend is left out for a short context yet. |
| Health probes of backends | None. Every configured backend counts as available; the circuit breaker is the only thing that takes one out. |
| `GET /v1/models` | Not served. `/v1/chat/completions` is the only proxied route. |
| Classification and policy spans | The [decision-tracing spec](/architecture/specs/decision-tracing/spec) names them; only `request`, `routing` and `attempt` spans exist today. |
| `[[backends]]` from the environment | Backends can only be set in the TOML file. |

## How it fits with Lattice

switchman is one half of a pair. [Lattice](https://github.com/stump-wtf/lattice)
is its companion: it ingests the OpenTelemetry traces that agent runtimes and
switchman emit, reconstructs runs, judges which ones succeeded and what they
cost, and turns validated successes into candidate skills.

The boundary between them is the trace:

- switchman records what it decided and what happened on the wire: which
  backends were candidates, which were left out and why, each attempt, the
  backend that won, token usage when the backend reported it, and the session
  pin outcome.
- switchman never records message content in a span, and never judges a
  request. It does not set `lattice.eval.task_outcome`: a router cannot know
  whether the task behind a request succeeded. That judgement is Lattice's.

Both speak OTLP/JSON over HTTP at `/v1/traces`, so switchman's `otel.endpoint`
can point at a collector or at a Lattice receiver. A Lattice receiver asks for
a writer token; switchman has no config key for it, but its OTLP exporter
reads the standard `OTEL_EXPORTER_OTLP_HEADERS` variable, so set
`OTEL_EXPORTER_OTLP_HEADERS="Authorization=Bearer <writer-token>"` in
switchman's environment. See [Observability](../ops/observability.md#traces).

## Where to go next

- [Quickstart](./quickstart.md): build switchman, point it at a backend and
  send a first request.
- [Concepts](./concepts.md): the vocabulary and the path a request takes.
- [Reference](../reference/index.md): every configuration key, the command
  line and the HTTP routes.
- [Operations](../ops/index.md): running it in a container, probing it and
  reading its telemetry.
- [Architecture](/architecture): the ADRs and specifications the code is built
  from.
