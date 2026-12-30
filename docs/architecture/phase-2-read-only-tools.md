# Phase 2: Read-only workspace tools

Phase 2 adds bounded, read-only workspace inspection to the daemon. The daemon
owns an in-memory registry of selected workspaces, and local IPC clients can
register a directory and call filesystem/project tools against it. This
document describes the Phase 2 baseline; later phases add write/command
primitives (Phase 3) and the permission-gated Agent Runtime and model tool
calling (Phase 4, see [`phase-4-agent-runtime.md`](phase-4-agent-runtime.md)).

## Workspace lifecycle and registration

A client registers an existing absolute directory with `workspace.register`.
The daemon canonicalizes the path once, opens the target directory, and pins its
directory descriptor for the lifetime of the registration. Registrations are
deduplicated by device and inode. The returned identifier (`workspace-1`, ...)
is opaque and required by every filesystem and project tool call.

`workspace.list` returns only the identifier and basename; absolute host paths
are not disclosed to clients. Registrations are session-local, exist only in
daemon memory, and are cleared when the daemon exits. There is no persistent
workspace grant or approval database in this phase.

`workspace.register` is a local daemon IPC method. It is intentionally omitted
from `tools.list`, which exposes only the read-only tools:

- `filesystem.list`
- `filesystem.read`
- `filesystem.search`
- `project.detect`

Model-originated operations must never be allowed to register or expand
workspace roots. Phase 4 keeps `workspace.register` and other local control
methods outside the model-facing tool catalog, rejects model-supplied
`workspace_id`, and requires explicit local approval for mutating or command
access through `agent.run`.

### Same-UID threat model

The IPC trust boundary is the local operating-system user ID:

- The daemon creates its state directory with mode `0700` (and verifies it is
  owned by the daemon user), creates the Unix socket with mode `0600`, and takes
  an exclusive instance lock file with mode `0600`.
- Each accepted IPC connection is checked with `SO_PEERCRED`; a peer with a
  different UID is rejected.
- Within the same UID, local processes are treated as trusted. A malicious or
  compromised process running as the same user can connect to the socket,
  register any directory that user can read, and call the read-only tools. This
  boundary is not a sandbox against same-UID malware, debuggers, `/proc` access,
  a modified daemon binary, or root.
- Workspace registration does not grant filesystem access beyond what the
  daemon user already has. File permissions and mount access still apply; a root
  the daemon cannot open cannot be registered or read.
- There is no persistent approval system and no incomplete approval placeholder.
  Phase 4 adds the local permission/approval/audit layer for model tool calls;
  registration stays local-only and in-memory.

## Protocol and result metadata

The daemon uses newline-delimited JSON-RPC 2.0 over a Unix domain socket.
Requests without an `id` are notifications and do not produce responses,
including when they time out, hit a limit, or fail tool dispatch.

### Tool responses

- `filesystem.list` returns `{"entries":[...],"limit_reached":bool,"metadata":{...}}`.
  The legacy boolean `limit_reached` is retained as an alias for
  `metadata.result_limit_reached` (it does not indicate scan, depth, or skipped
  entries).
- `filesystem.search` returns `{"matches":[...],"limit_reached":bool,"metadata":{...}}`
  with the same compatibility alias.
- `filesystem.read` returns `{"content":string,"bytes":number}` for a bounded,
  UTF-8 regular file.
- `project.detect` returns project types, manifest paths, the explanatory note,
  and the same `metadata` object.

Every bounded result includes:

| Field | Meaning |
| --- | --- |
| `complete` | `true` only when no limit flag is set and `skipped_entries` is zero |
| `result_limit_reached` | An additional result existed beyond `max_entries`/`max_results` (or manifest limit) |
| `scan_budget_exhausted` | The scan-entry budget stopped directory traversal |
| `file_budget_exhausted` | The search file-count budget or per-file size budget stopped or skipped work |
| `byte_budget_exhausted` | The search inspected-byte or returned-excerpt byte budget stopped work |
| `depth_limit_reached` | Recursive listing or project detection reached `max_list_depth` |
| `skipped_entries` | Entries skipped as inaccessible, unsupported, non-UTF-8-named, symlink/unsupported in search/detect, non-regular, binary, or sensitive |

Limit flags are reported only when more work was actually observed. An exact
boundary (for example, exactly `max_entries` entries, exactly the scan-entry
budget, or exactly the search byte/excerpt budget) is complete and does not set
a limit flag. Results never silently present truncated work as complete.
`filesystem.search` does not apply a depth limit; it is bounded by scan entries,
file count, inspected bytes, results, and returned excerpt bytes.

### Error responses

Tool errors use stable JSON-RPC error codes. Security-sensitive failures are
structured and generic; they never include file contents or secret values.

| Code | Meaning |
| ---: | --- |
| `-32700` | Parse error |
| `-32600` | Invalid request |
| `-32601` | Method not found |
| `-32602` | Invalid params, invalid tool arguments, or invalid resource limit |
| `-32603` | Internal/filesystem failure (generic message) |
| `-32010` | Invalid or unknown workspace identifier |
| `-32011` | Workspace root unavailable or invalid |
| `-32012` | Invalid workspace-relative path |
| `-32013` | Path not found, inaccessible, or rejected by path resolution |
| `-32014` | Target is not a regular file |
| `-32015` | File exceeds the configured read limit |
| `-32016` | File is binary or not valid UTF-8 text |
| `-32017` | Sensitive access blocked; `error.data.kind = "sensitive_file_access_blocked"` |
| `-32096` | Daemon overload; `error.data.kind` is `client_in_flight_limit` or `daemon_request_capacity` |
| `-32097` | Connection capacity reached |
| `-32098` | Request execution timeout |
| `-32099` | Response exceeded the configured encoded-size bound |

Settings and Ollama provider methods retain their existing codes and
JSON-RPC behavior, including notifications, model selection, and non-streaming
chat. The provider HTTP request is awaited without holding the SQLite store
lock; the store mutex is acquired only for settings dispatch. Streaming chat is
available through the separate `ollama.chat.stream` method; see
[`chat-streaming.md`](chat-streaming.md).

## Path resolution, entry handling, and Linux requirements

Paths in tool operations must be relative to the registered root. Empty paths,
absolute paths, `..`, unsupported components, and overlong paths are rejected.
Each component is opened relative to a pinned directory descriptor with Linux
`openat2(2)` and all of the following resolution flags:

- `RESOLVE_BENEATH`
- `RESOLVE_NO_SYMLINKS`
- `RESOLVE_NO_MAGICLINKS`
- `RESOLVE_NO_XDEV`

There is no less restrictive fallback. Kernels without `openat2` (Linux before
5.6) fail closed for tool operations. Registration itself canonicalizes the
user-selected absolute path and opens each canonical component with
`O_NOFOLLOW` directory opens before pinning the root descriptor.

Directory entries are classified with `fstatat(..., AT_SYMLINK_NOFOLLOW)`
descriptor metadata, not exclusively with `d_type`. Filesystems or entry types
that do not report `d_type` still work, and unknown/non-text entry types and
non-UTF-8 names are skipped and counted in `skipped_entries`. Listing may show
symlink names (`kind: "symlink"`), but symlinks are never followed. Reading and
searching require a regular file checked after opening; file opens use
`O_NONBLOCK` so special files cannot block the worker, and non-regular targets
are rejected or skipped. Sockets, FIFOs, devices, and other unsupported types
are never read.

The `RESOLVE_NO_XDEV` flag prevents crossing mount boundaries below the
registered root. The workspace root itself may live on any mounted filesystem
the daemon user can access, but mount points, bind mounts, and submounts inside
the root cannot be traversed for listing, reading, searching, or detection;
those attempts fail or are counted as skipped entries. Magic links (for example
procfs magic links) are rejected by `RESOLVE_NO_MAGICLINKS`. Path resolution is
descriptor-anchored to prevent symlink/path replacement races, but a file's
contents can still change concurrently while it is being processed; all
processing remains bounded.

## Sensitive-file policy

Sensitive access protection is a conservative, defense-in-depth filter with two
layers:

1. **Sensitive paths.** Common secret-bearing locations and filenames are
   blocked, including SSH/AWS/GnuPG/Kubernetes/Azure/Docker credential
   directories, cloud/CLI credential directories such as `.config/gcloud`,
   `.env`/`.env.*`/`*.env` variants, netrc/npm/pypi/git credential files, common
   token/credential/secret filenames, private-key and keystore extensions
   (`.pem`, `.key`, `.p12`, `.pfx`, `.jks`, `.keystore`, `.ppk`), `id_rsa`-style
   keys, service-account JSON, and Terraform state files. Resolutions in code
   directories that merely happen to be named like `auth.rs` or
   `credentials.rs` are not blocked by filename alone.
2. **Sensitive content.** Read/search inspect text for private-key blocks,
   secret-looking assignments and colon-separated config/header pairs
   (including camelCase keys such as `privateKey`), and URLs containing
   username/password credentials. Common source-code constructs, obvious
   placeholders (`your_token_here`, `${...}`, `changeme`, `example`, repeated
   mask characters, and similar), and normal identifier/path values are
   excluded to keep ordinary source reads working. Comments are ignored where
   practical.

A blocked `filesystem.read` fails with `-32017` and the structured
`data.kind` marker. `filesystem.search` omits sensitive paths/files and counts
them in `skipped_entries`; it never returns matching excerpts from them. Listing
does not read file contents. The tool layer does not log file contents or
secret values, and error messages are generic.

These checks are heuristics, not a complete information-flow control. They can
miss novel secret formats, secrets without recognizable key names, or secrets
in unsupported encodings/file types, and they can reject legitimate text that
resembles a credential assignment or header. They should not be relied on as
the only protection for highly sensitive data; use filesystem permissions and
keep secrets out of workspaces.

## Resource limits and overload behavior

`manacode-core::ResourceLimits` is the single authoritative daemon-wide limit
configuration. Every value has an absolute validated range (hard cap), including
for `high` and `custom`; invalid limits are rejected atomically and validate at
daemon startup and on every update. Invalid persisted limits prevent the daemon
from starting.

`manacode-core::LimitsConfig` selects a profile (`low`, `balanced` default,
`high`, or `custom`) and stores validated custom values when the `custom`
profile is selected. The daemon persists the selected profile and any custom
values in the SQLite settings store under the reserved setting key
`limits.config`. Generic `settings.set` and `settings.delete` reject reserved
keys (`limits.config` and `permissions.config`) so only the dedicated validated
APIs can modify them. Startup loads and validates that setting; switching
built-in profiles stores the profile with no custom values, and `custom`
requires a full `ResourceLimits` snapshot.

### Profiles

| Limit | Hard range | Low | Balanced (default) | High |
| --- | --- | ---: | ---: | ---: |
| `max_connections` | 1..=64 | 4 | 16 | 32 |
| `active_streams` | 1..=16 | 1 | 4 | 8 |
| `ordinary_workers` | 1..=16 | 1 | 4 | 8 |
| `ordinary_queue` | 0..=64 | 2 | 8 | 16 |
| `outbound_queue_per_connection` | 1..=64 | 4 | 8 | 16 |
| `max_request_bytes` | 4096..=1048576 | 131072 | 1048576 | 1048576 |
| `max_requests_per_client` | 1..=32 | 2 | 8 | 16 |
| `max_response_bytes` | 4096..=4194304 | 524288 | 2097152 | 4194304 |
| `request_timeout_ms` | 1000..=240000 | 120000 | 210000 | 240000 |
| `request_read_timeout_ms` | 1000..=300000 | 120000 | 240000 | 300000 |
| `idle_timeout_ms` | 1000..=60000 | 10000 | 10000 | 30000 |
| `response_timeout_ms` | 1000..=60000 | 10000 | 10000 | 30000 |
| `max_file_bytes` | 4096..=4194304 | 262144 | 1048576 | 4194304 |
| `max_list_entries` | 1..=2000 | 200 | 500 | 1000 |
| `max_list_depth` | 0..=16 | 4 | 8 | 12 |
| `max_search_results` | 1..=500 | 50 | 100 | 250 |
| `max_search_files` | 1..=10000 | 250 | 1000 | 5000 |
| `max_scan_entries` | 1..=50000 | 1000 | 5000 | 20000 |
| `max_search_bytes` | 4096..=268435456 | 8388608 | 33554432 | 134217728 |
| `max_search_text_bytes` | 4096..=4194304 | 65536 | 262144 | 1048576 |
| `filesystem_workers` | 1..=16 | 1 | 4 | 8 |
| `agent_sessions` | 1..=16 | 1 | 4 | 8 |
| `agent_max_steps` | 1..=512 | 64 | 128 | 256 |
| `agent_max_duration_ms` | 1000..=86400000 | 600000 | 1800000 | 3600000 |
| `agent_context_messages` | 2..=2048 | 128 | 256 | 512 |
| `agent_context_bytes` | 4096..=67108864 | 1048576 | 4194304 | 16777216 |
| `agent_tool_result_bytes` | 1024..=8388608 | 262144 | 1048576 | 4194304 |
| `max_tool_calls_per_turn` | 1..=64 | 8 | 16 | 32 |
| `approval_timeout_ms` | 1000..=3600000 | 60000 | 300000 | 600000 |
| `max_file_write_bytes` | 4096..=67108864 | 1048576 | 8388608 | 16777216 |
| `command_workers` | 1..=16 | 1 | 4 | 8 |
| `command_timeout_ms` | 1000..=3600000 | 120000 | 300000 | 600000 |
| `command_output_bytes` | 1024..=16777216 | 524288 | 2097152 | 8388608 |

Additionally, `ordinary_workers + ordinary_queue` must not exceed 80. Values in
`custom` are validated against the same hard ranges and combined capacity limit.
Later phases added the agent, approval, file-write, and command limits shown
above with backward-compatible serde defaults. `active_streams` bounds
concurrent provider/chat calls, including streaming chat requests; see
[`chat-streaming.md`](chat-streaming.md). The legacy `ollama.chat` method
remains non-streaming, while interactive chat uses `ollama.chat.stream`.

Phase 3 adds atomic workspace mutation primitives (`filesystem.write`,
`filesystem.edit`, `filesystem.delete`) and an unsandboxed `command.run`
primitive. Their definitions are still not returned by direct local IPC
`tools.list`; Phase 4 exposes them to the model only through the validated
`agent.run` permission/approval/audit path. See
[`phase-3-mutations-and-commands.md`](phase-3-mutations-and-commands.md) and
[`phase-4-agent-runtime.md`](phase-4-agent-runtime.md).

### Limits IPC and runtime updates

- `limits.get` takes empty params and returns the current snapshot
  `{"profile":string,"limits":{...},"custom":{...}|null}`, where `limits` is the
  effective validated configuration.
- `limits.set` accepts `{"profile":"low"|"balanced"|"high"}` or, for custom,
  `{"profile":"custom","custom":{...}}` (the alias `"limits"` is also accepted).
  Custom updates must provide the complete `ResourceLimits` object. Built-in
  profiles reject custom values, and each request rejects unknown fields.
- Invalid profiles, missing/extra fields, out-of-range values, invalid capacity
  totals, and deserialization errors return `-32602` with an `Invalid limits: ...`
  message. Validation, persistence, and runtime replacement happen atomically
  under the store lock: a failed update changes neither persisted state nor the
  running limits. Notifications still apply valid updates without a response.
- `/limits reset` (and `manacode-cli limits reset`) selects the `balanced`
  profile rather than exposing a separate IPC profile.

The daemon applies updated limits at runtime without recreating semaphores or
dropping queued work. Admission uses runtime-adjustable counters backed by the
shared validated `LimitsHandle` snapshot:

- Existing permits and already-admitted/in-flight requests continue to completion
  under the limits they snapshotted. Lowering a limit does not cancel active
  requests, close existing connections, or discard queued responses.
- New work sees the updated snapshot. If active work is above a lowered limit,
  new admissions are rejected or wait until active count drops below the new
  limit; increasing a limit notifies blocked async admissions so they can run.
- Filesystem tools read the same shared `LimitsHandle` per operation, so updated
  file/list/search/worker budgets apply to new tool work without restarting the
  daemon. In-flight tool operations keep the snapshot they started with.
- Response queues use a fixed channel sized to the hard maximum (64) with a
  runtime gate enforcing `outbound_queue_per_connection`; response
  size/timeout enforcement reads the runtime configuration.

### Daemon and IPC limits

| Limit | Behavior |
| --- | --- |
| `max_connections` | Additional connections receive generic error `-32097`; lowering does not close existing connections |
| `max_requests_per_client` | Per-connection in-flight permits; excess requests get `-32096` / `client_in_flight_limit` |
| `ordinary_workers` | Concurrent ordinary/request execution workers and Ollama chat slots |
| `ordinary_queue` | Bounded daemon request capacity; total request slots = workers + queue; excess gets `-32096` / `daemon_request_capacity` |
| `outbound_queue_per_connection` | Bounded response channel per connection |
| `max_request_bytes` | Maximum accepted request line including terminator; oversized lines get `-32600` and the line is drained before closing |
| `max_response_bytes` | Maximum encoded response including newline; oversized responses fall back to generic `-32099` (with the request id when it fits, otherwise `null`) |
| `request_timeout_ms` | End-to-end request execution timeout; returns `-32098`, notifications get no response |
| `request_read_timeout_ms` | Maximum time to finish a partial request line; timeout closes the connection |
| `idle_timeout_ms` | Idle connection timeout when no request line is partial and no requests are active |
| `response_timeout_ms` | Maximum time to write one response; timeout closes the connection |
| `filesystem_workers` | Maximum concurrent blocking filesystem tool operations |

Request admission uses dynamic per-client and daemon-wide gates, so completed
tasks release capacity even if their task handles have not yet been reaped.
Response writer tasks are bounded by the per-connection outbound queue gate.
Server reads use cancellation-safe `read` operations with a persistent partial
line buffer so completion of an unrelated request cannot discard a partially
read line. The settings SQLite mutex is not held while waiting on network
requests (Ollama chat) or filesystem operations. A request timeout can return
`-32098` while an already-started bounded blocking filesystem operation finishes
in the background and holds its filesystem slot until it completes.

### Read-only tool limits

| Operation | Balanced bound |
| --- | ---: |
| File read | 1 MiB, UTF-8 text only |
| Directory listing | 500 returned entries, depth 8 |
| Search results | 100 matching lines |
| Search files | 1,000 |
| Search and manifest scan entries | 5,000 |
| Search input | 1 KiB |
| Search returned excerpts | 256 KiB |
| Search file bytes inspected | 32 MiB per request |
| Concurrent filesystem operations | 4 |

Every call validates requested depth/entry/result limits against the configured
maximums and fails with invalid params when exceeded. Default excluded directory
names are `.git`, `target`, `node_modules`, `.venv`, and `__pycache__`. These
budgets are resource controls, not security toggles: `low`, `balanced`, `high`,
and `custom` (including maximum allowed values) never disable `openat2` path
confinement, symlink/mount/magic-link protection, regular-file checks,
sensitive-file/content filtering, or same-UID IPC checks.

### CLI and TUI commands

- `manacode-cli limits` (or `limits show`) displays the current profile and
  effective settings; `limits low|balanced|high|reset` selects a profile.
- `manacode-cli limits custom KEY=VALUE ...` fetches the current effective
  limits, applies whitespace/comma-separated overrides to produce a complete
  custom configuration, validates it locally against the same hard ranges, and
  sends `limits.set` with the full custom object.
- In the interactive TUI, `/limits` displays the current profile and settings,
  `/limits low|balanced|high` switches profiles, `/limits reset` restores
  balanced defaults, and `/limits custom` enters an override prompt (or accepts
  inline `KEY=VALUE` overrides) where overrides are merged onto the current
  effective limits. `Esc` or `cancel` exits custom mode without changes.
- Successful updates produce a visible status/message confirmation in the TUI
  and a limits snapshot from the CLI; failed validation reports the daemon error
  and leaves the previous profile/config active.

## Project detection and limitations

Project detection recognizes Cargo, npm, Python, CMake, Make, Gradle, and
Android manifest markers. It reports marker paths and completeness metadata and
does not claim that a manifest proves the project is fully understood.

Current limitations:

- Linux only; read-only tools require `openat2` (kernel 5.6 or newer) and fail
  closed without it.
- Mount points below a workspace root are not traversed due to
  `RESOLVE_NO_XDEV`.
- Sensitive-file detection is best-effort and can have false positives and
  false negatives.
- Same-UID processes are trusted by the local IPC boundary.
- Workspaces are in-memory only; there are no persistent workspace grants.
- Phase 4 adds the Agent Runtime and model tool calling under local
  approval/audit; persistent secret storage remains future work. Write and
  command primitives remain unavailable through direct local IPC tool methods
  and are reachable only through the validated agent runtime path.
