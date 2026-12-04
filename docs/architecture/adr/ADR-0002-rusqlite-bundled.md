# ADR-0002: Use rusqlite with bundled SQLite

- Status: Accepted
- Date: 2026-12-03

## Context

MANACODE needs SQLite while keeping its initial Linux build reproducible across machines with different system SQLite installations.

## Decision

Use `rusqlite` with its `bundled` feature. Step 1 verifies linkage only; schema, migrations, and database access behavior are later work.

## Consequences

Builds compile SQLite from the dependency source and require a C toolchain. The workspace currently declares the dependency centrally and the store crate consumes it.
