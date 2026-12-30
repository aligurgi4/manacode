# ADR-0007: Provider-agnostic agent runtime with explicit local approval

- Status: Accepted
- Date: 2026-12-27

## Context

Phase 4 introduces model tool execution over read-only, file-mutating, and
unsandboxed command tools. The runtime must work with any provider, keep the
model away from local control APIs and workspace identity, and require explicit
local authorization for side effects without coupling core policy to Ollama or
the Unix-socket transport.

## Decision

Create the `manacode-agent` library crate, depending on `manacode-core`,
`manacode-provider`, `manacode-tools`, and a narrow persistence abstraction,
but not on `manacode-ipc` or the Ollama adapter. The runtime owns the session
state machine, bounded context, tool catalog, planner loop, secure dispatcher,
result processing, permission manager, approval broker, and audit boundary.

Model-visible tools are an explicit allowlist with server-owned workspace
identity stripped from schemas and `workspace_id` rejected in model arguments.
All tool calls in a turn are validated before any executes, then executed
sequentially. Side-effecting calls are evaluated against a fresh persisted
permission policy (`deny`, `ask`, `allow_session`, or `allow`, default `ask`).
Approvals are single-use, expiry-bounded, bound to the exact validated tool
call via a request hash, and owner-bound to the local connection that started
the run. Approval and control methods are local IPC only, never model tools.
The daemon injects shared resource-limit gates through a small `PermitGate`
trait so the runtime remains independent of daemon concurrency primitives.

## Consequences

- Ollama is only the first provider adapter; a future provider can implement
  `Provider` without changing runtime policy, approvals, or tool dispatch.
- Approval and permission semantics are testable in-process with scripted
  providers and injected persistence failures.
- `commands` remain unsandboxed, so prompts and clients must preserve the
  explicit warning; approval policy is a user gate, not a sandbox.
- The daemon remains the admission and streaming authority; the agent runtime
  does not implement IPC framing or socket lifecycle.
