---
status: proposed
date: 2026-12-27
decision-makers: [joestump]
extends: [ADR-0005]
related: [ADR-0001, ADR-0002, ADR-0007, ADR-0008]
---

# ADR-0009: Keep a session on its backend with a soft pin

## Context and Problem Statement

A backend keeps the prompt cache of the sessions it served. An agent session sends its
whole history with every turn, so moving it to another backend makes that backend process
the whole prompt again: the first token of the turn waits for a re-prefill of everything
the session has sent so far. A router picks a backend from the state of the moment, so a
long session moves whenever that state changes, and least-in-flight moves it whenever the
in-flight counts do. The question is how a session stays on the backend that holds its
cache without undoing the routing and failover decisions (ADR-0005, ADR-0002).

## Decision Drivers

* The session has to be named by something the client already sends. Crush sends
  `x-session-id`, and OpenRouter and Vercel's AI gateway accept it. Another client's header
  is added by configuration.
* Routing is a pure function of a snapshot (ADR-0005) and failover belongs to the state
  machine (ADR-0002). A pin must not become a third thing that decides where a request
  goes.
* A backend can be busy or down. A pin that ignored that would queue a session behind
  other work while an idle backend holds no cache for it, or fail a request that another
  backend could serve.
* switchman has no state store (ADR-0003). Whatever remembers the pin lives in memory and
  is allowed to be lost.
* The session value is the client's data. It may identify a person or a conversation, so
  it stays out of logs, spans and errors (ADR-0007).

## Considered Options

* A soft pin: a preference that a pure function applies to the router's ordered list
* A hard pin: the pinned backend is the only eligible backend
* Consistent hashing of the session key over the backends
* No pinning: the router alone decides

## Decision Outcome

Chosen option: "a soft pin", because it keeps a session where its cache is while its
backend is not much busier than the others, and in every other case it steps aside: the
router's order stands and the state machine fails over as before.

The session is named by a request header. `session.headers` lists the header names and
they are tried in order; the default is `["x-session-id"]`. The pin key is the pair (model,
header value). A missing or empty value, or one longer than 256 bytes, means the request
has no session and nothing below applies to it.

A pin is a preference, never a filter. The router runs first and stays unaware of
sessions. A pure function in the core then takes the router's list, the pin and the
snapshot, and reorders the list:

| Case | Result | Outcome |
|---|---|---|
| No pin yet | list unchanged | `new` |
| Pinned backend is not in the list | list unchanged | `unavailable` |
| Pinned backend has at least `session.spill_in_flight` more requests in flight than the least busy candidate | pinned backend moves to the end | `spilled` |
| Otherwise | pinned backend moves to the front, reason `session` | `kept` |

Why the cases have these shapes:

* The pin is written when an attempt commits, to the backend that committed. After a
  failover or a spill the session therefore stays where it landed: the next request finds
  its cache on the backend that served the last one, not on the one the router preferred.
* A pinned backend that is not in the list was left out as ineligible, because it is
  unavailable, its breaker is open or policy does not permit it. The pin changes nothing
  there, so a pin can never fail a request; when another backend commits, the pin follows.
* A pinned backend that is far busier than the least busy candidate loses its turn. Below
  the threshold the session waits for its backend, because the wait is shorter than the
  re-prefill; from the threshold on, the re-prefill is the better deal. A spilled backend
  moves to the end rather than out, so it is still tried when the others fail.

Pins expire `session.ttl_seconds` after their last use. The table holds at most
`session.max_entries` pins and drops the least recently used. It lives in memory; a
restart loses it, and the next request of every session is routed as `new`.

The raw header value appears in no log, span or error. A trace records what the pin did
(`switchman.session.pin`) and a hash of the value (`switchman.session.id`), as ADR-0007
specifies.

### Consequences

* Good, because a session stays on the backend that holds its cache as long as that
  backend is not much busier than the others, whichever router is configured.
* Good, because the router stays a pure function of the snapshot and unaware of sessions;
  the pin is one more pure function with four outcomes, testable without a runtime.
* Good, because a pin never fails a request and never chooses a backend: it reorders the
  list that eligibility and the router produced, and nothing else.
* Bad, because the table is in memory. A restart, an expiry or a dropped entry routes the
  next request as `new`, and that turn pays the re-prefill once.
* Bad, because it depends on the client. One that sends no session header, or a fresh
  value with every request, gains nothing.
* Bad, because the value is trusted as a session name. A client that reuses one value for
  unrelated work gets one pin for all of it, and one that sends a new value with every
  request fills the table with pins nobody uses again.
* Neutral, because the pin key includes the model: a session that uses two models has two
  pins, one per model.

### Confirmation

Confirmed by SPEC-0001 (request-routing), requirement "Session Pinning". Tests call the
pure function with a fixed list and snapshot and assert the list and the outcome for each
of the four cases and on both sides of the threshold. Tests of the shell assert that the
pin is written at commit, that pins expire and that the least recently used is dropped
first, that a restart starts with an empty table, and that the raw value is in no log
line. The `switchman.session.pin` attribute of the request span (SPEC-0004) shows the
outcome of each request in a running proxy.

## Pros and Cons of the Options

### A soft pin that reorders the router's list

The router orders the eligible backends as before. A pure function in the core then moves
the pinned backend to the front, or to the end when it is at least `session.spill_in_flight`
busier than the least busy candidate. The pin is written when an attempt commits and is
kept in memory for a bounded time.

* Good, because a session stays on the backend that holds its cache, and it moves only
  when that backend is much busier or fails.
* Good, because the router stays pure and unaware of sessions, and the pin rule is a pure
  function of (list, pin, snapshot, threshold).
* Good, because a pin can neither fail a request nor offer a backend that eligibility left
  out.
* Bad, because it needs a table with an expiry and a size limit, and the table is lost on
  restart.
* Bad, because it depends on a header the client has to send.

### A hard pin

The pinned backend is the only eligible backend for as long as it is available, as task
ownership treats the backend that holds an A2A task (ADR-0008).

* Good, because the session never moves while its backend is up, so its cache is always
  the one that is hit.
* Good, because the rule is one line of eligibility and needs no threshold.
* Bad, because it ignores load. Every session of a model goes where the router first put
  it and stays there; with static priority that is the first backend, so one backend fills
  while the others idle.
* Bad, because it needs a second rule for a backend that is down: fail the request, as task
  ownership does, which turns a cache hint into an outage, or fall back to another backend,
  which is a soft pin with more steps.
* Bad, because a pin inside eligibility makes eligibility depend on mutable session state,
  and a pin after it would have to add a backend to the list.

### Consistent hashing

The key (model, header value) is hashed onto the backends that serve the model. There is no
table: a key maps to the same backend until the set of backends changes.

* Good, because there is no state to keep, to expire or to lose, and a restart changes
  nothing.
* Good, because sessions spread over the backends with no router.
* Bad, because it says where a session should go, not where its cache is. After a failover
  the cache is on another backend, and the hash sends every later turn back to be
  re-prefilled, unless a table of where the session really went is kept on top of it.
* Bad, because it ignores load. A homelab has a handful of sessions and backends, and
  several long sessions can hash to one backend with nothing to spill them.
* Bad, because adding or removing a backend moves sessions between backends unless a more
  elaborate scheme is added.

### No pinning

The router alone decides, as it does without this decision.

* Good, because there is nothing to configure, to keep or to trust.
* Good, because least-in-flight spreads requests that arrive together evenly.
* Bad, because a session moves whenever the in-flight counts move, and each move is a
  re-prefill of its whole history; two requests of one session can be prefilled on two
  backends.
* Bad, because after a failover nothing remembers where the session was served, so the
  next turn starts again on the backend that failed.

## Architecture Diagram

```mermaid
flowchart LR
    RV[request view<br/>model, session header] --> EL[eligible backends]
    EL --> R[router<br/>unaware of sessions]
    R -->|ordered candidates| P
    T[(pin table<br/>in memory)] --> P[apply pin<br/>pure function in the core]
    S[snapshot<br/>in-flight counts] --> P
    K[session.spill_in_flight] --> P
    P -->|"new, unavailable: unchanged<br/>kept: pinned first, reason session<br/>spilled: pinned last"| SM[failover state machine]
    SM -->|Committed| W[write the pin<br/>to the backend that committed]
    W --> T
    SM --> OUT[stream to client]
```

## More Information

* ADR-0001: pure decision core behind a thin async shell (the pin rule lives in the core).
* ADR-0002: fail over only before commit (the state machine whose list the pin reorders,
  and the commit that writes the pin).
* ADR-0005: pluggable routing returns an ordered candidate list (the list the pin is
  applied to).
* ADR-0007: trace every decision with OpenTelemetry (`switchman.session.pin` and
  `switchman.session.id`).
* ADR-0008: pluggable protocol adapters over one HTTP transport (task ownership, the hard
  pin that an A2A task has).
* SPEC-0001 implements this decision in its requirement "Session Pinning". SPEC-0006 names
  the `session.*` keys.
