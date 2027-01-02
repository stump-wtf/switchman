---
status: proposed
date: 2027-01-02
decision-makers: [joestump]
related: [ADR-0001, ADR-0003, ADR-0004, ADR-0007]
---

# ADR-0010: OIDC authentication with group-to-model authorization

## Context and Problem Statement

Today the only authentication is `auth.token`: one static bearer token, compared
with `ct_eq` in the accept loop, and a rule that a server without a token may
only bind a loopback address. A single shared token cannot say *who* is calling,
cannot say *what they may ask for*, and cannot be revoked per caller: rotating
it breaks every client at once. switchman is reaching past the homelab host —
remote access from family and agent clients — and the fleet already runs an
IdP: [Pocket ID](https://github.com/pocket-id/pocket-id), self-hosted OIDC,
whose groups come from LLDAP.

The question is how a caller proves who they are, and how that identity decides
which models they may use, without turning switchman into a user database.

## Decision Drivers

* Remote access must be authenticated per caller, not by one shared secret.
* The IdP is fixed: Pocket ID, speaking OIDC discovery and JWKS, groups from
  LLDAP arriving as a `groups` claim. No directory sync, no SCIM.
* switchman stays "one binary, one config file, no database": identity lives in
  the IdP, authorization in the TOML.
* Machine clients on the homelab host (scripts, agents) cannot do an OIDC flow
  yet, and the loopback-only no-token rule and static token must keep working.
* ADR-0004 already decides *where* a request routes and may deny it with CEL;
  this ADR must not duplicate or fight that layer.
* Everything fails closed: an expired, mis-signed or groupless token never
  falls back to anything more permissive.

## Considered Options

* `auth.mode` with `static-token` and `oidc` accepted **simultaneously**
* OIDC everywhere, no static token
* mTLS client certificates
* Per-token scopes (many static tokens, each naming its models)

## Decision Outcome

Chosen option: "`auth.mode` accepts both `static-token` and `oidc` at once",
because the static token is the right credential for loopback and machine
clients and the wrong one for remote access, and the boundary is the listener,
not the mode flag.

### `auth.mode`

* `static-token` (the default, and today's behaviour exactly): the bearer check
  in the accept loop, and the loopback-only rule when no token is set.
* `oidc`: every request must present a valid OIDC access token from the
  configured issuer.
* Both, e.g. `auth.mode = ["static-token", "oidc"]`: a request presenting the
  static token takes the static path; a request presenting a bearer JWT takes
  the OIDC path. **Which token a request may use depends on where it arrived:**
  the static token and the no-token loopback rule are honoured on loopback
  listeners only; on a non-loopback bind, every request must authenticate with
  OIDC. A static token on a remote path is a 401, never a fallback.

`mode` is a list, `deny_unknown_fields` still applies, and `--check-config`
prints the resolved modes.

### Validation

* **Discovery and JWKS** are fetched from the configured issuer URL
  (`auth.oidc.issuer`) at startup and cached; keys are refreshed on unknown
  `kid`, and the cache has a refresh timeout (`auth.oidc.jwks_refresh`, a
  positive duration). Every network wait in this path is bounded — discovery,
  JWKS fetch and refresh — because an IdP that never answers must not wedge
  startup or a request; a bounded wait that fails is a startup error (discovery)
  or a 401 (per-request refresh), never an unbounded hang.
* **Signature** is verified against the JWKS; no algorithm outside the IdP's
  advertised set is accepted, and `alg: none` is not.
* **`exp`** is checked with a small clock-skew allowance
  (`auth.oidc.clock_skew`, default 30s). **`aud`** must match
  `auth.oidc.audience`. Unknown `iss` fails closed.
* The client secret Pocket ID issues to switchman is sourced from OpenBao
  through the environment like every service's secret (ADR-0003's environment
  layer), not written in the TOML: `auth.token` already has the `Secret`
  treatment, and the OIDC client secret joins it.

### Authorization: groups to models

A new table maps Pocket ID groups to model patterns:

```toml
[[auth.oidc.model_groups]]
group = "switchman-gpu"
models = ["qwen4-*", "glm-*"]

[[auth.oidc.model_groups]]
group = "switchman-family"
models = ["llama3*"]
```

* Patterns are prefix patterns (`prefix*`): a trailing `*` matches any model
  whose name, as the client named it, starts with the text before it; no other
  glob syntax, no `?`, no character classes. A pattern without `*` matches
  exactly one model.
* **Deny by default**: a token whose `groups` match no entry, or no group entry
  that matches the requested model, gets `403` with code `forbidden_model`. The
  client is told the model was forbidden, never which groups it lacks.
* The check is a pure function — `(groups, model) → allow | deny` — so it lives
  in `switchman-core` next to the policy evaluator (ADR-0001: decisions are
  core, I/O is shell).

### Where the check lives, and how it composes with CEL

The group gate runs **before** policy evaluation (ADR-0004). CEL keeps deciding
*where* a request routes and whether the request shape is allowed; the group
gate decides *whether this caller may ask for this model at all*. A forbidden
request never reaches the policy evaluator, so no CEL expression can observe,
widen or accidentally allow a request the group gate already refused — the
request view is simply never built for it. The deny reason is a span attribute
on the request's trace (ADR-0007), like a policy deny.

This split also keeps CEL simpler: the gate owns model access, so no
expression has to re-implement model allow-lists. An expression that wants the
caller's identity reads `request.auth.identity`, the field ADR-0004's request
view defines for it.

### Claims shape

switchman reads exactly one claim for authorization: **`groups`**, an array of
strings; `iss`, `aud` and `exp` are read only to validate the token. No
`email`, `profile` or `name` is read, and no claim is logged. The token's
subject goes to one span attribute, `switchman.auth.identity`, which SPEC-0004
reserves for exactly this, and nowhere else. If `groups` is missing or not an
array of strings, authentication fails: 401 for a missing claim, since the
token is unusable for authorization either way.

### Fail closed

Unknown issuer, bad signature, expired, wrong audience, malformed or missing
`groups`: 401 `unauthorized` with `WWW-Authenticate: Bearer` (the shape the
token check already returns). Group present but no model match: 403
`forbidden_model`. There is **no silent fallback to the static token** on any
OIDC failure, and no code path where an OIDC error widens to "allow".

### Configuration surface (ADR-0003)

New settings, on the existing ladder with the existing rules
(`deny_unknown_fields`, defaults in `with_defaults`, validation in `validate`,
`docs/switchman.example.toml` updated, `--check-config` prints them):

* `auth.mode`: list of `"static-token"` and/or `"oidc"`, default
  `["static-token"]`.
* `auth.oidc.issuer`: the Pocket ID issuer URL. Required when `oidc` is in
  `mode`; must be an https URL with no userinfo. Https only, which is stricter
  than the backend URL check, which also accepts `http://`.
* `auth.oidc.audience`: required with `oidc`.
* `auth.oidc.model_groups`: the table above; required with `oidc` on a
  non-loopback bind — a remote-enabled server with no group table denies every
  model, and `validate` refuses that as an empty authorization, the same
  "parses but cannot be used" category as a zero duration.
* `auth.oidc.jwks_refresh` (default 5m) and `auth.oidc.clock_skew`
  (default 30s): positive durations, validated.
* The client secret arrives via the environment as a `Secret`, like
  `auth.token` and backend API keys.

### Testing posture

* The group→models decision is a pure core function: table tests in
  `switchman-core` (ADR-0001's pattern), covering wildcards, exact names,
  multiple groups, union semantics, no-match, empty groups, and every
  deny-by-default edge.
* Discovery and JWKS live behind a small trait in the shell so tests inject a
  fake IdP: served keys, rotated `kid`, expired keys, clock skew at the
  boundary, wrong audience, `alg` attacks.
* Transport-level tests through the router (the `transport::serve` on port 0
  pattern): 401 without a token, 401 with a garbage bearer, 403
  `forbidden_model` with a valid token and a forbidden model, 200 with an
  allowed model, static token still honoured on a loopback bind and refused on
  a remote bind.

### Consequences

* Good, because remote access is per-caller and revocable at the IdP — disable
  the Pocket ID user, or drop the LLDAP group, and access is gone without
  touching switchman.
* Good, because the authorization table is declarative TOML under
  `--check-config`, reviewable in git, and the decision core stays pure and
  testable.
* Good, because the CEL layer is unchanged: policy never sees a request the
  group gate refused, and no expression can widen model access.
* Bad, because static-token-only clients break on remote paths: a script that
  only knows `auth.token` must stay on a loopback listener or gain an OIDC
  token. This is deliberate and is the migration path: loopback first, OIDC
  when the client can.
* Bad, because switchman now makes network calls to the IdP (discovery, JWKS
  refresh) with bounded waits; an IdP outage that spans the JWKS cache fails
  auth closed rather than degrading to open.
* Neutral, because ops must register a switchman client in Pocket ID, agree a
  group naming convention (proposed: `switchman-*` groups in LLDAP, one per
  model tier), and keep the issuer URL stable — it is in the config and in
  every audience check.
* Neutral, because one more crate for JWT/JWKS verification joins the
  dependency tree; the pure gate itself stays hand-verified table tests.

### Non-goals

* No per-user audit trail beyond the request logs and spans switchman already
  emits (ADR-0007): identity appears in span attributes, not a database.
* No SCIM, no directory sync: LLDAP→Pocket ID owns groups, switchman only
  reads the claim.
* No per-request introspection endpoint calls: local JWT validation only.
* No refresh-token or session machinery: machine and CLI clients obtain
  tokens from Pocket ID themselves.
* No OpenBao integration in-process: the secret arrives as an environment
  variable like every other service secret.

### Confirmation

Not yet confirmed: nothing is built. When it is, confirmation comes from the
"Authentication" paragraph of SPEC-0005 (protocol-adapters) and from the keys
SPEC-0006 (configuration) names for the HTTP server, both of which this ADR
amends, through the tests in Testing posture above. In a running proxy the
`switchman.auth.identity` attribute of the request span (SPEC-0004) names the
caller, and a deny carries its reason as a span attribute, like a policy deny.

## Pros and Cons of the Options

### `static-token` and `oidc` simultaneously

One config, two credential kinds, separated by listener scope.

* Good, because loopback and machine clients keep working unchanged — the
  exact backward-compatibility requirement.
* Good, because the loopback-only no-token rule and `ct_eq` check survive
  verbatim for local use.
* Good, because remote security does not depend on the secrecy of one shared
  string in an OpenBao cell.
* Bad, because two code paths to authenticate, and a rule ("static token works
  only on loopback") that must be tested on both bind kinds.
* Bad, because `auth.mode` becomes a list with a validity constraint
  (`oidc` needs issuer/audience/groups), caught in `validate`.

### OIDC everywhere

Remove the static token entirely; every caller does OIDC.

* Good, because one authentication path, one credential story, no ambiguity.
* Bad, because every homelab script, cron job and agent client breaks at once
  and must learn an OAuth flow to talk to its own localhost router.
* Bad, because the loopback-only no-token convenience dies, and "no database,
  no ceremony" is part of the product.

### mTLS client certificates

Each client carries a certificate; switchman verifies at the TLS layer.

* Good, because strong mutual authentication with no IdP dependency and no
  network calls.
* Bad, because certificate issuance and rotation is its own ceremony — a CA,
  distribution, revocation — that replaces Pocket ID rather than using it.
* Bad, because there is no group story: authorization would need per-cert
  mapping, i.e. the same TOML table keyed by something other than the IdP's
  groups.

### Per-token scopes

Keep static tokens, but many of them, each entry naming its models — scopes
by another name.

* Good, because no new protocol and the config surface is the same table
  shape.
* Bad, because switchman becomes the issuer and revocation list of a
  hand-rolled token scheme: a second, worse IdP.
* Bad, because tokens still cannot be revoked without a restart, and the IdP
  the fleet already runs is being ignored.

## Architecture Diagram

```mermaid
flowchart LR
    REQ[Client request with<br/>Authorization: Bearer] --> BIND{Loopback listener?}
    BIND -- yes, static token --> CT["ct_eq static check<br/>(unchanged)"]
    BIND -- remote or JWT --> JW["JWT validation (shell)<br/>discovery + cached JWKS, bounded waits<br/>signature, iss, exp ± skew, aud"]
    JW -- fail --> R401["401 unauthorized<br/>WWW-Authenticate: Bearer"]
    JW -- ok --> GC["Group gate (core, pure)<br/>groups ∩ model_groups → model?"]
    GC -- no match --> R403["403 forbidden_model<br/>before policy"]
    GC -- match --> PV["Request view<br/>content-free, ADR-0004"]
    PV --> CEL["CEL policy (ADR-0004)<br/>shape rules, backend limits"]
    CEL -- deny --> D[403 deny reason]
    CEL -- allow --> RT["Routing: ordered candidates<br/>ADR-0005"]
```

## More Information

* ADR-0003 (configuration): the ladder every new key joins; ADR-0004 (CEL
  policy): the layer this gate runs before; ADR-0001 (pure core): where the
  group→models decision lives; ADR-0007 (tracing): the deny span attribute.
* The specifications this ADR amends once implemented: SPEC-0005
  (protocol-adapters), whose "Authentication" paragraph under Security
  Requirements knows only `auth.token` today; SPEC-0006 (configuration),
  requirement "Keys for the HTTP Server"; SPEC-0002 (policy-evaluation), whose
  request view carries `request.auth.identity`; SPEC-0004 (decision-tracing),
  which reserves `switchman.auth.identity`.
* Implementation (none yet): the bearer check in
  `crates/switchman/src/transport.rs` and the `auth` section of
  `crates/switchman/src/config.rs` are the surfaces this ADR governs.
* [Pocket ID](https://github.com/pocket-id/pocket-id); groups are sourced from
  its LLDAP connection.
