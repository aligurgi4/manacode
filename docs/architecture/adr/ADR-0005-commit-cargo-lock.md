# ADR-0005: Commit Cargo.lock

- Status: Accepted
- Date: 2026-12-03

## Context

Reproducible workspace builds require a reviewed, fixed dependency resolution.

## Decision

Commit the root `Cargo.lock`, including for this application workspace. Do not ignore it.

## Consequences

Dependency changes update the lockfile and are verified with Cargo's `--locked` option. The lockfile is currently absent and must be generated when registry access is available.
