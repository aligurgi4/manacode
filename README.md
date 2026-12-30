# MANACODE
<img width="1672" height="941" alt="image" src="https://github.com/user-attachments/assets/395ae9cb-0a72-4fc9-8d15-c774a1263f98" />

MANACODE is a Linux-native All-in-One Multi-AI Workspace. The long-term design
separates a standalone Rust daemon from a Tauri 2 desktop client and supports
local and cloud providers, persistent storage, and multi-agent workflows.

> **Current status: Phase 4 — local daemon, CLI/TUI, streaming chat, workspace
> tools, and provider-agnostic agent runtime with explicit local approval and
> audit enforcement.**
> MANACODE now implements local IPC, SQLite-backed settings, limits, permission
> policy, and audit storage, a bounded Ollama provider, interactive streaming
> chat, workspace-scoped read-only tools, and a provider-agnostic Agent Runtime
> that executes validated read-only, mutation, and command tool calls through a
> fail-closed permission, approval, and audit path. Cloud providers, Linux
> Secret Service integration, and integrated Tauri desktop functionality are
> not implemented yet.

## What exists now

- A Cargo workspace with seven internal libraries:
  - `manacode-core` — shared build metadata, typed errors, settings, resource
    limits, permission, and audit models
  - `manacode-ipc` — JSON-RPC validation, method dispatch, streaming helpers,
    and local Phase 4 control methods
  - `manacode-store` — SQLite storage (WAL) for settings, limits, permission
    policies, and audit events
  - `manacode-provider` — provider-neutral chat/tool-call API and bounded Ollama
    HTTP/streaming client
  - `manacode-tools` — workspace-scoped inspection, mutation, and
    command-execution primitives with path confinement and sensitive-file checks
  - `manacode-agent` — provider-agnostic Agent Runtime with state machine,
    bounded context, explicit tool catalog, secure dispatcher, permission
    manager, approval broker, result processor, and fail-closed audit boundary
  - `manacode-testkit` — cross-crate test support
- Two binaries:
  - `manacoded` — local Unix-socket daemon using newline-delimited JSON-RPC
    2.0 for settings, resource limits, Ollama requests, streaming chat,
    workspace tools, `agent.run`, local permission/approval control, and audit
    listing
  - `manacode-cli` — command-line client for settings, limits, Ollama,
    agent/permissions/audit commands, plus an interactive TUI for streaming
    chat, workspace registration, and approved agent runs
- A pinned Rust 1.89.0 toolchain, formatting configuration, lint policy,
  dependency policy, and committed lockfile policy.
- Dual licensing under MIT OR Apache-2.0.
- Architecture Decision Records ADR-0001 through ADR-0008 and phase architecture
  notes under [`docs/architecture/`](docs/architecture/).

## What is intentionally not implemented yet

- No Phase 5/6 cloud provider integration (such as DeepSeek), API-key or Linux
  Secret Service integration, or authentication flows.
- No integrated Tauri desktop application or Svelte UI. `apps/desktop` contains
  a standalone, unintegrated Vite/Svelte scaffold outside the Cargo workspace
  and the current Phase 4 implementation.
- No persistent workspace registration, approval database, or automatic agent
  session resume across daemon restarts. Workspace registrations, active
  sessions, pending approvals, and session-scoped grants are in-memory and
  discarded on exit; SQLite persists permission policy and audit history.
- Interactive `ollama.chat.stream` still reports validated model tool calls
  without executing them; tool execution happens only through the separate
  `agent.run` runtime path. Command execution is explicitly unsandboxed and
  requires explicit local approval (or an explicitly configured policy) and
  audit logging.
- No sandbox for approved commands; approval is a user gate, not confinement.

See [`SECURITY.md`](SECURITY.md) and the architecture notes for the implemented
boundaries and known limitations.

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
├── apps/
│   └── desktop/        # standalone Vite/Svelte scaffold, not in Cargo workspace
├── crates/
│   ├── core/
│   ├── ipc/
│   ├── store/
│   ├── provider/
│   ├── tools/
│   ├── agent/
│   └── testkit/
├── bins/
│   ├── manacoded/
│   └── manacode-cli/
├── docs/
│   └── architecture/
│       ├── adr/
│       ├── phase-2-read-only-tools.md
│       ├── phase-3-mutations-and-commands.md
│       ├── phase-4-agent-runtime.md
│       └── chat-streaming.md
└── tests/
```

## Requirements

- Linux (x86_64 is the primary development target). Workspace tools require
  Linux `openat2` (kernel 5.6 or newer) and a mounted procfs.
- Rust 1.89.0. The pinned toolchain is declared in `rust-toolchain.toml`, and
  the workspace MSRV is 1.89. Install with rustup:
  `rustup toolchain install 1.89.0 --component rustfmt clippy`.
- A C compiler and linker for the bundled SQLite build (`rusqlite` with the
  `bundled` feature). On Arch Linux, the `base-devel` package group is
  sufficient.
- Git.

## Build and verify

```bash
cargo fmt --all -- --check
cargo check --workspace --locked
cargo build --workspace --locked
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo run --locked -p manacode-cli -- --version
```

`tests/smoke.sh` runs this verification sequence, including the daemon
integration tests in the workspace test suite. If `cargo-deny` is installed,
run `cargo deny check` separately to verify dependency advisories, bans,
licenses, and sources.

## Architecture decisions

The accepted decisions are recorded in
[`docs/architecture/adr/`](docs/architecture/adr/):

- ADR-0001 — Rust toolchain 1.89.0
- ADR-0002 — `rusqlite` with bundled SQLite
- ADR-0003 — crate and binary naming
- ADR-0004 — workspace lints and error strategy
- ADR-0005 — committed `Cargo.lock`
- ADR-0006 — MIT OR Apache-2.0 dual licensing
- ADR-0007 — Provider-agnostic agent runtime with explicit local approval
- ADR-0008 — Fail-closed audit and non-resumable agent sessions

Planned architecture for later steps includes Linux Secret Service for secrets,
cloud provider integrations, and a Tauri 2 + Svelte 5 desktop application.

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
