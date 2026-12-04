#!/usr/bin/env bash
set -euo pipefail

cargo fmt --all -- --check
cargo build --workspace --locked
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo run -p manacoded
cargo run -p manacode-cli -- --version
