.DEFAULT_GOAL := help

help:
	@echo "Available targets:"
	@echo "  fmt-check     - Check code formatting (CI)"
	@echo "  clippy        - Run linter"
	@echo "  test          - Run tests"
	@echo "  build         - Build release binary"
	@echo "  package       - Package the crate (clean git tree)"
	@echo "  package-dirty - Package with a dirty/uncommitted tree (manual/local use)"

fmt-check:
	cargo fmt --all -- --check

clippy:
	cargo clippy --all-targets -- -D warnings

test:
	cargo test

build:
	cargo build --release

package:
	cargo package --no-verify

package-dirty:
	cargo package --no-verify --allow-dirty

.PHONY: help fmt-check clippy test build package package-dirty
