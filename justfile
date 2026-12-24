# Justfile for Nostrweet
# Simple build and development commands
#
# Usage examples:
#   just build        # Build the project
#   just test         # Run all tests
#   just pre-commit   # Run all quality checks
#   just build-musl   # Build static binary

# Default recipe - show available commands
default:
    @just --list

# Build the project
build:
    cargo build

# Build for release
build-release:
    cargo build --release

# Run all tests
test:
    cargo test

# Check code without building
check:
    cargo check --all-targets

# Run clippy lints
clippy:
    cargo clippy --all-targets --all-features -- --deny warnings

# Fix clippy warnings automatically
clippy-fix:
    cargo clippy --all-targets --all-features --fix

# Format all code
format:
    cargo fmt --all

# Check if code is formatted
format-check:
    cargo fmt --all -- --check

# Build for musl target (static binary)
build-musl:
    cargo build --release --target x86_64-unknown-linux-musl

# Run the application with arguments
run *ARGS:
    cargo run -- {{ARGS}}

# Watch and rebuild on changes
watch:
    cargo watch -x check -x test -x run

# Clean build artifacts
clean:
    cargo clean

# Install the binary locally
install:
    cargo install --path .

# Run the full local gate (fmt, clippy, tests)
final-check:
    ./scripts/ci-local.sh

# Format, then run the full local gate
pre-commit: format final-check

# Update dependencies
update:
    cargo update
