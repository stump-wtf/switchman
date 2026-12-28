---
status: proposed
date: 2026-12-28
decision-makers: [joestump]
extends: [ADR-0008]
related: [ADR-0001, ADR-0002, ADR-0007]
---

# ADR-0010: Put agentgateway behind switchman for A2A before taking it over

## Context and Problem Statement

ADR-0008 gives switchman one A2A route per agent, `/a2a/{agent}`, and makes every backend that
serves the agent's name a failover candidate. The agents that exist are kagent agents on Agent
Substrate, on the `agents01` to `agents03` k3s cluster at DTW, and today nothing reaches them
except through agentgateway (the `kagent-a2a` gateway behind `a2a.stump.rocks`). agentgateway
checks each caller's Pocket ID token, decides by group which agents a caller may use, and serves
the agent cards. The question is what switchman's A2A backend is: agentgateway, or each kagent
agent directly, with switchman taking over what agentgateway does.

## Decision Drivers

* An A2A request that acts must not run twice (ADR-0002), and a task must stay on the agent
  that created it.
* Authentication and per-group access to agents is security code. switchman's shell is not
  verified (ADR-0001), and only its decision core is.
* The MVP needs a trace of every A2A request in Lattice (ADR-0007). That needs switchman in
  the path, not switchman choosing between agents.
* agentgateway is maintained upstream and configured by the converge; re-creating its rules
  means keeping step with both.
* With one gateway per agent there is nothing to fail over to: switchman's routers and the
  task table do nothing for A2A.

## Considered Options

* agentgateway as the A2A backend, one per agent, with the client's token passed through
* Each kagent agent as a backend, and switchman takes over agentgateway's authentication and
  access control
* No A2A in switchman; agents stay reachable only through agentgateway

## Decision Outcome

Chosen option: "agentgateway as the A2A backend", because it puts every A2A request through
switchman, and so into a trace, without moving any security decision into unverified code.

* Each agent is one `[[backends]]` table whose `url` is agentgateway and whose `agent` is the
  agent's name. The route is `/a2a/{agent}` as ADR-0008 defines it.
* The backend sets `forward_authorization = true`. The client's `Authorization` header reaches
  agentgateway unchanged, and switchman checks no bearer token of its own on that route. The
  gateway, not switchman, says who the caller is and whether they may use the agent.
* switchman adds `traceparent`, which agentgateway passes to the agent, so the request span of
  switchman and the agent's own spans are one trace.
* An agent with one backend has no failover and an empty task table: the gateway already holds
  the task, and every request for it goes to the same place. The state machine still runs, so
  the commit rules of ADR-0002 hold and the trace has the same shape as chat's.
* The agent card is passed through unchanged. Its URL names agentgateway, so a client that
  reads the card talks to agentgateway directly. That is accepted for now.

Taking over from agentgateway is not chosen now. It is chosen by a new ADR that supersedes
this one, and only when all of these are built and tested:

1. Verifying Pocket ID tokens in switchman: JWKS, the audience list, expiry and the key roll.
2. The per-group map from Pocket ID group to agent, which today lives in `agentgateway.access`.
3. The agent card: serving it at switchman's address, with its own authentication, in place of
   the gateway's.
4. Reaching each agent's service from where switchman runs, across the two sites, without the
   gateway in between.
5. A route from apps01 (PDX) to the agents cluster (DTW) for the A2A ports.

Until then, the "Task Ownership" and "A2A Traffic" requirements of SPEC-0005 apply as written
to a gateway backend: it is one backend, so it is always the only candidate.

### Consequences

* Good, because every A2A request is traced with the same request, routing and attempt spans as
  chat, and Lattice groups both.
* Good, because no authentication code is added to the unverified shell, and the access rules
  stay where the converge already manages them.
* Good, because the change is configuration and one adapter; the core does not change.
* Bad, because switchman adds a hop to every A2A request and does no routing work for it.
* Bad, because a client that reads an agent card bypasses switchman, so those requests are not
  traced.
* Bad, because the header rule of SPEC-0005 ("the client's credentials stay with switchman") has
  its first exception, and an operator who sets `forward_authorization` on the wrong backend
  hands it every caller's token.

### Confirmation

Confirmed by the "A2A Through a Gateway" requirement of SPEC-0005 and the `agent` and
`forward_authorization` keys of SPEC-0006. Tests assert that a request to `/a2a/{agent}` with
`forward_authorization` reaches the backend with the client's `Authorization` unchanged and a
`traceparent`, that the same backend without the flag receives no `Authorization`, that
startup refuses the flag on a backend without `agent`, and that the exported spans carry
`a2a.method.name` and `switchman.agent`.

## Pros and Cons of the Options

### agentgateway as the A2A backend

One backend per agent, whose URL is the gateway, with the caller's token passed through.

* Good, because authentication and access control stay in a gateway built for it.
* Good, because switchman needs only network reach to one host it can already resolve.
* Good, because tracing works end to end through `traceparent` with no change to kagent.
* Bad, because there is no failover and no task routing for switchman to do.
* Bad, because the agent card still points at agentgateway.

### Each kagent agent as a backend, switchman takes over

Backends are the agents' own services; switchman verifies tokens, enforces the group map and
serves the cards.

* Good, because switchman routes between an agent's replicas and keeps a task with its owner,
  which is what ADR-0008 designed.
* Good, because one hop fewer.
* Bad, because token verification and authorization move into code that is not verified.
* Bad, because the access map, the card signing and the token roll are all re-implemented and
  kept in step with Pocket ID and agentgateway by hand.
* Bad, because it needs cross-site reach to each agent service, which the cluster does not
  expose today.

### No A2A in switchman

Agents stay reachable only through agentgateway.

* Good, because nothing is built.
* Bad, because no A2A request reaches Lattice, and the MVP requires those traces.

## Architecture Diagram

```mermaid
sequenceDiagram
    participant C as client
    participant S as switchman
    participant G as agentgateway (a2a.stump.rocks)
    participant K as kagent agent on Substrate
    participant L as Lattice
    C->>S: POST /a2a/research (Authorization: Pocket ID token)
    Note over S: span: request, a2a.method.name
    S->>G: same request, Authorization unchanged, traceparent added
    G->>G: verify token, check group may use agent
    G->>K: JSON-RPC, traceparent
    K-->>G: answer or stream
    G-->>S: answer or stream
    S-->>C: answer or stream
    S->>L: OTLP/JSON, request and attempt spans
```

## More Information

* ADR-0008: the adapter framework and the `/a2a/{agent}` route this decision configures.
* ADR-0002: fail over only before commit.
* ADR-0007: the spans this decision puts A2A traffic inside.
* SPEC-0005: "A2A Traffic", "Task Ownership" and "A2A Through a Gateway".
* SPEC-0006: the `agent` and `forward_authorization` backend keys.
* StumpCloud: `playbooks/services/agentgateway.yaml` deploys agentgateway, and ADR-0099 of
  `stumpcloud/ansible` places kagent on the agents cluster.
