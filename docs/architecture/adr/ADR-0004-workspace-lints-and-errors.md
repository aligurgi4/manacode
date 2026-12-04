# ADR-0004: Set workspace lints and a shared error strategy

- Status: Accepted
- Date: 2026-12-03

## Context

Consistent safety and error handling are needed across workspace crates.

## Decision

Forbid unsafe Rust at the workspace level, enable the selected Rust and Clippy warnings centrally, and use `thiserror` for typed library errors. Recoverable errors should be returned rather than hidden by panics.

## Consequences

Members inherit workspace lints through their manifests. The core crate defines the shared error type; binaries may handle errors at their process boundary.
