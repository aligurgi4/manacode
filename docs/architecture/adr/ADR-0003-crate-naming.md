# ADR-0003: Name internal libraries with the manacode prefix

- Status: Accepted
- Date: 2026-12-03

## Context

The workspace contains shared libraries and standalone executable packages.

## Decision

Name internal libraries `manacode-*`. Keep the daemon and CLI executable package names `manacoded` and `manacode-cli`, respectively.

## Consequences

The current workspace package names are `manacode-core`, `manacode-ipc`, `manacode-store`, `manacode-testkit`, `manacoded`, and `manacode-cli`.
