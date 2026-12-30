# Phase 3: Workspace mutations and command execution

Phase 3 adds bounded workspace file mutations, a command runner, and a strict
HTTP response-body cap. Phase 4 now exposes these primitives to the model only
through the provider-agnostic Agent Runtime and its explicit permission,
single-use approval, and fail-closed audit path. Direct local IPC still does
not dispatch mutation or command methods; they are reachable only as validated
tool calls inside `agent.run`. See
[`phase-4-agent-runtime.md`](phase-4-agent-runtime.md).

## Approval boundary

`manacode_tools::tool_definitions()` still returns only the four read-only
tools exposed by `tools.list`:

- `filesystem.list`
- `filesystem.read`
- `filesystem.search`
- `project.detect`

`manacode_tools::mutating_tool_definitions()` returns the permission-gated
tools separately:

- `filesystem.write` — create or atomically replace one bounded UTF-8 file
- `filesystem.edit` — atomically replace exact text in one bounded UTF-8 file
- `filesystem.delete` — delete one regular file, never a directory or root
- `command.run` — run an explicit executable and argument array

`all_tool_definitions()` combines both sets for permission-aware consumers.
The Phase 4 agent catalog exposes the explicit eight-tool allowlist to the
model with `workspace_id` stripped and supplied by the server, so these tools
are reachable through `agent.run` only after catalog validation, policy
evaluation, approval when required, and audit-before-execution. Direct local
IPC `dispatch_tools` still returns method-not-found for `filesystem.write`,
`filesystem.edit`, and `filesystem.delete`, and `command.run` is not part of
the direct tool-method router.

## File mutations

`WorkspaceRegistry` exposes `write_file`, `edit_file`, and `delete_file`.
All three:

- require a workspace identifier pinned to a directory descriptor at
  registration time;
- parse only relative paths with normal components (no absolute paths, `.`,
  `..`, NUL, or trailing parent components);
- resolve every parent directory relative to the pinned root with
  `openat2` and `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS |
  RESOLVE_NO_MAGICLINKS | RESOLVE_NO_XDEV`;
- reject sensitive paths using the same conservative path heuristics as the
  read tools;
- reject symlinks, directories, special files, and hard-linked files
  (`st_nlink > 1`) through `fstatat(..., AT_SYMLINK_NOFOLLOW)` and `fstat`
  metadata; and
- return generic structured errors that do not include file contents or
  secret values.

Writes and edits use a bounded, atomic replacement sequence:

1. Open an exclusive temporary file `.manacode-tmp-<pid>-<n>` in the pinned
   parent directory with `O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC` and the
   same `openat2` resolution flags.
2. Restore owner-only permissions on the pinned descriptor, write the bounded
   content, apply the target mode masked to `0777` (preserving existing
   permission bits on replacement; new files use `0600`), and `fsync` the temp
   file.
3. `renameat` the temporary file over the target inside the pinned parent,
   then best-effort `fsync` the parent directory.
4. On any failure, unlink the temporary file through the pinned parent
   descriptor; no partial target is left behind.

The size of written and edited files is bounded by
`ResourceLimits::max_file_write_bytes`. Edits require `old_text` to be
non-empty and, unless `replace_all` is true, to match exactly once. Existing
file mode is preserved, but extended attributes and ACLs are not.

Deletion validates that the target is a single-link regular file and then
calls `unlinkat(..., NoRemoveDir)` relative to the pinned parent. Workspace
roots and directories cannot be deleted, and symlinks are never followed.
The path-sensitive check applies to deletion; deletion does not read file
contents.

## Command runner

`WorkspaceRegistry::run_command` and `run_command_cancellable` execute a
caller-provided executable and explicit argument array directly with
`tokio::process::Command`; no shell is inserted implicitly, and arguments are
never shell-expanded. Executable names/paths and arguments are bounded
(4096-byte executable, 256 arguments, 16 KiB per argument, 128 KiB total,
no NUL or control characters in the executable). Direct privilege-elevation
helper names (`sudo`, `su`, `doas`, `pkexec`, `runuser`) are rejected by
basename as a defense-in-depth check.

`cwd` is a workspace-relative path resolved through the same pinned
`openat2` directory checks (allow `"."` for the workspace root). The child
directory is passed as the pinned descriptor's `/proc/self/fd/<n>` path while
the parent keeps the descriptor open until spawning completes. This requires
Linux `openat2` (kernel 5.6+) and a mounted procfs.

The child receives:

- a scrubbed environment containing only an allowlist of daemon variables
  (`PATH`, `HOME`, `USER`, `LOGNAME`, `LANG`, `LC_ALL`, `LC_CTYPE`, `TERM`,
  `TZ`, `TMPDIR`, `RUSTUP_HOME`, `CARGO_HOME`), with a fixed fallback `PATH`;
- null stdin so interactive commands cannot hang waiting for input;
- its own process group (`process_group(0)`) and `kill_on_drop(true)`.

stdout and stderr share one pipe and one buffer bounded by
`command_output_bytes`, decoded lossily as UTF-8. Output beyond the cap is
drained and discarded while `truncated` is set. `CommandResult` reports
`exit_code`, `success`, `output`, `truncated`, `timed_out`, `cancelled`, and
`duration_ms`. Nonzero exit codes are returned as structured results, not
spawn errors.

Concurrency is bounded by `ResourceLimits::command_workers` through an async
permit gate with the same notify-before-check wakeup discipline as the daemon
gates. Limit increases wake queued callers when the daemon invokes `WorkspaceRegistry::notify_limits_changed`;
the daemon `limits.set` path already invokes it together with the other gate
notifications. Limit decreases affect only new admissions and never revoke
in-flight permits. Cancellation is honored while queued for a permit and
during execution.

The timeout is enforced after permit admission and spawn. Timeout or external
cancellation kills the whole process group with `SIGKILL` while the child is
still unreaped (avoiding PID-reuse races), reaps the leader with a bounded
wait, and collects any remaining buffered output briefly. After a normal
child exit, pipe draining has a short bounded grace period so a lingering
descendant holding the pipe cannot stall completion.

### Commands are not sandboxed

Commands execute with the daemon user's full filesystem, network, process, and
supplementary-group privileges. The pinned cwd, scrubbed environment, output
bound, timeout, and process-group kill are resource and hygiene controls, not
a security sandbox. A command can read or modify anything the daemon user can
access, use the network, or deliberately escape the process group (for
example with `setsid`). Only explicit, locally approved commands should ever
reach this runner; in Phase 4 that means the validated `agent.run` path under
the permission/approval/audit layer. Command execution does not confine the
process to the workspace.

## Provider HTTP response cap

`manacode-provider` enforces `MAX_RESPONSE_BODY_BYTES = 16 MiB` on Ollama HTTP
responses for both `/api/tags` and `/api/chat`. A declared `Content-Length`
above the cap is rejected before reading the body; streamed or chunked bodies
are accumulated with checked arithmetic and rejected as
`ProviderError::InvalidResponse` as soon as the cap is exceeded. Mock HTTP
tests cover declared-length rejection without body wait, chunked and
streamed overflow, and exact-bound versus one-byte-over boundaries for models
and chat.

## Verification scope

Tool tests cover traversal/absolute/NUL paths, symlink and hard-link attacks,
sensitive paths/content, exact/over write bounds, failed atomic replacement
cleanup, normal deletion and root/directory refusal, exact/over combined output
bounds, nonzero exit codes, invalid commands/arguments/cwd, timeout and
cancellation process-group cleanup, queued cancellation, and command-worker
limit increases/decreases. Provider tests cover the bounded response behavior.

## Remaining integration gaps

- Phase 4 routes every mutation and command invocation through the permission
  manager, approval/audit path, and validated tool catalog; direct local IPC
  still does not expose these primitives. See
  [`phase-4-agent-runtime.md`](phase-4-agent-runtime.md).
- The command runner's `/proc/self/fd` cwd and temp-file reopen rely on procfs
  being mounted; the daemon already requires Linux `openat2`. Failure to
  resolve fails closed with a structured filesystem/command error.
- Parent directories are resolved without symlink traversal, existing symlink
  targets are rejected, and replacement never follows the final component. As
  with any pathname API, concurrent same-user modification of the workspace
  can replace sibling directory entries; the pinned-descriptor operations
  rename/unlink directory entries without following attacker-controlled
  symlinks to outside the workspace.
- Commands are explicitly unsandboxed; true containment would require an
  additional sandboxing dependency and is not provided by this phase.
