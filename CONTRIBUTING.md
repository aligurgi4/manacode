# Contributing to MANACODE

## Prerequisites

- Linux.
- Rust 1.89.0 through `rustup`. The repository pins the toolchain in
  `rust-toolchain.toml`, and the workspace MSRV is 1.89:
  ```bash
  rustup toolchain install 1.89.0 --component rustfmt clippy
  ```
- A C compiler and linker for the bundled SQLite build.
- Git.

## Local checks

Run these before opening a pull request:

```bash
cargo fmt --all -- --check
cargo check --workspace --locked
cargo build --workspace --locked
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo run --locked -p manacode-cli -- --version
```

If `cargo-deny` is installed, also run:

```bash
cargo deny check
```

`tests/smoke.sh` wraps the formatting, check, build, workspace test, lint, and
CLI version smoke steps. The workspace test suite includes the daemon
integration tests.

## Code guidelines

- Keep changes within the approved phase. Phase 4 is implemented; do not add
  Phase 5/6 features (cloud providers, Linux Secret Service or authentication
  flows, or integrated desktop/Tauri functionality) without an approved step
  and, where required, an ADR.
- Preserve the Phase 4 security invariants: mutating and command tools must
  stay out of direct local IPC and execute only through the validated agent
  runtime permission/approval/audit path; local-only control methods and
  `workspace_id` injection must stay unavailable to the model; audit is
  fail-closed before side effects and before policy updates; prompts, audit,
  and logs must not contain raw file contents, write payloads, secrets, or raw
  sensitive tool output. Commands remain explicitly unsandboxed and require
  local approval under the default `ask` policy.
- Do not add `unsafe` code. The workspace forbids it.
- Use `thiserror` for typed library errors. Avoid panics for recoverable
  failures.
- Document public items. The workspace enables `missing_docs`.
- Keep dependencies intentional. Do not add a crate for a small helper that the
  standard library already provides.
- Do not ignore `Cargo.lock`. Lockfile changes must be reviewed with the
  dependency change that caused them.
- Preserve the `manacode-*` naming convention for internal libraries and keep
  `manacoded` and `manacode-cli` as separate binaries.

## Commits and pull requests

- Keep commits focused and explain the reason for the change.
- Update the relevant documentation and ADRs when a decision changes.
- Do not commit generated build output, local databases, or secrets.
- Describe how the change was verified, including the exact commands run.

## Licensing

MANACODE is dual-licensed under MIT OR Apache-2.0. By contributing, you agree
that your contributions are licensed under those terms, as described in
[LICENSE](LICENSE). Do not contribute code that you cannot license under these
terms.

## Security

Do not report security vulnerabilities in public issues. Follow
[SECURITY.md](SECURITY.md).
