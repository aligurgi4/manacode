# ADR-0008: Fail-closed audit and non-resumable agent sessions

- Status: Accepted
- Date: 2026-12-27

## Context

Side-effecting agent actions require an audit trail, and a daemon crash or
restart must not leave ambiguous pending work that silently resumes or replays
tool calls. SQLite persists settings, limits, permission policy, and audit
events, but workspace descriptors and live approval decisions cannot be
reconstructed safely.

## Decision

Treat audit persistence as a precondition for side effects. Persist
`approval.request` before showing a prompt, `approval.decision` before
continuing, `tool.call` before execution or denial, `tool.result` after
execution, and `permissions.set` before saving the new policy. Any audit
failure stops the operation fail-closed without executing the tool or updating
the policy. Audit detail uses bounded metadata (category, request hash, outcome,
duration) and never raw file contents, write payloads, or raw command output.

Do not persist or automatically resume sessions across daemon restarts.
Workspace registrations, active session identifiers, pending approvals, and
session-scoped grants remain in memory and are discarded on shutdown. A new
`agent.run` request must explicitly re-establish its workspace and obtain any
required approvals. SQLite continues to preserve the permission policy and
audit history, and `audit.list` can inspect history after restart.

## Consequences

- Audit is a hard dependency on the execution path; storage failure makes the
  system fail closed rather than degrade to unaudited execution.
- Restart recovery has no automatic replay, reducing duplicate side-effect
  risk and avoiding persisted approval authority.
- Operators and clients must re-register workspaces and re-approve actions
  after a daemon restart; this is intentional.
- Session grants are scoped to one live session/workspace/category and are
  cleaned up on completion, failure, cancellation, or disconnect.
