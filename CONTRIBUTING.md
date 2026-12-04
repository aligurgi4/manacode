# Contributing to MANACODE

## Prerequisites

- Linux.
- Rust 1.83.0 through `rustup`. The repository pins the toolchain in
  `rust-toolchain.toml`:
  ```bash
  rustup toolchain install 1.83.0 --component rustfmt clippy
  ```
- A C compiler and linker for the bundled SQLite build.
- Git.

## Local checks

Run these before opening a pull request:

```bash
cargo fmt --all -- --check
cargo build --workspace --locked
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
```

If `cargo-deny` is installed, also run:

```bash
cargo deny check
```

`tests/smoke.sh` wraps the core checks and the two binary smoke tests.

## Code guidelines

- Keep changes within the current phase. Do not add later-phase features
  (IPC handlers, database schema, provider clients, agent execution, or UI)
  without an approved step and, where required, an ADR.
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
