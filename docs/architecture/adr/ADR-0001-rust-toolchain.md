# ADR-0001: Pin the Rust toolchain

- Status: Accepted
- Date: 2026-12-03

## Context

The workspace needs a predictable compiler and formatter baseline for Linux-first development.

## Decision

Pin Rust 1.83.0 in `rust-toolchain.toml`. Declare edition 2021 and MSRV 1.83 in the workspace package metadata.

## Consequences

Contributors install the pinned toolchain with rustup. Dependency updates must remain compatible with Rust 1.83 unless this ADR is revised.
