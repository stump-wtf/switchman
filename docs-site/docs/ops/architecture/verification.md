---
sidebar_position: 3
title: Verification
---

# Verification

`switchman-core` is written in Verus: ordinary Rust with specifications and
proofs next to the code they describe. `make verify` runs the Verus verifier
over that source and proves the failover state machine, the routers, the
circuit breaker, the in-flight reservations and the session pin. A normal
`cargo build` compiles the same files with the specs and proofs erased, so
the binary runs exactly the code that was proved.

## How the core is written

Every module of the core puts its code inside a `verus! { ... }` block. Each
block mixes three kinds of function:

| Kind | Compiled into the binary? | Purpose |
|---|---|---|
| `exec` (a plain `fn`) | Yes | The code that runs |
| `spec fn` | No, erased | A mathematical description of what the code computes |
| `proof fn` | No, erased | A lemma: a theorem about the specs, checked by the verifier |

The failover machine in
[`lib.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman-core/src/lib.rs)
shows the pattern. The executable functions are `start` and `step`. Each has
a `spec` twin, `start_spec` and `step_spec`, and each executable function's
postcondition ties it to its twin:

```rust
pub fn step(candidates: &[Candidate], retries_per_candidate: usize,
            state: &FailoverState, event: Event) -> (next: Option<FailoverState>)
    ensures
        next == step_spec(candidates@, retries_per_candidate, *state, event),
        // ...
```

Every theorem is then stated over the twins, so a proof about `step_spec` is
a proof about what `step` returns. Change one twin and you must change the
other, or `make verify` fails on that `ensures` clause.

Other conventions in the core:

- **Totality.** `start` and `step` take no preconditions and cannot panic.
  An event the current state does not allow returns `None` and leaves the
  state unchanged. The unverified shell can therefore call them with whatever
  it has. `lemma_step_total` states the positive half: a well-formed
  `Attempting` state accepts every event, and `Committed` accepts every event
  but `Skipped`. The breaker, reservation and pin functions follow the same
  rule.
- **Indices, not strings.** `BackendId` is an index into the configured
  backends, because structural equality on an integer is easy for the
  solver. It is not a position in the candidate list; read it through
  `Candidate::backend`.
- **Trusted edges are marked.** Where Verus cannot see into a standard type,
  a small function is marked `#[verifier::external_body]` and trusted, such
  as `routing::serves`, which is one `Vec::contains` call tied to its spec.
  Those are the places to read by eye.
- **Plain tests too.** Each module has a `mod tests` outside `verus!` that
  drives the `exec` functions with ordinary `cargo test`.

## What is proved

| Module | Theorems include |
|---|---|
| `failover` (`lib.rs`) | Every transition keeps the state well formed (`lemma_step_wf`, `lemma_run_wf`); a committed request keeps its backend for the rest of the request (`lemma_committed_stable_step`, `lemma_committed_stable_run`, `lemma_request_keeps_its_backend`); `Done` is terminal (`lemma_done_is_terminal`); attempts per request are bounded by candidates times retries (`lemma_request_attempts_bounded`); a skipped candidate is not counted as an attempt (`lemma_only_a_result_counts_as_an_attempt`, `lemma_all_skipped_makes_no_attempt`); the retry clamp only shrinks the bound (`lemma_clamp_retries_shrinks_limit`) |
| `routing` | The routers return a permutation of the eligible backends: eligible only, none twice, all present |
| `guards` | `breaker.failures` consecutive failures open the breaker (`lemma_consecutive_failures_open`); an open breaker refuses until its deadline (`lemma_open_refuses_until_deadline`); half-open admits exactly one trial (`lemma_half_open_admits_one_trial`); a success closes it (`lemma_success_closes`); a reservation and its release leave other backends untouched (`lemma_others_untouched`) |
| `session` | A pin never adds or removes a backend (`lemma_pin_never_adds`, `lemma_pin_never_removes`), keeps them distinct, and moves only the pinned backend |

What Verus does not cover, per ADR-0001: the async shell (`tokio`, `axum`,
the HTTP client), the chat adapter and the classifiers, and anything about
real time. Deadlines and the breaker's timing are proved as functions of the
timestamp they are given, not as wall-clock behaviour.

## Running `make verify`

```sh
make verify
# runs: RUSTUP_TOOLCHAIN=1.100.1 cargo verus verify --locked -p switchman-core
```

It needs two things the rest of the build does not:

1. **Rust toolchain 1.100.1.** Verus is built against its own pinned
   toolchain, separate from the 1.96 the workspace builds with:
   ```sh
   rustup toolchain install 1.100.1
   ```
2. **Verus release `0.2026.12.20.7c69201`.** `vstd` in the workspace
   `Cargo.toml` is pinned to the same release, and the verifier rejects any
   other `vstd`. From
   [github.com/verus-lang/verus/releases](https://github.com/verus-lang/verus/releases),
   download the asset `verus-0.2026.12.20.7c69201-<platform>.zip` of the tag
   `release/0.2026.12.20.7c69201`, unzip it, and put its directory on `PATH`.
   It holds `verus` and `cargo-verus`. ADR-0001 notes the release ships
   binaries for x86 Linux and arm64 macOS.

The project pins a weekly `release/<version>` and never a
`release/rolling/<version>`, because Verus deletes a rolling release's
archives when the next one ships. When bumping Verus, bump `vstd` in
`Cargo.toml` and the version the `Makefile` names together.

`make verify` is not part of `make check`, because it needs the second
toolchain. Without Verus installed, `cargo build` and `cargo test` still
compile and test the core normally.

### In CI

CI runs `make verify` on the pinned release in a separate job. That job is
**advisory**: branch protection does not require it, so a change can merge
with the proofs failing. Run it yourself after any change to
`switchman-core`. The other CI jobs run `make lint` and `make test` in the
`rust:1.96` image, plus a gitleaks secret scan.

## Checking that a proof can fail

A proof is only as strong as its postcondition: a lemma that states too
little verifies against a broken machine just as well. The project's rule:
when you change a lemma, break the transition it protects and confirm that
`make verify` fails.

For example, to check that the commit-stability lemmas mean something, make
the machine fail over after commit, which ADR-0002 forbids. In both
`step_spec` and `step`, change the `Committed` arm so that an upstream error
sends the request back to the first candidate instead of ending it:

```rust
// in both step_spec and step, FailoverState::Committed arm:
Event::UpstreamError => Some(FailoverState::Attempting { index: 0, remaining_retries: 0 }),
```

Then:

```sh
make verify     # should now fail on a commit-stability lemma
git checkout -- crates/switchman-core/src/lib.rs
make verify     # passes again
```

If `make verify` still passes with the machine broken, the lemma is too weak.
Strengthen it before relying on it.

## Mutation testing

The repository has no mutation-testing tool configured: no `cargo-mutants`
setup and no mutation job in CI. What exists is the manual discipline above,
applied in the past to the proofs themselves. The changelog at the top of
`lib.rs` records one round: five deliberately broken failover machines still
verified against the earlier lemmas, because those let `Done` name any
backend and bounded attempts for a single step only. That round produced
`lemma_request_keeps_its_backend` and `lemma_request_attempts_bounded`, which
cover a whole request from `start`.

Beyond the proofs, the shell is checked by ordinary tests: inline unit tests
in each file, integration tests in `crates/switchman/tests/` that run the
built binary (`--check-config` exit codes, the startup refusal, shutdown on
SIGINT and SIGTERM), and the adapter contract in
[`adapters/contract.rs`](https://github.com/stump-wtf/switchman/blob/main/crates/switchman/src/adapters/contract.rs),
which every adapter must pass with recorded traffic and which ships with one
deliberately broken adapter per rule to prove each rule can fail.
