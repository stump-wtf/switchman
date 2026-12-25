.PHONY: build test lint check verify

build:
	cargo build --workspace --locked

test:
	cargo test --workspace --locked

lint:
	cargo fmt --all --check
	cargo clippy --workspace --all-targets --locked -- -D warnings

check: lint test

# Verus Verification
#
# `make verify` proves the failover state machine in `switchman-core`. Verus
# ships its own pinned Rust toolchain, so it does not run under the 1.96 the
# rest of this Makefile uses, and it is not part of `check`.
#
# Expects Verus release 0.2026.12.23.ee52eac, the release `Cargo.toml` pins
# `vstd` to; the verifier rejects any other `vstd`. To install:
#   rustup toolchain install 1.100.1
#   download, from https://github.com/verus-lang/verus/releases, the asset
#   verus-0.2026.12.23.ee52eac-<platform>.zip of tag
#   release/rolling/0.2026.12.23.ee52eac, unzip it, and put its directory on
#   PATH (it holds `verus` and `cargo-verus`).
#
# @joestump-agent 12/25/2026 - Added with the Verus proofs.
VERUS_TOOLCHAIN := 1.100.1

verify:
	RUSTUP_TOOLCHAIN=$(VERUS_TOOLCHAIN) cargo verus verify --locked -p switchman-core
