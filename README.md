# MANACODE
<img width="1672" height="941" alt="image" src="https://github.com/user-attachments/assets/395ae9cb-0a72-4fc9-8d15-c774a1263f98" />

MANACODE is a Linux-native All-in-One Multi-AI Workspace. The long-term design
separates a standalone Rust daemon from a Tauri 2 desktop client and supports
local and cloud providers, persistent storage, and multi-agent workflows.

> **Current status: Phase 1 / Step 1 — Rust workspace and repository skeleton.**
> This repository is not a functional AI workspace yet. The daemon and CLI are
> process skeletons only. IPC, storage, providers, agents, and the desktop
> application are not implemented.

## What exists in Step 1

- A Cargo workspace with four internal libraries:
  - `manacode-core` — shared build metadata and typed errors
  - `manacode-ipc` — IPC protocol constants only
  - `manacode-store` — storage constants and a bundled-SQLite link check
  - `manacode-testkit` — cross-crate test support
- Two separate binaries:
  - `manacoded` — daemon process skeleton
  - `manacode-cli` — command-line client skeleton with `--version`
- A pinned Rust 1.83.0 toolchain, formatting configuration, lint policy,
  dependency policy, and a committed lockfile policy.
- Dual licensing under MIT OR Apache-2.0.
- Architecture Decision Records ADR-0001 through ADR-0006.

## What is intentionally not implemented yet

- No Unix domain socket server.
- No JSON-RPC 2.0 methods or NDJSON framing.
- No SQLite tables, migrations, or session management.
- No Ollama or DeepSeek integration.
- No API-key or Secret Service integration.
- No authentication flows.
- No agent execution or chat streaming.
- No Tauri desktop application or Svelte interface.

These belong to later steps. The current binaries report that they are
skeletons rather than pretending to provide functionality.

## Workspace layout

```text
.
├── Cargo.toml
├── Cargo.lock
├── rust-toolchain.toml
├── rustfmt.toml
├── deny.toml
├── LICENSE
├── LICENSE-MIT
├── LICENSE-APACHE
├── README.md
├── SECURITY.md
├── CONTRIBUTING.md
├── crates/
│   ├── core/
│   ├── ipc/
│   ├── store/
│   └── testkit/
├── bins/
│   ├── manacoded/
│   └── manacode-cli/
├── docs/
│   └── architecture/
│       └── adr/
└── tests/
```

## Requirements

- Linux (x86_64 is the primary development target).
- Rust 1.83.0. The pinned toolchain is declared in `rust-toolchain.toml`.
  Install it with `rustup toolchain install 1.83.0 --component rustfmt clippy`.
- A C compiler and linker for the bundled SQLite build (`rusqlite` with the
  `bundled` feature). On Arch Linux, the `base-devel` package group is
  sufficient.
- Git.

## Build and verify

```bash
cargo fmt --all -- --check
cargo build --workspace --locked
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo run -p manacoded
cargo run -p manacode-cli -- --version
```

`tests/smoke.sh` runs the same verification sequence. If `cargo-deny` is
installed, run `cargo deny check` as well.

## Architecture decisions

The accepted decisions for this phase are recorded in
[`docs/architecture/adr/`](docs/architecture/adr/):

- ADR-0001 — Rust toolchain 1.83.0
- ADR-0002 — `rusqlite` with bundled SQLite
- ADR-0003 — crate and binary naming
- ADR-0004 — workspace lints and error strategy
- ADR-0005 — committed `Cargo.lock`
- ADR-0006 — MIT OR Apache-2.0 dual licensing

Planned architecture for later steps includes a Unix domain socket with
JSON-RPC 2.0, SQLite with WAL, Linux Secret Service for secrets, Ollama as the
first local provider, DeepSeek as the first cloud provider, and a Tauri 2 +
Svelte 5 desktop application.

## Licensing

MANACODE is dual-licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT License ([LICENSE-MIT](LICENSE-MIT))

at your option. See [LICENSE](LICENSE) for the dual-license statement.

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in the work by you, as defined in the Apache-2.0 license, shall be
dual licensed as above, without any additional terms or conditions.

## Security

Please report vulnerabilities privately according to [SECURITY.md](SECURITY.md).
Never commit API keys, tokens, or other credentials.
