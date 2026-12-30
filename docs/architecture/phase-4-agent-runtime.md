# Phase 4: Agent Runtime, approvals, and local control plane

Phase 4 adds the provider-agnostic agent runtime and wires it into the local
daemon, IPC protocol, CLI, and TUI. It also exposes the previously guarded
workspace mutation and command primitives to the model loop, but only through
the permission, approval, and audit path described here. Direct local IPC tool
methods remain read-only; `filesystem.write`, `filesystem.edit`,
`filesystem.delete`, and `command.run` are only reachable as validated agent
tool calls inside `agent.run`.

Phase 5/6 work (cloud providers, secret-service integration, and the Tauri
desktop client) is intentionally out of scope.

## Crate and dependency boundary

`manacode-agent` owns the runtime and has no dependency on `manacode-ipc` or
the Ollama provider implementation. It depends on:

- `manacode-core` for `PermissionPolicy`, `ResourceLimits`, `LimitsHandle`, and
  audit types;
- `manacode-provider` for the provider-neutral `Provider` trait, chat/tool
  types, and tool-call validation;
- `manacode-tools` for the workspace registry and its confinement, mutation,
  and command primitives;
- `manacode-store` only through the `AgentPersistence` abstraction, whose
  daemon implementation is `StorePersistence` over the shared SQLite `Store`.

`OllamaProvider` is only the first provider adapter. Tests exercise the runtime
with a scripted provider directly and through the daemon.

Modules inside the crate are:

| Module | Responsibility |
| --- | --- |
| `state` | Explicit session state machine |
| `events` | Provider-neutral streaming events and frozen approval prompt |
| `catalog` | Explicit model-visible tool allowlist and argument validation |
| `context` | Bounded conversation context and tool-result budgeting |
| `planner` | One provider tool-calling request per loop step |
| `permission` | Policy reads, single-use approvals, session grants, audit boundary |
| `dispatcher` | Sole execution path for validated tool calls |
| `result` | Bounded, secret-safe tool result serialization |
| `runtime` | Lifecycle, loop, authorization, cancellation, and limits |
| `error` | Typed errors with stable codes and safe messages |

## Session lifecycle and loop

Each session follows an explicit state machine:

```text
Created ──> Running ──> AwaitingApproval ──> Running
   │           │                │
   ├───────────┼────────────────┼──> Completed
   └───────────┴────────────────┴──> Failed
   Created/Running/AwaitingApproval ──> Cancelling ──> Cancelled
```

The runtime validates the request, requires a tool-calling provider and a
registered workspace, rejects duplicate active session identifiers, and then
acquires a `agent_sessions` permit (cancellable while queued). After the permit
is acquired, it snapshots the current `ResourceLimits` for the session and
starts the session duration deadline. The snapshot governs steps, context,
result size, approval timeout, and tool limits for that session. Lowering a
limit does not cancel an active session; new sessions see the new value.

For each step up to `agent_max_steps`:

1. Emit `StepStarted` and validate the bounded context.
2. Call the provider once through `Planner` (`chat_with_tools`, non-streaming)
   while holding the shared provider/chat concurrency gate and the session
   deadline.
3. If the model returned no tool calls, treat the assistant text as the final
   answer and emit `Completed`.
4. Otherwise enforce `max_tool_calls_per_turn`, then validate **every** tool
   call in the turn through the catalog before executing any of them. A single
   invalid call fails the session turn without any tool side effect.
5. Compute a conservative tool-result byte budget for the turn before
   executing side effects, then authorize and execute calls **sequentially**.
6. Append the assistant tool-call turn and all paired tool-result messages
   atomically to the context, then continue.

Cancellation is cooperative through a watch-channel `CancellationToken`.
It is checked while waiting for permits, planner calls, approval decisions,
queued tool work, and command execution, and after each tool call. Client
disconnect drops the daemon request future, which cancels the token; the
runtime cleans up pending approvals and session grants, emits `Cancelled`, and
drops the session permit. A guarded session registration removes the active
session identifier and cleans up session state on every exit path.

Recovery is fail-closed: after a daemon restart there is no automatic resume or
replay of an interrupted session. SQLite keeps the permission policy and audit
history, while workspaces, active sessions, pending approvals, and session
grants are in-memory and disappear with the daemon.

## Context and result bounds

`ContextManager` enforces `agent_context_messages` and `agent_context_bytes`
against the serialized provider message array. System messages are pinned.
User and assistant/tool-turn groups are added atomically and oldest groups are
trimmed while preserving the latest user message, the newest turn, and valid
tool-call/result pairing. If a group cannot fit, the session fails with a
context-limit error.

Before tools in a turn execute, `tool_result_budget` computes a conservative
per-result byte budget from the remaining context space, accounting for message
overhead and JSON string escaping. `ResultProcessor` serializes tool outcomes
as bounded JSON (`ok`, `tool`, `result`/`error`, truncation markers) and never
logs raw output. Oversized successful payloads become valid truncated JSON
previews; errors are bounded and use stable codes without raw tool output.

## Tool catalog and validation

The model-visible catalog is the explicit eight-tool allowlist:

- read-only: `filesystem.list`, `filesystem.read`, `filesystem.search`,
  `project.detect`;
- file mutation: `filesystem.write`, `filesystem.edit`, `filesystem.delete`;
- command: `command.run`.

Server-injected `workspace_id` is removed from every model-visible schema and
`additionalProperties` is set to false. The model cannot register workspaces,
select a different workspace, call local control methods
(`workspace.register`, `permissions.*`, `audit.*`, `settings.*`, `approval.*`,
`agent.*`), or supply unexpected argument fields. A model-supplied
`workspace_id` anywhere in tool arguments is rejected. The runtime injects the
server-owned workspace identifier for the session and validates exact argument
types, defaults, recognized fields, and argument bounds. Each validated call
gets an internal call identifier and a deterministic `request_hash` binding the
tool name, server workspace identifier, permission category, and canonical
arguments.

The catalog validation is defense in depth on top of the existing tool
boundaries: path confinement (`openat2` flags), sensitive-path/content checks,
single-link regular-file mutation rules, command argument validation, scrubbed
environment, output caps, timeouts, and process-group cleanup all still apply
inside `manacode-tools`.

## Permissions and approvals

The persisted `PermissionPolicy` has two categories, `file_write` and
`command`, each defaulting to `Ask`:

| Policy | Behavior |
| --- | --- |
| `deny` | Reject without prompting and record a denial |
| `ask` | Require a fresh explicit local approval for each call |
| `allow_session` | Prompt once, then grant that category for the exact `(session_id, workspace_id, category)` until session cleanup |
| `allow` | Permit by explicit local policy, still subject to tool security boundaries |

Read-only tools are allowed without approval and are not affected by the
mutation/command policy. Policies are read from SQLite for each mutating or
command authorization decision. The local control plane can update the
complete policy with `permissions.set`; the update is validated, audited before
persistence, and rejected if auditing fails.

When approval is required, the runtime freezes the prompt to one validated
call:

- a single-use approval identifier and the `request_hash` bind the decision to
  the exact tool, workspace, category, and canonical arguments;
- the pending approval is bound to the daemon-local connection identifier that
  owns the `agent.run` request;
- the approval expires after the smaller of `approval_timeout_ms` and the
  remaining session duration;
- resolving checks owner, hash, and expiry and consumes the identifier; repeat,
  unknown, expired, owner-mismatched, hash-mismatched, or unavailable
  resolutions are rejected with structured error codes;
- session cleanup invalidates all pending approvals and removes session grants.

The local prompt includes a human-readable summary, tool/category, workspace
identifier, sanitized details, timeout, and an explicit warning for unsandboxed
commands. Write and edit prompts include paths and byte lengths rather than raw
file contents or replacement text. After an approval, the runtime re-reads the
policy; if it changed to `deny` while the user was deciding, the call is denied
without execution. `allow_session` adds a grant only after explicit approval.
Model output can never approve a prompt or alter policy, and approval/control
methods are not in the model tool catalog.

### Audit-before-execution

The runtime uses `AgentPersistence::append_audit_event` as a fail-closed gate:

- `approval.request` (`pending`) is persisted before the approval prompt is
  emitted.
- `approval.decision` is persisted before any approved side effect or policy
  denial continues.
- `tool.call` (`authorized` or `denied`) is persisted before tool execution or
  denial events.
- `tool.result` is persisted after execution with outcome and duration.
- `permissions.set` is audited before the new policy is saved.

Audit details contain metadata such as category and request hash, never file
contents, write payloads, or raw command output. If audit persistence fails,
the operation is stopped fail-closed: no approval prompt/side effect proceeds,
an update is not saved, and the session fails with `audit_failure`.

## Secure dispatch and command controls

`Dispatcher` accepts only `ValidatedToolCall` values and is the sole execution
path. It uses the server-owned workspace identifier and calls the existing
`WorkspaceRegistry` primitives. Filesystem work is submitted to the shared
blocking filesystem gate; `command.run` uses the cancellable command runner and
honors the command-worker gate, timeout, combined output cap, scrubbed
environment, and process-group kill. The runtime checks cancellation around
every await and maps cancelled work to session cancellation. Command results
with `cancelled: true` are treated as cancellation, not as a normal tool
result.

Commands remain **unsandboxed**. Approval prompts and CLI/TUI output warn about
this explicitly; approving a command grants the daemon user's full privileges
for that process tree outside the process group as well.

## Local IPC protocol

Phase 4 adds streaming `agent.run` and local-only control methods. All use the
existing newline-delimited JSON-RPC 2.0 Unix-socket protocol and same-UID peer
check.

### `agent.run`

Request:

```json
{"jsonrpc":"2.0","id":7,"method":"agent.run",
 "params":{"workspace_id":"workspace-1","prompt":"...","session_id":"optional-id"}}
```

Only `workspace_id`, `prompt`, and optional `session_id` are accepted. The
daemon injects the connection owner identity internally; clients and models
cannot supply `owner_id`, policy, approval, or audit fields. Notifications
without an `id` are ignored because stream frames cannot be correlated.

The daemon emits ordered `agent.event` notifications correlated by
`request_id`, covering session/step lifecycle, text, approval prompts and
resolutions, and tool started/denied/completed outcomes, followed by exactly one
standard JSON-RPC response:

```json
{"jsonrpc":"2.0","id":7,
 "result":{"done":true,"session_id":"...","steps":2,"state":"completed"}}
```

Failures return a structured JSON-RPC error with a stable code and
`data.kind`. `max_response_bytes` is enforced cumulatively across all event
notifications and the terminal frame, reserving space for the terminal limit
error; overflow terminates the stream with `-32099` and does not write past the
cap. Disconnect drops the run future and cancels the session.

### Local control methods

| Method | Purpose |
| --- | --- |
| `approval.respond` | Resolve one pending approval from the same connection that owns the run |
| `permissions.get` | Return the persisted `PermissionPolicy` |
| `permissions.set` | Validate, audit, and persist a complete policy |
| `audit.list` | List bounded persistent audit events ascending by id |

`approval.respond` takes exactly `approval_id`, `request_hash`, and `decision`
(`approve`/`deny`). `permissions.set` requires exactly `file_write` and
`command`. `audit.list` accepts optional `after_id >= 0`, `session_id`, and
`limit` in `1..=500` (default 100), returning `{events, next_after_id}`.

Agent error codes include `-32040` audit failure, `-32041` persistence failure,
`-32042` cancelled, `-32043` session conflict, `-32044` duration limit,
`-32045` step limit, `-32046` context limit, `-32047` tool-call limit, `-32048`
unsupported provider, `-32049` invalid state, and `-32602` invalid
request/tool call. Approval resolution failures use `-32060` not found,
`-32061` duplicate, `-32062` expired, `-32063` owner mismatch, `-32064` hash
mismatch, and `-32065` unavailable.

## CLI and TUI

CLI commands:

- `manacode-cli agent run --workspace-id ID --prompt TEXT [--session-id ID] [--approval approve|deny]`
  streams events, prints sanitized approval prompts, asks locally on stdin for
  `y`/`yes`/`approve` (anything else denies), and responds on the same socket
  connection. EOF denies closed. Without `--approval`, input wait is bounded by
  the prompt timeout; a local timeout sends no decision and keeps consuming the
  stream so daemon expiration is reported.
- `manacode-cli permissions show` and `permissions set --file-write POLICY --command POLICY`
- `manacode-cli audit list [--session-id ID] [--after-id N] [--limit N]`

The CLI agent stream reader uses bounded newline framing with a cumulative
1 MiB response cap and a whole-run client deadline, validates event shapes and
ids, tracks same-connection approval responses, and rejects malformed,
mismatched, or truncated streams.

In the TUI, normal messages remain streaming Ollama chat (tool calls are
reported but not executed). `/workspace <path>` registers a workspace with
`workspace.register`, `/permissions` shows the policy and
`/permissions <file_write> <command>` updates it, and `/agent <prompt>` starts
an `agent.run` session for the registered workspace. Agent text streams into
the conversation; approval prompts are shown as a persistent `APPROVAL` entry
with sanitized details and the unsandboxed command warning. `y`/`Y` approves,
`n`/`N` denies, and `Esc`/`Ctrl+C` cancels by closing the dedicated socket.
Local approval waits time out with the daemon-provided prompt timeout, clearing
the prompt while the worker continues reading daemon expiration events.
Cancelled or failed agent runs retain partial visible text but are not committed
to Ollama chat history.

## Verification scope

The Phase 4 test suite covers:

- runtime unit tests for state transitions, catalog validation, context
  trimming/pairing and budgets, permission single-use/owner/hash/expiry
  semantics, result bounding, and error mapping;
- runtime integration tests with a scripted provider and real workspace tools
  for read-only loops, approval prompt/binding/sanitization, denial, session
  grants, policy updates, invalid-call turn rejection, cancellation, expiry,
  audit fail-closed behavior, step/context/tool-call/duration limits, command
  approval/cancellation, sensitive-file/traversal blocking, persistence, and
  provider/persistence failures;
- IPC tests for request/event validation and control-method dispatch;
- daemon unit tests for streaming, same-connection approvals, single-use and
  expiry, denial/audit, policy deny updates, forged workspace ids/local-only
  tools, disconnect cancellation/session reuse, sensitive paths, streaming
  response budgets, and step limits;
- CLI unit/fake-socket tests and TUI state tests for streaming events,
  approval keys/timeout/cancel, workspace registration, permissions, and audit;
- a `manacoded` binary smoke test using a mock Ollama HTTP server and real Unix
  socket covering read-only tool loop, approvals, audit/permission control, and
  model workspace-id injection rejection.
