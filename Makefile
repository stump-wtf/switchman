.PHONY: build test lint check

build:
	cargo build --workspace --locked

test:
	cargo test --workspace --locked

lint:
	cargo fmt --all --check
	cargo clippy --workspace --all-targets --locked -- -D warnings

check: lint test
