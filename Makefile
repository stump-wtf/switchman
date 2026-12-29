.PHONY: build test lint check verify image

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
# Expects Verus release 0.2026.12.20.7c69201, the release `Cargo.toml` pins
# `vstd` to; the verifier rejects any other `vstd`. To install:
#   rustup toolchain install 1.100.1
#   download, from https://github.com/verus-lang/verus/releases, the asset
#   verus-0.2026.12.20.7c69201-<platform>.zip of tag
#   release/0.2026.12.20.7c69201, unzip it, and put its directory on
#   PATH (it holds `verus` and `cargo-verus`).
#
# Pin a weekly `release/<version>`, never a `release/rolling/<version>`: Verus
# deletes the archives of a rolling release when the next one ships.
#
# @joestump-agent 12/25/2026 - Added with the Verus proofs.
# @joestump-agent 12/25/2026 - Moved from a rolling to a weekly release.
VERUS_TOOLCHAIN := 1.100.1

verify:
	RUSTUP_TOOLCHAIN=$(VERUS_TOOLCHAIN) cargo verus verify --locked -p switchman-core

# Build the container image locally. CI publishes its own build from main.
#
# The image is amd64 only, so the build names that platform. On an arm64
# host the builder stage would otherwise be arm64, with no C compiler for
# the amd64 musl target; naming the platform runs the build under emulation
# there, and changes nothing on amd64.
#
# @joestump-agent 12/25/2026 - Added with the Dockerfile.
# @joestump 12/28/2026 - CI now publishes from main; this stays a local build.
# @joestump-agent 12/28/2026 - Build for linux/amd64 on every host. On an
#   arm64 Mac the plain build failed looking for x86_64-linux-musl-gcc.
IMAGE ?= switchman:dev

image:
	docker build --platform linux/amd64 -t $(IMAGE) .
