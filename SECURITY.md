# Security Policy

## Supported versions

MANACODE is pre-1.0 and has no released versions yet. Security fixes are applied
to the current development branch. There is no long-term support commitment for
the current development phase.

## Reporting a vulnerability

Please do not open a public issue for a suspected vulnerability. Use the
repository's private security advisory feature on GitHub, or contact the
maintainers through the private channel configured for the repository.

Include as much of the following as possible:

- A description of the issue and its impact.
- The affected commit, version, or component.
- Reproduction steps or a minimal proof of concept.
- Any relevant logs, with secrets and personal data removed.

Do not include live API keys, access tokens, or other credentials in a report.
Maintainers will acknowledge reports as soon as practical and coordinate a fix
and disclosure timeline with the reporter.

## Scope

The current development workspace includes:

- `manacoded` — local Unix-socket daemon with settings, validated resource
  limits, Ollama provider IPC, workspace tools, agent streaming, and local
  permission/approval/audit control
- `manacode-cli` — local command-line client/TUI with agent, permission, and
  audit commands
- `manacode-core` — shared build metadata, settings/permission/audit models,
  and the authoritative `ResourceLimits` configuration
- `manacode-ipc` — JSON-RPC validation and dispatch, including Phase 4 local
  control methods
- `manacode-store` — local SQLite settings, permission policy, and audit storage
- `manacode-provider` — provider-neutral chat/tool-call API and bounded Ollama
  HTTP client
- `manacode-tools` — bounded workspace inspection, atomic mutation, and
  explicit command-execution primitives
- `manacode-agent` — provider-agnostic Agent Runtime, tool catalog, permission
  manager, approval broker, secure dispatcher, and fail-closed audit boundary
- `manacode-testkit` — cross-crate test support
- Build, dependency, and licensing configuration

The repository currently implements local IPC, settings, resource limits,
SQLite-backed permission policy and audit history, provider-neutral tool
calling with Ollama support, streaming interactive chat, bounded workspace
tools, and the Phase 4 Agent Runtime with explicit local approval and
fail-closed audit enforcement. Cloud providers, secret-service integration,
authentication flows, and the integrated desktop application are not
implemented yet. Reports about planned components are still welcome if they
identify a design-level security risk.

## Security model and boundaries

### Local IPC and same-UID trust

The daemon listens on a Unix domain socket under the user's state directory.
The state directory is restricted to mode `0700`, the socket and instance lock
to `0600`, and accepted peers are checked for the daemon user's UID with
`SO_PEERCRED`. The boundary is the operating-system user ID: other-UID access is
rejected, but processes running as the same user are trusted and can connect,
register readable workspaces, and invoke local IPC methods. This is not a
sandbox against same-UID malware, debuggers, `/proc` access, a modified daemon
binary, or root.

Workspace registrations are in-memory only and cleared on daemon exit. The local
`workspace.register` method is not exposed in the model-facing `tools.list` or
agent tool catalog; model-originated operations cannot register or expand
workspace roots. There is no persistent workspace approval system; model tool
execution uses the explicit local permission/approval flow described below and
keeps root registration outside the model tool surface. The local control
methods `permissions.get`, `permissions.set`, `approval.respond`, and
`audit.list` are likewise local-IPC only and never model tools. Same-UID
processes remain trusted at this boundary, so a local same-UID caller can
update policies; the model cannot. See
[`docs/architecture/phase-2-read-only-tools.md`](docs/architecture/phase-2-read-only-tools.md).

### Workspace path confinement

Tool paths are workspace-relative and resolved component by component against a
pinned root descriptor using Linux `openat2` with `RESOLVE_BENEATH`,
`RESOLVE_NO_SYMLINKS`, `RESOLVE_NO_MAGICLINKS`, and `RESOLVE_NO_XDEV`. Absolute
paths, parent traversal, symlink escapes, magic links, and mount crossings below
the root are rejected. Directory entries use descriptor metadata
(`fstatat(..., AT_SYMLINK_NOFOLLOW)`) rather than relying only on `d_type`, and
only regular UTF-8 text files are read or searched. Linux kernel 5.6 or newer is
required; kernels without `openat2` fail closed for tool operations.

### Agent runtime, permissions, approvals, and audit

The `manacode-agent` runtime exposes an explicit eight-tool model catalog:
read-only `filesystem.list`, `filesystem.read`, `filesystem.search`, and
`project.detect`; mutating `filesystem.write`, `filesystem.edit`, and
`filesystem.delete`; and `command.run`. Server-injected `workspace_id` is
stripped from model-visible schemas and model-supplied `workspace_id` is
rejected. Local control methods (`workspace.register`, `permissions.*`,
`audit.*`, `settings.*`, `approval.*`, `agent.*`), unknown tool names,
unexpected fields, and local-only namespaces are not model-callable. All tool
calls in one model turn are validated before any are executed, and they run
sequentially.

The persisted `PermissionPolicy` covers `file_write` and `command`; both
default to `ask`. Read-only tools run without approval. For side-effecting
tools, `deny` rejects, `ask` requires a fresh explicit local approval per call,
`allow_session` grants that category for the exact `(session_id, workspace_id,
category)` after one explicit approval, and `allow` permits only by explicit
local policy while still enforcing all tool-layer boundaries. Policy is
re-read for each side-effecting decision and re-read again after an approval.
Model output can never approve a request or change policy.

Approval requests are frozen to one validated call and bound to the exact tool,
server workspace identifier, category, and canonical arguments by a request
hash. Each approval is single-use, expires after the smaller of
`approval_timeout_ms` and remaining session duration, and is owner-bound to the
local connection that started the `agent.run`. `approval.respond` must arrive
on that same connection with the matching approval ID and request hash; unknown,
duplicate, expired, owner-mismatched, hash-mismatched, or unavailable
resolutions are rejected with structured error codes. Session cleanup
invalidates pending approvals and drops session grants. Approval prompts and
details omit raw file contents, write payloads, and raw tool output, and
include an explicit warning that commands are unsandboxed.

Audit is fail-closed before side effects: `approval.request` is persisted
before a prompt is emitted, `approval.decision` before the decision continues,
`tool.call` before execution or denial, `tool.result` after execution, and
`permissions.set` before the policy is persisted. Audit failure stops the
session/operation without executing the tool or saving the policy. Audit
records carry bounded metadata such as category, request hash, outcome, and
duration, never file contents or raw tool output.

Recovery is fail-closed and non-resumable: daemon restart discards active
sessions, pending approvals, session grants, and workspace registrations. There
is no automatic replay of interrupted agent runs. SQLite preserves permission
policy and audit history so the policy and `audit.list` survive restarts.

### Workspace mutations and command execution (agent-runtime gated)

Phase 3 adds low-level `filesystem.write`, `filesystem.edit`,
`filesystem.delete`, and `command.run` primitives. In Phase 4 they are not
dispatched by direct local IPC tool methods (`tools.list` remains the four
read-only tools, and `dispatch_tools` returns method-not-found for these
methods); they are reachable only as validated tool calls inside `agent.run`
through the permission, approval, and audit path described above. See
[`docs/architecture/phase-3-mutations-and-commands.md`](docs/architecture/phase-3-mutations-and-commands.md).

File mutations are also descriptor-anchored:

- `filesystem.write` and `filesystem.edit` validate every parent component
  with the same `openat2` resolution flags, reject sensitive paths and
  secret-looking content, and only replace a target that is absent or a
  single-link regular file. Symlinks, directories, special files, and
  hard-linked files are rejected.
- Updates are written to an exclusive temporary file in the pinned parent
  directory, bounded by `max_file_write_bytes`, flushed with `fsync`, and
  moved into place with `renameat`; failures remove the temporary entry.
  Existing permission bits (masked to `0777`) are preserved on replacement.
- `filesystem.delete` only removes one regular, single-link file through its
  pinned parent descriptor. It never deletes directories, symlinks, or a
  workspace root, and does not follow links. Edits preserve file mode but not
  extended attributes or ACLs.

`command.run` executes an explicit executable path/name and argument array
directly, without an implicit shell. It pins the cwd as a workspace-relative
directory descriptor, uses a scrubbed allowlisted environment, bounds combined
stdout/stderr bytes, enforces `command_workers` concurrency, and enforces
`command_timeout_ms` and cancellation by killing the child process group.
Direct privilege-escalation helpers (`sudo`, `su`, `doas`, `pkexec`,
`runuser`) are rejected as an extra defense-in-depth check.

**Commands are not sandboxed.** They run with the daemon user's full
filesystem, network, process, and group privileges. The pinned cwd, scrubbed
environment, output cap, timeout, and process-group kill are resource/hygiene
controls, not confinement: a command can read or modify anything the daemon
user can access, use the network, or spawn descendants that escape the process
group. Command execution therefore requires explicit local user authorization
(a fresh approval under the default `ask` policy, a session grant after
approval under `allow_session`, or an explicit local policy setting) and is
reachable from the model only through the validated `agent.run`
permission/approval/audit path.

### Provider HTTP response bound

The Ollama HTTP client enforces a strict 16 MiB maximum response body for both
model listing and chat/tool-call responses. It rejects oversized declared
`Content-Length` values before reading the body and counts streamed or chunked
bytes incrementally, failing closed with an invalid-response error instead of
buffering unbounded data.

### Streaming chat (`ollama.chat.stream`)

Interactive chat streams Ollama NDJSON chunks over a dedicated IPC method while
the existing `ollama.chat` method stays non-streaming. The daemon validates
streaming requests before provider work, holds the ordinary request admission,
chat worker slot, and request timeout for the stream lifetime, and forwards
ordered `ollama.chat.delta` and `ollama.chat.tool_calls` notifications through
the bounded per-connection outbound queue before sending one final JSON-RPC
response. `max_response_bytes` is enforced cumulatively over all stream frames
(including space reserved for the terminal error), so streaming cannot bypass
the configured response cap; overflow yields `-32099` and stops reading the
provider stream.

Provider streaming counts all raw HTTP response bytes cumulatively against the
16 MiB cap and requires each NDJSON line and final `done: true` marker to be
valid; malformed, oversized, or prematurely closed streams fail closed. Client
disconnect, response-write failure, cancellation, or request timeout aborts the
stream task and closes the provider HTTP connection. The CLI bounds a stream
turn by the existing response timeout and a cumulative 1 MiB client cap,
validates frame ids/shapes, and treats malformed or truncated streams as
errors. TUI cancellation via `Esc`/`Ctrl+C` shuts down the client socket so the
daemon cancels the provider stream; partial text remains visible in the UI but
failed or cancelled turns are not committed to conversation history. The TUI
enables terminal mouse capture only for its active screen and disables it on
exit; copying a drag-selected conversation range writes an OSC 52 escape
sequence to the terminal and never reads the clipboard or logs the selected
text. See
[`docs/architecture/chat-streaming.md`](docs/architecture/chat-streaming.md).

### Agent stream and local control plane

`agent.run` uses the same newline-delimited JSON-RPC Unix-socket protocol as
other methods. It accepts only `workspace_id`, `prompt`, and an optional
`session_id`; daemon association and connection ownership are injected locally,
never by the client or model. `agent.event` notifications are emitted in order
and followed by one terminal response. `max_response_bytes` is enforced
cumulatively over all notifications and the terminal frame; overflow returns
`-32099` without writing past the cap. Client disconnect drops the run future,
cancels the session (including queued permits, provider calls, approval waits,
and command process groups), and cleans up pending approvals and session
grants. `permissions.set` requires a complete validated policy for both
categories and audits before persistence; `audit.list` bounds its page size and
validates filters; `approval.respond` validates fields, connection ownership,
request hash, expiry, and single use. See
[`docs/architecture/phase-4-agent-runtime.md`](docs/architecture/phase-4-agent-runtime.md).

### Sensitive-file handling

`filesystem.read` and `filesystem.search` apply conservative path and content
heuristics to block common credential/secret files and secret-looking content.
Mutations apply the same sensitive-path and content checks where applicable.
Blocked reads return a generic structured error (`-32017`,
`data.kind = "sensitive_file_access_blocked"`); searches skip sensitive files
and count them as skipped. Tool errors and tool-layer logs do not include file
contents or secret values. These checks are best-effort heuristics with possible
false positives and false negatives and are not a replacement for filesystem
permissions or secret management.

### Resource limits

The daemon bounds client connections, per-client in-flight requests, global
request capacity, outbound queues, request/response sizes, request/read/write
timeouts, concurrent filesystem work, tool traversal/byte/result budgets,
agent session/step/duration/context/result/approval budgets, bounded file
writes, and command worker count, timeout, and combined output via the
validated `ResourceLimits` configuration. Each agent session snapshots the
limits after acquiring its session permit; lowering a limit affects new
sessions rather than cancelling an active one.
Users select a persisted profile
(`low`, default `balanced`, `high`, or validated `custom`) through the local
`limits.get`/`limits.set` IPC methods or the CLI/TUI `/limits` commands. The
daemon remains authoritative: every profile and custom update is validated
against absolute hard caps and the `ordinary_workers + ordinary_queue <= 80`
capacity bound, rejected atomically without changing runtime or persisted state
on failure, and persisted in SQLite under `limits.config` so it survives daemon
restarts. Invalid persisted limits prevent startup (fail closed). `limits.config`
and `permissions.config` are reserved for their dedicated validated APIs;
generic `settings.set` and `settings.delete` reject them.

Runtime updates replace a shared validated snapshot atomically. Existing
permits and in-flight requests finish without being cancelled; new admissions
and new filesystem operations see the updated limits, and lowering a limit does
not drop queued work. Profiles adjust resource budgets only: they cannot disable
filesystem path confinement, `openat2` resolution flags, regular-file checks,
sensitive-file/content protection, same-UID peer checks, or the rule that
`workspace.register` stays local and outside the model-facing tool surface.
Overload and timeout responses are generic structured errors. The settings store
lock is not held during Ollama network requests or filesystem tool work.

## Handling secrets

- Never commit API keys, tokens, passwords, or private keys.
- Use the Linux Secret Service for runtime secrets once that integration exists;
  it is not integrated yet.
- Keep local environment files out of version control; `.env` and `.env.*` are
  ignored except for `.env.example`.
- Read-only workspace tools block common sensitive files as a defense in depth,
  but do not rely on name/content heuristics alone to protect secrets.
- Agent approval prompts, audit events, error messages, and bounded tool results
  avoid raw file contents, write payloads, secrets, and raw sensitive tool
  output; do not add logging paths that bypass these sanitizers.
- Remember that approved commands are not sandboxed and can read any secret
  the daemon user can access. Never approve a command you would not run
  yourself as that user.
- If a secret is committed accidentally, treat it as compromised and rotate it.
