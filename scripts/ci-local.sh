#!/usr/bin/env bash
# The full local gate. Needs no network once the dependencies are fetched.
set -euo pipefail
cd "$(dirname "$0")/.."

cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
