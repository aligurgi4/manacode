//! Bounded, workspace-scoped project inspection, mutation, and command tools.

mod command;
mod mutate;

pub use command::CommandResult;
pub use mutate::{DeleteResult, EditResult, WriteResult};

use manacode_core::{LimitsHandle, ResourceLimits};
use nix::{
    dir::{Dir, Type as DirType},
    fcntl::{open, openat, openat2, AtFlags, OFlag, OpenHow, ResolveFlag},
    sys::stat::{fstatat, Mode, SFlag},
    unistd::{close, read},
};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    ffi::OsStr,
    fs,
    os::unix::io::RawFd,
    path::{Component, Path},
    sync::{Arc, RwLock},
};
use thiserror::Error;

const EXCLUDED: &[&str] = &[".git", "target", "node_modules", ".venv", "__pycache__"];

/// Workspace descriptor returned to the local client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkspaceInfo {
    /// Opaque daemon-local workspace identifier.
    pub id: String,
    /// Human-readable directory name, without its absolute host path.
    pub name: String,
}

/// A single listed entry, relative to its registered workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileEntry {
    /// Relative path using `/` separators.
    pub path: String,
    /// Entry kind: `file`, `directory`, or `symlink`.
    pub kind: String,
}

/// A search result for one matching text line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchMatch {
    /// Relative file path using `/` separators.
    pub path: String,
    /// One-based line number.
    pub line: usize,
    /// Bounded matching line excerpt.
    pub excerpt: String,
}

/// Metadata describing whether a bounded operation returned all available data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResultMetadata {
    /// True only when traversal completed without truncation or skipped entries.
    pub complete: bool,
    /// True when at least one additional result existed beyond the result limit.
    pub result_limit_reached: bool,
    /// True when the directory-entry scan budget stopped traversal.
    pub scan_budget_exhausted: bool,
    /// True when the file-count or per-file-size budget stopped or skipped work.
    pub file_budget_exhausted: bool,
    /// True when the inspected-byte or returned-excerpt byte budget stopped search work.
    pub byte_budget_exhausted: bool,
    /// True when recursive scanning stopped at its configured depth bound.
    pub depth_limit_reached: bool,
    /// Number of entries skipped because they were inaccessible, unsupported, or filtered.
    pub skipped_entries: usize,
}

impl Default for ResultMetadata {
    fn default() -> Self {
        Self {
            complete: true,
            result_limit_reached: false,
            scan_budget_exhausted: false,
            file_budget_exhausted: false,
            byte_budget_exhausted: false,
            depth_limit_reached: false,
            skipped_entries: 0,
        }
    }
}

impl ResultMetadata {
    fn finish(&mut self) {
        self.complete = !(self.result_limit_reached
            || self.scan_budget_exhausted
            || self.file_budget_exhausted
            || self.byte_budget_exhausted
            || self.depth_limit_reached
            || self.skipped_entries > 0);
    }
}

/// Bounded tool result and its completeness metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BoundedResult<T> {
    /// Result entries returned by the operation.
    pub items: T,
    /// Reasons the result may be incomplete.
    pub metadata: ResultMetadata,
}

/// Detected project family and manifests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProjectDetection {
    /// Detected project families, in stable order.
    pub project_types: Vec<String>,
    /// Relevant manifest paths relative to the workspace.
    pub manifests: Vec<String>,
    /// A reminder that manifest detection is not complete project understanding.
    pub note: String,
    /// Completeness and scan-limit information.
    pub metadata: ResultMetadata,
}

/// Public tool description suitable for discovery by IPC clients.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ToolDefinition {
    /// Stable method name.
    pub name: &'static str,
    /// Short human-readable purpose.
    pub description: &'static str,
    /// JSON Schema object describing accepted parameters.
    pub input_schema: Value,
}

/// Describes the read-only tools currently exposed by local IPC.
#[must_use]
pub fn tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "filesystem.list",
            description: "List bounded workspace entries.",
            input_schema: json!({"type":"object","required":["workspace_id"],"properties":{"workspace_id":{"type":"string"},"path":{"type":"string","default":"."},"recursive":{"type":"boolean","default":false},"max_depth":{"type":"integer","minimum":0,"maximum":8,"default":2},"max_entries":{"type":"integer","minimum":1,"maximum":500,"default":200}},"additionalProperties":false}),
        },
        ToolDefinition {
            name: "filesystem.read",
            description: "Read a bounded UTF-8 file from a workspace.",
            input_schema: json!({"type":"object","required":["workspace_id","path"],"properties":{"workspace_id":{"type":"string"},"path":{"type":"string"}},"additionalProperties":false}),
        },
        ToolDefinition {
            name: "filesystem.search",
            description: "Search bounded text files inside a workspace.",
            input_schema: json!({"type":"object","required":["workspace_id","query"],"properties":{"workspace_id":{"type":"string"},"path":{"type":"string","default":"."},"query":{"type":"string","minLength":1,"maxLength":1024},"max_results":{"type":"integer","minimum":1,"maximum":100,"default":50}},"additionalProperties":false}),
        },
        ToolDefinition {
            name: "project.detect",
            description: "Detect common project manifests in a workspace.",
            input_schema: json!({"type":"object","required":["workspace_id"],"properties":{"workspace_id":{"type":"string"}},"additionalProperties":false}),
        },
    ]
}

/// Describes the permission-gated workspace mutation and command tools.
///
/// These definitions are not advertised by local IPC until the agent runtime
/// routes every invocation through its explicit permission/approval layer.
#[must_use]
pub fn mutating_tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "filesystem.write",
            description: "Atomically create or replace a bounded UTF-8 file inside a workspace.",
            input_schema: json!({"type":"object","required":["workspace_id","path","content"],"properties":{"workspace_id":{"type":"string"},"path":{"type":"string"},"content":{"type":"string"}},"additionalProperties":false}),
        },
        ToolDefinition {
            name: "filesystem.edit",
            description: "Atomically replace exact text in a bounded UTF-8 workspace file.",
            input_schema: json!({"type":"object","required":["workspace_id","path","old_text","new_text"],"properties":{"workspace_id":{"type":"string"},"path":{"type":"string"},"old_text":{"type":"string","minLength":1},"new_text":{"type":"string"},"replace_all":{"type":"boolean","default":false}},"additionalProperties":false}),
        },
        ToolDefinition {
            name: "filesystem.delete",
            description: "Delete one regular file inside a workspace without removing directories.",
            input_schema: json!({"type":"object","required":["workspace_id","path"],"properties":{"workspace_id":{"type":"string"},"path":{"type":"string"}},"additionalProperties":false}),
        },
        ToolDefinition {
            name: "command.run",
            description: "Run an explicit executable and argument array in a workspace directory as the daemon user (not sandboxed).",
            input_schema: json!({"type":"object","required":["workspace_id","executable","args"],"properties":{"workspace_id":{"type":"string"},"executable":{"type":"string","minLength":1},"args":{"type":"array","items":{"type":"string"}},"cwd":{"type":"string","default":"."}},"additionalProperties":false}),
        },
    ]
}

/// Returns read-only and permission-gated workspace tool definitions in stable order.
#[must_use]
pub fn all_tool_definitions() -> Vec<ToolDefinition> {
    let mut tools = tool_definitions();
    tools.extend(mutating_tool_definitions());
    tools
}

/// Workspace registration, validation, or read operation failed.
#[derive(Debug, Error)]
pub enum ToolError {
    /// Workspace identifier is unknown or malformed.
    #[error("invalid workspace identifier")]
    InvalidWorkspace,
    /// Workspace root could not be registered safely.
    #[error("workspace root is unavailable or is not a directory")]
    InvalidWorkspaceRoot,
    /// Requested path is absolute, traverses upward, or has unsupported components.
    #[error("path must be relative to the workspace and must not contain parent traversal")]
    InvalidPath,
    /// Target does not exist or is not accessible as the requested type.
    #[error("workspace path was not found or is inaccessible")]
    NotFound,
    /// Target is a directory where a regular file was required.
    #[error("workspace path is not a regular file")]
    NotFile,
    /// File exceeded the configured byte bound.
    #[error("file exceeds the {limit} byte limit")]
    TooLarge {
        /// Maximum accepted file size in bytes.
        limit: usize,
    },
    /// File content is binary or not valid UTF-8 text.
    #[error("file is binary or is not valid UTF-8 text")]
    Binary,
    /// Access was blocked because a path or its contents may contain secrets.
    #[error("sensitive file access is blocked")]
    Sensitive,
    /// Target is a hard-linked file that may alias data outside the workspace.
    #[error("hard-linked files cannot be modified")]
    HardLink,
    /// Edit target text did not occur in the file.
    #[error("edit target text was not found")]
    NoMatch,
    /// Edit target text occurred more than once without `replace_all`.
    #[error("edit target text matched more than once")]
    AmbiguousMatch,
    /// Search query or arguments are invalid.
    #[error("invalid tool arguments")]
    InvalidArguments,
    /// Executable or argument array is invalid or disallowed.
    #[error("invalid or disallowed command")]
    InvalidCommand,
    /// Command process could not be started.
    #[error("command could not be started")]
    CommandSpawn,
    /// Internal descriptor or registry failure.
    #[error("filesystem operation failed")]
    Io,
}

struct Fd(RawFd);

impl Drop for Fd {
    fn drop(&mut self) {
        let _ = close(self.0);
    }
}

struct Workspace {
    info: WorkspaceInfo,
    root: Fd,
}

/// Daemon-owned registry of approved workspace roots.
///
/// Registrations are intentionally in-memory for this phase. A daemon restart
/// clears them, and each registration pins an opened directory descriptor.
pub struct WorkspaceRegistry {
    workspaces: RwLock<Vec<Workspace>>,
    limits: LimitsHandle,
    command_gate: Arc<command::CommandGate>,
}

impl Default for WorkspaceRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkspaceRegistry {
    /// Creates an empty daemon-local registry.
    #[must_use]
    pub fn new() -> Self {
        Self::with_limits(ResourceLimits::default())
            .expect("the built-in resource limits must be valid")
    }

    /// Creates a registry using validated daemon-wide resource limits.
    pub fn with_limits(limits: ResourceLimits) -> Result<Self, manacode_core::ResourceLimitsError> {
        let limits = LimitsHandle::from_limits(limits)?;
        Ok(Self::with_handle(limits))
    }

    /// Creates a registry that reads limits from a shared daemon handle.
    #[must_use]
    pub fn with_shared_limits(limits: LimitsHandle) -> Self {
        Self::with_handle(limits)
    }

    fn with_handle(limits: LimitsHandle) -> Self {
        let command_gate = Arc::new(command::CommandGate::new(limits.clone()));
        Self {
            workspaces: RwLock::new(Vec::new()),
            limits,
            command_gate,
        }
    }

    /// Wakes command admissions waiting for a command-worker limit increase.
    ///
    /// Callers that replace the shared limits handle after raising
    /// `command_workers` should invoke this so queued commands re-check capacity.
    pub fn notify_limits_changed(&self) {
        self.command_gate.notify_limits_changed();
    }

    fn snapshot_limits(&self) -> ResourceLimits {
        self.limits.limits()
    }

    fn pinned_root(&self, workspace_id: &str) -> Result<Fd, ToolError> {
        let workspaces = self.workspaces.read().map_err(|_| ToolError::Io)?;
        let workspace = find_workspace(&workspaces, workspace_id)?;
        Ok(Fd(duplicate_fd(workspace.root.0)?))
    }

    /// Canonicalizes and pins an existing directory as a workspace.
    pub fn register(&self, root: &Path) -> Result<WorkspaceInfo, ToolError> {
        if !root.is_absolute() {
            return Err(ToolError::InvalidWorkspaceRoot);
        }
        let canonical = fs::canonicalize(root).map_err(|_| ToolError::InvalidWorkspaceRoot)?;
        if !canonical.is_dir() {
            return Err(ToolError::InvalidWorkspaceRoot);
        }
        let descriptor = open_absolute_directory(&canonical)?;
        let mut workspaces = self.workspaces.write().map_err(|_| ToolError::Io)?;
        if let Some(existing) = workspaces.iter().find(|workspace| {
            nix::sys::stat::fstat(workspace.root.0)
                .ok()
                .zip(nix::sys::stat::fstat(descriptor.0).ok())
                .is_some_and(|(a, b)| a.st_dev == b.st_dev && a.st_ino == b.st_ino)
        }) {
            return Ok(existing.info.clone());
        }
        let id = format!("workspace-{}", workspaces.len() + 1);
        let name = canonical
            .file_name()
            .and_then(OsStr::to_str)
            .filter(|name| !name.is_empty())
            .unwrap_or("workspace")
            .to_owned();
        let info = WorkspaceInfo { id, name };
        workspaces.push(Workspace {
            info: info.clone(),
            root: descriptor,
        });
        Ok(info)
    }

    /// Lists registered workspaces without disclosing their absolute paths.
    pub fn list(&self) -> Result<Vec<WorkspaceInfo>, ToolError> {
        self.workspaces
            .read()
            .map(|workspaces| {
                workspaces
                    .iter()
                    .map(|workspace| workspace.info.clone())
                    .collect()
            })
            .map_err(|_| ToolError::Io)
    }

    /// Lists entries in a workspace, optionally descending to a bounded depth.
    pub fn list_files(
        &self,
        workspace_id: &str,
        path: &str,
        recursive: bool,
        max_depth: usize,
        max_entries: usize,
    ) -> Result<BoundedResult<Vec<FileEntry>>, ToolError> {
        let limits = self.snapshot_limits();
        if max_depth > limits.max_list_depth as usize
            || max_entries == 0
            || max_entries > limits.max_list_entries as usize
        {
            return Err(ToolError::InvalidArguments);
        }
        let components = parse_relative(path, true)?;
        let workspaces = self.workspaces.read().map_err(|_| ToolError::Io)?;
        let workspace = find_workspace(&workspaces, workspace_id)?;
        let start = open_directory(workspace.root.0, &components)?;
        let mut pending = VecDeque::from([(start, components, 0usize)]);
        let mut entries = Vec::new();
        let mut metadata = ResultMetadata::default();
        let mut scanned = 0usize;
        while let Some((directory, parent, depth)) = pending.pop_front() {
            let mut dir = Dir::from_fd(duplicate_fd(directory.0)?).map_err(|_| ToolError::Io)?;
            for entry in dir.iter() {
                let entry = entry.map_err(|_| ToolError::Io)?;
                let Ok(name) = entry.file_name().to_str() else {
                    metadata.skipped_entries += 1;
                    continue;
                };
                if name == "." || name == ".." || EXCLUDED.contains(&name) {
                    continue;
                }
                if scanned >= limits.max_scan_entries as usize {
                    metadata.scan_budget_exhausted = true;
                    metadata.finish();
                    return Ok(BoundedResult {
                        items: entries,
                        metadata,
                    });
                }
                scanned += 1;
                let kind = match entry_kind(directory.0, name) {
                    Ok(Some(DirType::Directory)) => "directory",
                    Ok(Some(DirType::File)) => "file",
                    Ok(Some(DirType::Symlink)) => "symlink",
                    Ok(_) => {
                        metadata.skipped_entries += 1;
                        continue;
                    }
                    Err(_) => {
                        metadata.skipped_entries += 1;
                        continue;
                    }
                };
                // Only mark the result limited after observing an additional entry.
                if entries.len() == max_entries {
                    metadata.result_limit_reached = true;
                    metadata.finish();
                    return Ok(BoundedResult {
                        items: entries,
                        metadata,
                    });
                }
                let mut child = parent.clone();
                child.push(name.to_owned());
                entries.push(FileEntry {
                    path: display_components(&child),
                    kind: kind.to_owned(),
                });
                if recursive && kind == "directory" {
                    if depth < max_depth {
                        match open_directory(directory.0, &[name.to_owned()]) {
                            Ok(child_dir) => pending.push_back((child_dir, child, depth + 1)),
                            Err(_) => metadata.skipped_entries += 1,
                        }
                    } else {
                        metadata.depth_limit_reached = true;
                    }
                }
            }
        }
        metadata.finish();
        Ok(BoundedResult {
            items: entries,
            metadata,
        })
    }

    /// Reads a bounded UTF-8 regular file inside a workspace.
    pub fn read_file(&self, workspace_id: &str, path: &str) -> Result<String, ToolError> {
        let limits = self.snapshot_limits();
        let components = parse_relative(path, false)?;
        if sensitive_path(&components) {
            return Err(ToolError::Sensitive);
        }
        let workspaces = self.workspaces.read().map_err(|_| ToolError::Io)?;
        let workspace = find_workspace(&workspaces, workspace_id)?;
        let (parent, name) = split_parent(&components)?;
        let parent_fd = open_directory(workspace.root.0, parent)?;
        let file_fd = open_file(parent_fd.0, name)?;
        let stat = nix::sys::stat::fstat(file_fd.0).map_err(|_| ToolError::NotFound)?;
        if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG {
            return Err(ToolError::NotFile);
        }
        if stat.st_size < 0 || stat.st_size as usize > limits.max_file_bytes as usize {
            return Err(ToolError::TooLarge {
                limit: limits.max_file_bytes as usize,
            });
        }
        let bytes = read_bounded(file_fd.0, limits.max_file_bytes as usize)?;
        if sensitive_content(&bytes) {
            return Err(ToolError::Sensitive);
        }
        text_from_bytes(&bytes)
    }

    /// Searches regular UTF-8 files under a workspace with bounded traversal and output.
    pub fn search(
        &self,
        workspace_id: &str,
        path: &str,
        query: &str,
        max_results: usize,
    ) -> Result<BoundedResult<Vec<SearchMatch>>, ToolError> {
        let limits = self.snapshot_limits();
        if query.is_empty()
            || query.len() > 1024
            || max_results == 0
            || max_results > limits.max_search_results as usize
        {
            return Err(ToolError::InvalidArguments);
        }
        let components = parse_relative(path, true)?;
        let workspaces = self.workspaces.read().map_err(|_| ToolError::Io)?;
        let workspace = find_workspace(&workspaces, workspace_id)?;
        let start = open_directory(workspace.root.0, &components)?;
        let mut pending = VecDeque::from([(start, components)]);
        let mut results = Vec::new();
        let mut files_seen = 0usize;
        let mut entries_seen = 0usize;
        let mut bytes_seen = 0usize;
        let mut returned_bytes = 0usize;
        let mut metadata = ResultMetadata::default();
        let needle = query.to_lowercase();
        while let Some((directory, parent)) = pending.pop_front() {
            let mut dir = Dir::from_fd(duplicate_fd(directory.0)?).map_err(|_| ToolError::Io)?;
            for entry in dir.iter() {
                let entry = entry.map_err(|_| ToolError::Io)?;
                let Ok(name) = entry.file_name().to_str() else {
                    metadata.skipped_entries += 1;
                    continue;
                };
                if name == "." || name == ".." || EXCLUDED.contains(&name) {
                    continue;
                }
                if entries_seen >= limits.max_scan_entries as usize {
                    metadata.scan_budget_exhausted = true;
                    metadata.finish();
                    return Ok(BoundedResult {
                        items: results,
                        metadata,
                    });
                }
                entries_seen += 1;
                let mut child = parent.clone();
                child.push(name.to_owned());
                let kind = match entry_kind(directory.0, name) {
                    Ok(Some(kind)) => kind,
                    Ok(None) => {
                        metadata.skipped_entries += 1;
                        continue;
                    }
                    Err(_) => {
                        metadata.skipped_entries += 1;
                        continue;
                    }
                };
                match kind {
                    DirType::Directory => {
                        if sensitive_path(&child) {
                            metadata.skipped_entries += 1;
                            continue;
                        }
                        if pending.len() + files_seen >= limits.max_search_files as usize {
                            metadata.file_budget_exhausted = true;
                            continue;
                        }
                        match open_directory(directory.0, &[name.to_owned()]) {
                            Ok(child_dir) => pending.push_back((child_dir, child)),
                            Err(_) => metadata.skipped_entries += 1,
                        }
                    }
                    DirType::File => {
                        if sensitive_path(&child) {
                            metadata.skipped_entries += 1;
                            continue;
                        }
                        if files_seen >= limits.max_search_files as usize {
                            metadata.file_budget_exhausted = true;
                            metadata.finish();
                            return Ok(BoundedResult {
                                items: results,
                                metadata,
                            });
                        }
                        files_seen += 1;
                        let Ok(file_fd) = open_file(directory.0, name) else {
                            metadata.skipped_entries += 1;
                            continue;
                        };
                        let Ok(stat) = nix::sys::stat::fstat(file_fd.0) else {
                            metadata.skipped_entries += 1;
                            continue;
                        };
                        if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG
                        {
                            metadata.skipped_entries += 1;
                            continue;
                        }
                        if stat.st_size < 0
                            || stat.st_size as usize > limits.max_file_bytes as usize
                        {
                            metadata.skipped_entries += 1;
                            metadata.file_budget_exhausted = true;
                            continue;
                        }
                        if stat.st_size == 0 {
                            continue;
                        }
                        let remaining =
                            (limits.max_search_bytes as usize).saturating_sub(bytes_seen);
                        if remaining == 0 {
                            metadata.byte_budget_exhausted = true;
                            metadata.finish();
                            return Ok(BoundedResult {
                                items: results,
                                metadata,
                            });
                        }
                        let read_limit = remaining.min(limits.max_file_bytes as usize);
                        if stat.st_size as usize > read_limit {
                            if read_limit < limits.max_file_bytes as usize {
                                metadata.byte_budget_exhausted = true;
                            } else {
                                metadata.file_budget_exhausted = true;
                            }
                            metadata.finish();
                            return Ok(BoundedResult {
                                items: results,
                                metadata,
                            });
                        }
                        let bytes = match read_bounded(file_fd.0, read_limit) {
                            Ok(bytes) => bytes,
                            Err(ToolError::TooLarge { .. }) => {
                                if read_limit < limits.max_file_bytes as usize {
                                    metadata.byte_budget_exhausted = true;
                                    metadata.finish();
                                    return Ok(BoundedResult {
                                        items: results,
                                        metadata,
                                    });
                                }
                                metadata.skipped_entries += 1;
                                metadata.file_budget_exhausted = true;
                                continue;
                            }
                            Err(_) => {
                                metadata.skipped_entries += 1;
                                continue;
                            }
                        };
                        bytes_seen += bytes.len();
                        if sensitive_content(&bytes) {
                            metadata.skipped_entries += 1;
                            continue;
                        }
                        let Ok(text) = text_from_bytes(&bytes) else {
                            metadata.skipped_entries += 1;
                            continue;
                        };
                        for (index, line) in text.lines().enumerate() {
                            if line.to_lowercase().contains(&needle) {
                                if results.len() == max_results {
                                    metadata.result_limit_reached = true;
                                    metadata.finish();
                                    return Ok(BoundedResult {
                                        items: results,
                                        metadata,
                                    });
                                }
                                let excerpt: String = line.chars().take(240).collect();
                                let size = excerpt.len();
                                if returned_bytes + size > limits.max_search_text_bytes as usize {
                                    metadata.byte_budget_exhausted = true;
                                    metadata.finish();
                                    return Ok(BoundedResult {
                                        items: results,
                                        metadata,
                                    });
                                }
                                returned_bytes += size;
                                results.push(SearchMatch {
                                    path: display_components(&child),
                                    line: index + 1,
                                    excerpt,
                                });
                            }
                        }
                    }
                    _ => metadata.skipped_entries += 1,
                }
            }
        }
        metadata.finish();
        Ok(BoundedResult {
            items: results,
            metadata,
        })
    }

    /// Detects project families by bounded recursive manifest discovery.
    pub fn detect(&self, workspace_id: &str) -> Result<ProjectDetection, ToolError> {
        let limits = self.snapshot_limits();
        let workspaces = self.workspaces.read().map_err(|_| ToolError::Io)?;
        let workspace = find_workspace(&workspaces, workspace_id)?;
        let root = open_directory(workspace.root.0, &[])?;
        let max_depth = limits.max_list_depth as usize;
        let mut pending = VecDeque::from([(root, Vec::<String>::new(), 0usize)]);
        let mut manifests = Vec::new();
        let mut visited = 0usize;
        let mut metadata = ResultMetadata::default();
        loop {
            let Some((directory, parent, depth)) = pending.pop_front() else {
                break;
            };
            let mut dir = Dir::from_fd(duplicate_fd(directory.0)?).map_err(|_| ToolError::Io)?;
            for entry in dir.iter() {
                let entry = entry.map_err(|_| ToolError::Io)?;
                let Ok(name) = entry.file_name().to_str() else {
                    metadata.skipped_entries += 1;
                    continue;
                };
                if name == "." || name == ".." || EXCLUDED.contains(&name) {
                    continue;
                }
                if visited >= limits.max_scan_entries as usize {
                    metadata.scan_budget_exhausted = true;
                    break;
                }
                visited += 1;
                let mut child = parent.clone();
                child.push(name.to_owned());
                match entry_kind(directory.0, name) {
                    Ok(Some(DirType::Directory)) if depth < max_depth => {
                        match open_directory(directory.0, &[name.to_owned()]) {
                            Ok(child_dir) => pending.push_back((child_dir, child, depth + 1)),
                            Err(_) => metadata.skipped_entries += 1,
                        }
                    }
                    Ok(Some(DirType::Directory)) => metadata.depth_limit_reached = true,
                    Ok(Some(DirType::File)) if is_manifest(name) => {
                        if manifests.len() >= limits.max_list_entries as usize {
                            metadata.result_limit_reached = true;
                            break;
                        }
                        manifests.push(display_components(&child));
                    }
                    Ok(Some(DirType::File)) => {}
                    Ok(Some(DirType::Symlink)) => metadata.skipped_entries += 1,
                    _ => metadata.skipped_entries += 1,
                }
            }
            if metadata.result_limit_reached || metadata.scan_budget_exhausted {
                break;
            }
        }
        manifests.sort();
        manifests.dedup();
        let mut project_types = Vec::new();
        let names: Vec<&str> = manifests
            .iter()
            .filter_map(|path| Path::new(path).file_name().and_then(OsStr::to_str))
            .collect();
        for (project_type, present) in [
            ("rust-cargo", names.contains(&"Cargo.toml")),
            ("node-npm", names.contains(&"package.json")),
            (
                "python",
                names.iter().any(|name| {
                    matches!(*name, "pyproject.toml" | "setup.py" | "requirements.txt")
                }),
            ),
            ("cmake", names.contains(&"CMakeLists.txt")),
            (
                "make",
                names
                    .iter()
                    .any(|name| matches!(*name, "Makefile" | "makefile" | "GNUmakefile")),
            ),
            (
                "gradle",
                names.iter().any(|name| {
                    matches!(
                        *name,
                        "settings.gradle"
                            | "settings.gradle.kts"
                            | "build.gradle"
                            | "build.gradle.kts"
                    )
                }),
            ),
            ("android", names.contains(&"AndroidManifest.xml")),
        ] {
            if present {
                project_types.push(project_type.to_owned());
            }
        }
        metadata.finish();
        Ok(ProjectDetection {
            project_types,
            manifests,
            note: "Manifest detection identifies project markers; it does not mean the project is fully understood.".to_owned(),
            metadata,
        })
    }
}

fn is_manifest(name: &str) -> bool {
    matches!(
        name,
        "Cargo.toml"
            | "package.json"
            | "pyproject.toml"
            | "setup.py"
            | "requirements.txt"
            | "CMakeLists.txt"
            | "Makefile"
            | "makefile"
            | "GNUmakefile"
            | "settings.gradle"
            | "settings.gradle.kts"
            | "build.gradle"
            | "build.gradle.kts"
            | "AndroidManifest.xml"
    )
}

fn entry_kind(directory: RawFd, name: &str) -> Result<Option<DirType>, ToolError> {
    // d_type is not reported by every filesystem and may be stale. Always use
    // descriptor-anchored metadata without following a final symlink.
    let stat = fstatat(Some(directory), name, AtFlags::AT_SYMLINK_NOFOLLOW)
        .map_err(|_| ToolError::NotFound)?;
    let file_type = SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT;
    if file_type == SFlag::S_IFDIR {
        Ok(Some(DirType::Directory))
    } else if file_type == SFlag::S_IFREG {
        Ok(Some(DirType::File))
    } else if file_type == SFlag::S_IFLNK {
        Ok(Some(DirType::Symlink))
    } else {
        Ok(None)
    }
}

fn sensitive_path(components: &[String]) -> bool {
    let lowered: Vec<String> = components
        .iter()
        .map(|component| component.to_ascii_lowercase())
        .collect();
    if lowered.iter().any(|component| {
        matches!(
            component.as_str(),
            ".ssh" | ".aws" | ".gnupg" | ".kube" | ".azure" | ".docker"
        )
    }) {
        return true;
    }
    if lowered.windows(2).any(|window| {
        window[0] == ".config" && matches!(window[1].as_str(), "gcloud" | "gh" | "hub")
    }) {
        return true;
    }
    lowered.iter().any(|name| {
        let extension = Path::new(name)
            .extension()
            .and_then(OsStr::to_str)
            .unwrap_or_default();
        name == ".env"
            || extension == "env"
            || name.starts_with(".env.")
            || name.starts_with(".env-")
            || matches!(
                name.as_str(),
                ".envrc"
                    | ".netrc"
                    | "_netrc"
                    | ".npmrc"
                    | ".pypirc"
                    | ".git-credentials"
                    | ".authinfo"
                    | ".pgpass"
                    | ".my.cnf"
                    | ".dockercfg"
                    | ".vault-token"
                    | ".bash_history"
                    | ".zsh_history"
                    | "credentials"
                    | "credentials.json"
                    | "credentials.toml"
                    | "credentials.yaml"
                    | "credentials.yml"
                    | "secrets.json"
                    | "secrets.toml"
                    | "secrets.yaml"
                    | "secrets.yml"
                    | "token"
                    | "token.json"
                    | "tokens"
                    | "tokens.json"
                    | "auth.json"
                    | "application_default_credentials.json"
            )
            || matches!(
                extension,
                "pem" | "key" | "p12" | "pfx" | "jks" | "keystore" | "ppk"
            )
            || matches!(
                name.as_str(),
                "id_rsa" | "id_ed25519" | "id_ecdsa" | "id_dsa"
            )
            || (extension == "json"
                && (name.contains("service-account") || name.contains("service_account")))
            || name.ends_with(".tfstate")
            || name.ends_with(".tfstate.backup")
            || (matches!(
                extension,
                "json"
                    | "yaml"
                    | "yml"
                    | "toml"
                    | "ini"
                    | "conf"
                    | "cfg"
                    | "config"
                    | "env"
                    | "txt"
                    | "properties"
            ) && is_secret_key(name))
    })
}

fn sensitive_content(bytes: &[u8]) -> bool {
    let content = String::from_utf8_lossy(bytes);
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let lowered = line.to_ascii_lowercase();
        if lowered.starts_with("-----begin ") && lowered.contains("private key") {
            return true;
        }
        if line.starts_with('#')
            || line.starts_with("//")
            || line.starts_with("/*")
            || line.starts_with('*')
        {
            continue;
        }
        if let Some((key, value)) = split_assignment(line) {
            if (is_secret_key(key) && value_looks_like_secret(value))
                || value_contains_url_credentials(value)
            {
                return true;
            }
        }
        if let Some((key, value)) = split_colon_pair(line) {
            if (is_secret_key(key) && value_looks_like_secret(value))
                || value_contains_url_credentials(value)
            {
                return true;
            }
        }
    }
    false
}

fn split_assignment(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        if *byte != b'=' {
            continue;
        }
        let previous = index.checked_sub(1).and_then(|at| bytes.get(at)).copied();
        let next = bytes.get(index + 1).copied();
        if matches!(previous, Some(b'=' | b'!' | b'<' | b'>' | b':'))
            || matches!(next, Some(b'=' | b'>'))
        {
            continue;
        }
        let key = line[..index].trim();
        let value = line[index + 1..].trim();
        if !key.is_empty() && !value.is_empty() {
            return Some((key, value));
        }
    }
    None
}

fn split_colon_pair(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        if *byte != b':' {
            continue;
        }
        if bytes.get(index + 1) == Some(&b':')
            || bytes.get(index + 1) == Some(&b'/')
            || index > 0 && bytes.get(index - 1) == Some(&b':')
        {
            continue;
        }
        let raw_key = &line[..index];
        if is_source_declaration(raw_key) {
            continue;
        }
        let key = raw_key.trim().trim_start_matches(['{', ',']).trim();
        let value = line[index + 1..].trim().trim_end_matches([',', '}']).trim();
        if !key.is_empty() && !value.is_empty() {
            return Some((key, value));
        }
    }
    None
}

fn is_source_declaration(line: &str) -> bool {
    line.split(|character: char| !character.is_ascii_alphanumeric() && character != '_')
        .any(|word| {
            [
                "let", "const", "static", "pub", "fn", "struct", "enum", "impl", "use", "type",
            ]
            .iter()
            .any(|keyword| word.eq_ignore_ascii_case(keyword))
        })
}

fn key_words(raw: &str) -> Vec<String> {
    let chars: Vec<char> = raw.chars().collect();
    let mut words = Vec::new();
    let mut current = String::new();
    for (index, character) in chars.iter().copied().enumerate() {
        if !character.is_ascii_alphanumeric() {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            continue;
        }
        let previous_is_lower = index > 0 && chars[index - 1].is_ascii_lowercase();
        let next_is_lower = chars
            .get(index + 1)
            .is_some_and(|next| next.is_ascii_lowercase());
        if !current.is_empty()
            && character.is_ascii_uppercase()
            && (previous_is_lower || next_is_lower)
        {
            words.push(std::mem::take(&mut current));
        }
        current.push(character.to_ascii_lowercase());
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn is_secret_key(raw: &str) -> bool {
    let stripped = raw.trim_matches(|character: char| {
        character.is_whitespace()
            || matches!(
                character,
                '"' | '\'' | '`' | '{' | '}' | '[' | ']' | ',' | ';' | '$'
            )
    });
    let key = stripped.split(':').next().unwrap_or(stripped);
    let words = key_words(key);
    if words.iter().any(|word| {
        matches!(
            word.as_str(),
            "header"
                | "headers"
                | "name"
                | "field"
                | "prefix"
                | "suffix"
                | "label"
                | "env"
                | "path"
                | "dir"
                | "directory"
                | "file"
                | "url"
                | "uri"
                | "host"
                | "endpoint"
                | "type"
                | "format"
                | "mode"
                | "length"
                | "count"
                | "size"
                | "limit"
                | "timeout"
                | "ttl"
        )
    }) {
        return false;
    }
    if words.iter().any(|word| {
        matches!(
            word.as_str(),
            "token"
                | "tokens"
                | "secret"
                | "secrets"
                | "password"
                | "passwd"
                | "passphrase"
                | "credential"
                | "credentials"
                | "apikey"
                | "auth"
                | "authorization"
        )
    }) {
        return true;
    }
    words.windows(2).any(|pair| {
        matches!(
            (pair[0].as_str(), pair[1].as_str()),
            ("api", "key")
                | ("access", "key")
                | ("secret", "key")
                | ("private", "key")
                | ("auth", "key")
                | ("signing", "key")
                | ("client", "secret")
                | ("bearer", "token")
                | ("ssh", "key")
                | ("gpg", "key")
                | ("pgp", "key")
                | ("encryption", "key")
                | ("master", "key")
        )
    })
}

fn value_contains_url_credentials(raw: &str) -> bool {
    let trimmed = raw
        .trim()
        .trim_end_matches([';', ',', '}', ']'])
        .trim()
        .trim_matches(['"', '\'', '`']);
    let Some((_, remainder)) = trimmed.split_once("://") else {
        return false;
    };
    let authority = remainder
        .split(['/', '?', '#', ' ', '"', '\''])
        .next()
        .unwrap_or_default();
    let Some((userinfo, _host)) = authority.rsplit_once('@') else {
        return false;
    };
    let Some((user, password)) = userinfo.split_once(':') else {
        return false;
    };
    !user.is_empty() && !password.is_empty()
}

fn value_looks_like_secret(raw: &str) -> bool {
    let trimmed = raw.trim().trim_end_matches(';').trim();
    if trimmed.is_empty() {
        return false;
    }
    let first = trimmed.chars().next().unwrap_or_default();
    if matches!(first, '"' | '\'' | '`') {
        let rest = &trimmed[first.len_utf8()..];
        let Some(end) = rest.find(first) else {
            return false;
        };
        return is_non_placeholder_secret(&rest[..end]);
    }
    if first == '<' || trimmed.starts_with("${") || trimmed.starts_with("{{") {
        return false;
    }
    if trimmed.chars().any(|character| {
        matches!(
            character,
            '(' | ')'
                | '{'
                | '}'
                | '['
                | ']'
                | ';'
                | ':'
                | '&'
                | '|'
                | '<'
                | '>'
                | '!'
                | '?'
                | ','
                | '='
        )
    }) {
        return false;
    }
    if looks_like_code_identifier_path(trimmed) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "string"
            | "str"
            | "bool"
            | "boolean"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "usize"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "isize"
            | "f32"
            | "f64"
            | "char"
            | "vec"
            | "option"
            | "result"
            | "none"
            | "null"
            | "true"
            | "false"
    ) {
        return false;
    }
    is_non_placeholder_secret(trimmed)
}

fn looks_like_code_identifier_path(value: &str) -> bool {
    let mut parts = value.split('.');
    let first = parts.next().unwrap_or_default();
    if first.is_empty()
        || !first
            .chars()
            .all(|character| character.is_ascii_lowercase() || character == '_')
    {
        return false;
    }
    value.contains('.')
        && parts.all(|part| {
            !part.is_empty()
                && part
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || character == '_')
        })
}

fn is_non_placeholder_secret(raw: &str) -> bool {
    let value = raw.trim().trim_matches(['\'', '"', '`']);
    if value.is_empty() {
        return false;
    }
    let lower = value.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "changeme"
            | "change-me"
            | "change_me"
            | "your_token_here"
            | "your-token-here"
            | "example"
            | "example_token"
            | "example-token"
            | "placeholder"
            | "redacted"
            | "none"
            | "null"
            | "true"
            | "false"
            | "xxx"
            | "***"
    ) {
        return false;
    }
    if (value.starts_with('<') && value.ends_with('>'))
        || value.starts_with("${")
        || value.starts_with("{{")
    {
        return false;
    }
    if lower.starts_with("your_")
        || lower.starts_with("your-")
        || lower.ends_with("_here")
        || lower.ends_with("-here")
        || lower.starts_with("replace_")
        || lower.starts_with("replace-")
        || lower == "replace"
        || lower.contains("placeholder")
    {
        return false;
    }
    if value.len() >= 3 {
        let first = value.chars().next().unwrap_or_default();
        if matches!(first, 'x' | 'X' | '*' | '_' | '-' | '0')
            && value.chars().all(|character| character == first)
        {
            return false;
        }
    }
    true
}

fn find_workspace<'a>(workspaces: &'a [Workspace], id: &str) -> Result<&'a Workspace, ToolError> {
    if id.is_empty() || id.len() > 64 || !id.starts_with("workspace-") {
        return Err(ToolError::InvalidWorkspace);
    }
    workspaces
        .iter()
        .find(|workspace| workspace.info.id == id)
        .ok_or(ToolError::InvalidWorkspace)
}

fn parse_relative(path: &str, allow_root: bool) -> Result<Vec<String>, ToolError> {
    if path.is_empty() || path.len() > 4096 || path.contains('\0') || Path::new(path).is_absolute()
    {
        return Err(ToolError::InvalidPath);
    }
    if allow_root && path == "." {
        return Ok(Vec::new());
    }
    let mut result = Vec::new();
    for component in Path::new(path).components() {
        match component {
            Component::Normal(value) if !value.is_empty() => {
                let value = value.to_str().ok_or(ToolError::InvalidPath)?;
                result.push(value.to_owned());
            }
            _ => return Err(ToolError::InvalidPath),
        }
    }
    if result.is_empty() {
        Err(ToolError::InvalidPath)
    } else {
        Ok(result)
    }
}

fn split_parent(components: &[String]) -> Result<(&[String], &str), ToolError> {
    let (name, parent) = components.split_last().ok_or(ToolError::InvalidPath)?;
    Ok((parent, name))
}

fn display_components(components: &[String]) -> String {
    components.join("/")
}

fn open_absolute_directory(path: &Path) -> Result<Fd, ToolError> {
    let root = open(
        "/",
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| ToolError::InvalidWorkspaceRoot)?;
    let mut current = Fd(root);
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => {
                let next = openat(
                    Some(current.0),
                    name,
                    OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                    Mode::empty(),
                )
                .map_err(|_| ToolError::InvalidWorkspaceRoot)?;
                current = Fd(next);
            }
            _ => return Err(ToolError::InvalidWorkspaceRoot),
        }
    }
    Ok(current)
}

fn open_directory(root: RawFd, components: &[String]) -> Result<Fd, ToolError> {
    let mut current = Fd(duplicate_fd(root)?);
    for component in components {
        let next = openat2(
            current.0,
            component.as_str(),
            OpenHow::new()
                .flags(OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC)
                .resolve(
                    ResolveFlag::RESOLVE_BENEATH
                        | ResolveFlag::RESOLVE_NO_SYMLINKS
                        | ResolveFlag::RESOLVE_NO_MAGICLINKS
                        | ResolveFlag::RESOLVE_NO_XDEV,
                ),
        )
        .map_err(|_| ToolError::NotFound)?;
        current = Fd(next);
    }
    Ok(current)
}

fn open_file(parent: RawFd, name: &str) -> Result<Fd, ToolError> {
    let fd = openat2(
        parent,
        name,
        OpenHow::new()
            .flags(OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC)
            .resolve(
                ResolveFlag::RESOLVE_BENEATH
                    | ResolveFlag::RESOLVE_NO_SYMLINKS
                    | ResolveFlag::RESOLVE_NO_MAGICLINKS
                    | ResolveFlag::RESOLVE_NO_XDEV,
            ),
    )
    .map_err(|_| ToolError::NotFound)?;
    Ok(Fd(fd))
}

fn duplicate_fd(fd: RawFd) -> Result<RawFd, ToolError> {
    nix::unistd::dup(fd).map_err(|_| ToolError::Io)
}

fn read_bounded(fd: RawFd, limit: usize) -> Result<Vec<u8>, ToolError> {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        let remaining = limit.saturating_add(1).saturating_sub(bytes.len());
        if remaining == 0 {
            return Err(ToolError::TooLarge { limit });
        }
        let read_len = remaining.min(buffer.len());
        let count = read(fd, &mut buffer[..read_len]).map_err(|_| ToolError::Io)?;
        if count == 0 {
            return Ok(bytes);
        }
        bytes.extend_from_slice(&buffer[..count]);
        if bytes.len() > limit {
            return Err(ToolError::TooLarge { limit });
        }
    }
}

fn text_from_bytes(bytes: &[u8]) -> Result<String, ToolError> {
    if bytes.contains(&0) {
        return Err(ToolError::Binary);
    }
    String::from_utf8(bytes.to_vec()).map_err(|_| ToolError::Binary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::symlink,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("manacode-tools-{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn fixture() -> (TempDir, WorkspaceRegistry, String) {
        let temp = TempDir::new();
        let root = temp.path().join("project");
        fs::create_dir_all(root.join("src/nested")).unwrap();
        fs::create_dir_all(root.join("target/debug")).unwrap();
        fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        fs::write(root.join("Cargo.toml"), "[package]\nname='fixture'\n").unwrap();
        fs::write(
            root.join("src/lib.rs"),
            "pub fn hello() {\n    println!(\"hello\");\n}\n",
        )
        .unwrap();
        fs::write(root.join("src/nested/readme.txt"), "hello nested\n").unwrap();
        fs::write(root.join("binary.dat"), [0, 1, 2, 3]).unwrap();
        fs::write(
            root.join("large.txt"),
            vec![b'x'; ResourceLimits::default().max_file_bytes as usize + 1],
        )
        .unwrap();
        fs::write(root.join("target/debug/ignored.rs"), "hello\n").unwrap();
        fs::write(root.join("node_modules/pkg/index.js"), "hello\n").unwrap();
        let registry = WorkspaceRegistry::new();
        let info = registry.register(&root).unwrap();
        (temp, registry, info.id)
    }

    #[test]
    fn mutating_tool_definitions_stay_out_of_read_only_listing() {
        let read_only: Vec<&str> = tool_definitions().iter().map(|tool| tool.name).collect();
        assert_eq!(
            read_only,
            [
                "filesystem.list",
                "filesystem.read",
                "filesystem.search",
                "project.detect"
            ]
        );
        let mutating: Vec<&str> = mutating_tool_definitions()
            .iter()
            .map(|tool| tool.name)
            .collect();
        assert_eq!(
            mutating,
            [
                "filesystem.write",
                "filesystem.edit",
                "filesystem.delete",
                "command.run"
            ]
        );
        let all: Vec<&str> = all_tool_definitions()
            .iter()
            .map(|tool| tool.name)
            .collect();
        assert_eq!(all.len(), 8);
        for name in &mutating {
            assert!(!read_only.contains(name));
            assert!(all.contains(name));
        }
        for name in &read_only {
            assert!(all.contains(name));
        }
    }

    #[test]
    fn lists_nested_entries_and_omits_defaults() {
        let (_temp, registry, id) = fixture();
        let entries = registry.list_files(&id, ".", true, 8, 500).unwrap();
        assert!(entries
            .items
            .iter()
            .any(|entry| entry.path == "src/nested/readme.txt"));
        assert!(!entries
            .items
            .iter()
            .any(|entry| entry.path.contains("target") || entry.path.contains("node_modules")));
        assert!(entries.metadata.complete);
        let shallow = registry.list_files(&id, ".", true, 0, 500).unwrap();
        assert!(!shallow.items.iter().any(|entry| entry.path.contains('/')));
        assert!(shallow.metadata.depth_limit_reached);
        assert!(!shallow.metadata.complete);
        assert!(
            registry
                .list_files(&id, ".", true, 8, 1)
                .unwrap()
                .items
                .len()
                <= 1
        );
    }

    #[test]
    fn reads_and_searches_text_with_bounded_results() {
        let (_temp, registry, id) = fixture();
        assert!(registry
            .read_file(&id, "src/lib.rs")
            .unwrap()
            .contains("pub fn hello"));
        let results = registry.search(&id, ".", "hello", 10).unwrap();
        assert!(results
            .items
            .iter()
            .any(|item| item.path == "src/lib.rs" && item.line == 1));
        assert!(!results
            .items
            .iter()
            .any(|item| item.path.contains("target") || item.path.contains("node_modules")));
        assert!(!results.metadata.complete);
        assert!(results.metadata.skipped_entries > 0);
        assert!(registry.search(&id, ".", "hello", 1).unwrap().items.len() <= 1);
    }

    #[test]
    fn detects_supported_project_markers() {
        let (_temp, registry, id) = fixture();
        let detected = registry.detect(&id).unwrap();
        assert_eq!(detected.project_types, ["rust-cargo"]);
        assert!(detected.manifests.contains(&"Cargo.toml".to_owned()));
        assert!(detected.note.contains("does not mean"));
    }

    #[test]
    fn detects_node_python_cmake_make_and_gradle_markers() {
        let (temp, registry, id) = fixture();
        let root = temp.path().join("project");
        for manifest in [
            "package.json",
            "pyproject.toml",
            "CMakeLists.txt",
            "Makefile",
            "settings.gradle.kts",
            "AndroidManifest.xml",
        ] {
            fs::write(root.join(manifest), "").unwrap();
        }
        let detected = registry.detect(&id).unwrap();
        for expected in [
            "rust-cargo",
            "node-npm",
            "python",
            "cmake",
            "make",
            "gradle",
            "android",
        ] {
            assert!(
                detected
                    .project_types
                    .iter()
                    .any(|project_type| project_type == expected),
                "missing {expected}: {:?}",
                detected.project_types
            );
        }
    }

    #[test]
    fn rejects_bad_workspace_paths_and_symlink_escapes() {
        let (temp, registry, id) = fixture();
        assert!(matches!(
            registry.read_file("workspace-999", "src/lib.rs"),
            Err(ToolError::InvalidWorkspace)
        ));
        assert!(matches!(
            registry.read_file(&id, "../outside"),
            Err(ToolError::InvalidPath)
        ));
        assert!(matches!(
            registry.read_file(&id, "/etc/passwd"),
            Err(ToolError::InvalidPath)
        ));
        let outside = temp.path().join("outside.txt");
        fs::write(&outside, "secret").unwrap();
        let root = temp.path().join("project");
        symlink(&outside, root.join("escape.txt")).unwrap();
        symlink(temp.path(), root.join("escape-dir")).unwrap();
        assert!(matches!(
            registry.read_file(&id, "escape.txt"),
            Err(ToolError::NotFound)
        ));
        assert!(matches!(
            registry.read_file(&id, "escape-dir/outside.txt"),
            Err(ToolError::NotFound)
        ));
    }

    #[test]
    fn rejects_oversized_and_binary_files() {
        let (_temp, registry, id) = fixture();
        assert!(matches!(
            registry.read_file(&id, "large.txt"),
            Err(ToolError::TooLarge { .. })
        ));
        assert!(matches!(
            registry.read_file(&id, "binary.dat"),
            Err(ToolError::Binary)
        ));
    }

    #[test]
    fn rejects_invalid_limits() {
        let (_temp, registry, id) = fixture();
        let limits = ResourceLimits::default();
        assert!(matches!(
            registry.list_files(&id, ".", true, limits.max_list_depth as usize + 1, 10),
            Err(ToolError::InvalidArguments)
        ));
        assert!(matches!(
            registry.list_files(&id, ".", false, 0, limits.max_list_entries as usize + 1),
            Err(ToolError::InvalidArguments)
        ));
        assert!(matches!(
            registry.search(&id, ".", "", 10),
            Err(ToolError::InvalidArguments)
        ));
    }

    #[test]
    fn reports_exact_limits_separately_from_actual_truncation() {
        let temp = TempDir::new();
        fs::write(temp.path().join("a.txt"), "needle\n").unwrap();
        fs::write(temp.path().join("b.txt"), "needle\n").unwrap();
        let registry = WorkspaceRegistry::new();
        let id = registry.register(temp.path()).unwrap().id;

        let all_entries = registry.list_files(&id, ".", false, 0, 500).unwrap();
        let exact_entries = registry
            .list_files(&id, ".", false, 0, all_entries.items.len())
            .unwrap();
        assert!(exact_entries.metadata.complete);
        assert!(!exact_entries.metadata.result_limit_reached);
        let truncated_entries = registry
            .list_files(&id, ".", false, 0, all_entries.items.len() - 1)
            .unwrap();
        assert!(truncated_entries.metadata.result_limit_reached);
        assert!(!truncated_entries.metadata.complete);

        let exact_matches = registry.search(&id, ".", "needle", 2).unwrap();
        assert_eq!(exact_matches.items.len(), 2);
        assert!(exact_matches.metadata.complete);
        let truncated_matches = registry.search(&id, ".", "needle", 1).unwrap();
        assert!(truncated_matches.metadata.result_limit_reached);
        assert!(!truncated_matches.metadata.complete);
    }

    #[test]
    fn reports_scan_budget_exhaustion_for_all_scans() {
        let temp = TempDir::new();
        fs::create_dir_all(temp.path().join("src")).unwrap();
        fs::write(temp.path().join("Cargo.toml"), "[package]\n").unwrap();
        fs::write(temp.path().join("src/lib.rs"), "pub fn marker() {}\n").unwrap();
        let registry = WorkspaceRegistry::with_limits(ResourceLimits {
            max_scan_entries: 1,
            ..ResourceLimits::default()
        })
        .unwrap();
        let id = registry.register(temp.path()).unwrap().id;

        assert!(
            registry
                .list_files(&id, ".", true, 8, 500)
                .unwrap()
                .metadata
                .scan_budget_exhausted
        );
        assert!(
            registry
                .search(&id, ".", "marker", 100)
                .unwrap()
                .metadata
                .scan_budget_exhausted
        );
        assert!(registry.detect(&id).unwrap().metadata.scan_budget_exhausted);

        let exact_registry = WorkspaceRegistry::with_limits(ResourceLimits {
            max_scan_entries: 3,
            ..ResourceLimits::default()
        })
        .unwrap();
        let exact_id = exact_registry.register(temp.path()).unwrap().id;
        let exact_list = exact_registry
            .list_files(&exact_id, ".", true, 8, 500)
            .unwrap();
        assert!(exact_list.metadata.complete);
        assert!(!exact_list.metadata.scan_budget_exhausted);
        let exact_search = exact_registry
            .search(&exact_id, ".", "marker", 100)
            .unwrap();
        assert!(exact_search.metadata.complete);
        assert!(!exact_search.metadata.scan_budget_exhausted);
        let exact_detect = exact_registry.detect(&exact_id).unwrap();
        assert!(exact_detect.metadata.complete);
        assert!(!exact_detect.metadata.scan_budget_exhausted);
    }

    #[test]
    fn reports_detection_result_limit_and_depth_limit_explicitly() {
        let temp = TempDir::new();
        fs::create_dir_all(temp.path().join("nested")).unwrap();
        fs::write(temp.path().join("Cargo.toml"), "[package]\n").unwrap();
        fs::write(temp.path().join("package.json"), "{}\n").unwrap();
        fs::write(temp.path().join("nested/Cargo.toml"), "[package]\n").unwrap();

        let exact_registry = WorkspaceRegistry::with_limits(ResourceLimits {
            max_list_entries: 3,
            ..ResourceLimits::default()
        })
        .unwrap();
        let exact_id = exact_registry.register(temp.path()).unwrap().id;
        let exact = exact_registry.detect(&exact_id).unwrap();
        assert_eq!(exact.manifests.len(), 3);
        assert!(exact.metadata.complete);
        assert!(!exact.metadata.result_limit_reached);

        let limited_registry = WorkspaceRegistry::with_limits(ResourceLimits {
            max_list_entries: 2,
            ..ResourceLimits::default()
        })
        .unwrap();
        let limited_id = limited_registry.register(temp.path()).unwrap().id;
        let limited = limited_registry.detect(&limited_id).unwrap();
        assert_eq!(limited.manifests.len(), 2);
        assert!(limited.metadata.result_limit_reached);
        assert!(!limited.metadata.complete);

        let shallow_registry = WorkspaceRegistry::with_limits(ResourceLimits {
            max_list_depth: 0,
            ..ResourceLimits::default()
        })
        .unwrap();
        let shallow_id = shallow_registry.register(temp.path()).unwrap().id;
        let shallow = shallow_registry.detect(&shallow_id).unwrap();
        assert!(shallow.metadata.depth_limit_reached);
        assert!(!shallow.metadata.complete);
    }

    #[test]
    fn reports_search_file_and_byte_budgets_explicitly() {
        let temp = TempDir::new();
        fs::write(temp.path().join("a.txt"), "needle\n").unwrap();
        fs::write(temp.path().join("b.txt"), "needle\n").unwrap();

        let file_limited = WorkspaceRegistry::with_limits(ResourceLimits {
            max_search_files: 1,
            ..ResourceLimits::default()
        })
        .unwrap();
        let file_id = file_limited.register(temp.path()).unwrap().id;
        let file_result = file_limited.search(&file_id, ".", "needle", 10).unwrap();
        assert_eq!(file_result.items.len(), 1);
        assert!(file_result.metadata.file_budget_exhausted);
        assert!(!file_result.metadata.complete);

        let byte_limited = WorkspaceRegistry::with_limits(ResourceLimits {
            max_search_bytes: 4096,
            ..ResourceLimits::default()
        })
        .unwrap();
        let byte_id = byte_limited.register(temp.path()).unwrap().id;
        fs::write(temp.path().join("a.txt"), "x".repeat(3000)).unwrap();
        fs::write(temp.path().join("b.txt"), "x".repeat(3000)).unwrap();
        let byte_result = byte_limited.search(&byte_id, ".", "needle", 10).unwrap();
        assert!(byte_result.items.is_empty());
        assert!(byte_result.metadata.byte_budget_exhausted);
        assert!(!byte_result.metadata.complete);

        let max_file_limited = WorkspaceRegistry::with_limits(ResourceLimits {
            max_file_bytes: 4096,
            ..ResourceLimits::default()
        })
        .unwrap();
        let large_id = max_file_limited.register(temp.path()).unwrap().id;
        fs::write(temp.path().join("b.txt"), "x".repeat(5000)).unwrap();
        let large_result = max_file_limited
            .search(&large_id, ".", "needle", 10)
            .unwrap();
        assert!(large_result.metadata.file_budget_exhausted);
        assert!(!large_result.metadata.complete);
        assert!(matches!(
            max_file_limited.read_file(&large_id, "b.txt"),
            Err(ToolError::TooLarge { limit: 4096 })
        ));
    }

    #[test]
    fn reports_exact_search_byte_and_excerpt_budgets() {
        let temp = TempDir::new();
        fs::write(temp.path().join("a.txt"), "x".repeat(2048)).unwrap();
        fs::write(temp.path().join("b.txt"), "x".repeat(2048)).unwrap();
        fs::write(temp.path().join("empty.txt"), "").unwrap();
        let byte_registry = WorkspaceRegistry::with_limits(ResourceLimits {
            max_search_bytes: 4096,
            ..ResourceLimits::default()
        })
        .unwrap();
        let byte_id = byte_registry.register(temp.path()).unwrap().id;
        let exact_bytes = byte_registry.search(&byte_id, ".", "needle", 10).unwrap();
        assert!(exact_bytes.metadata.complete);
        assert!(!exact_bytes.metadata.byte_budget_exhausted);

        let file_registry = WorkspaceRegistry::with_limits(ResourceLimits {
            max_search_files: 3,
            ..ResourceLimits::default()
        })
        .unwrap();
        let file_id = file_registry.register(temp.path()).unwrap().id;
        let exact_files = file_registry.search(&file_id, ".", "needle", 10).unwrap();
        assert!(exact_files.metadata.complete);
        assert!(!exact_files.metadata.file_budget_exhausted);

        let matching_line = |length: usize| {
            let mut line = "needle".to_owned();
            line.push_str(&"x".repeat(length - line.len()));
            line
        };
        let mut content = String::new();
        for _ in 0..17 {
            content.push_str(&matching_line(240));
            content.push('\n');
        }
        content.push_str(&matching_line(16));
        content.push('\n');
        let excerpt_path = temp.path().join("excerpts.txt");
        fs::write(&excerpt_path, &content).unwrap();
        let excerpt_registry = WorkspaceRegistry::with_limits(ResourceLimits {
            max_search_text_bytes: 4096,
            ..ResourceLimits::default()
        })
        .unwrap();
        let excerpt_id = excerpt_registry.register(temp.path()).unwrap().id;
        let exact_excerpts = excerpt_registry
            .search(&excerpt_id, ".", "needle", 50)
            .unwrap();
        assert_eq!(exact_excerpts.items.len(), 18);
        assert!(exact_excerpts.metadata.complete);
        assert!(!exact_excerpts.metadata.byte_budget_exhausted);

        content.push_str(&matching_line(240));
        content.push('\n');
        fs::write(&excerpt_path, content).unwrap();
        let truncated_excerpts = excerpt_registry
            .search(&excerpt_id, ".", "needle", 50)
            .unwrap();
        assert_eq!(truncated_excerpts.items.len(), 18);
        assert!(truncated_excerpts.metadata.byte_budget_exhausted);
        assert!(!truncated_excerpts.metadata.complete);
    }

    #[test]
    fn blocks_sensitive_paths_and_secret_like_content_but_reads_source() {
        let temp = TempDir::new();
        fs::create_dir_all(temp.path().join("src")).unwrap();
        fs::create_dir_all(temp.path().join(".aws")).unwrap();
        fs::create_dir_all(temp.path().join(".ssh")).unwrap();
        fs::create_dir_all(temp.path().join(".config/gcloud")).unwrap();
        fs::create_dir_all(temp.path().join("certs")).unwrap();
        fs::write(temp.path().join(".env.local"), "TOKEN=private-value\n").unwrap();
        fs::write(
            temp.path().join("src/config.rs"),
            "const ACCESS_TOKEN: &str = \"private-value\";\n",
        )
        .unwrap();
        fs::write(temp.path().join("src/lib.rs"), "pub fn safe() {}\n").unwrap();
        fs::write(
            temp.path().join("src/auth.rs"),
            "pub fn token() -> String {\n    let token = acquire_token();\n    token\n}\nconst TOKEN_HEADER: &str = \"Authorization\";\nconst TOKEN_PATH: &str = \"/tmp/token\";\n",
        )
        .unwrap();
        fs::write(
            temp.path().join("src/credentials.rs"),
            "pub fn load_credentials() {}\n",
        )
        .unwrap();
        fs::write(
            temp.path().join("src/key.txt"),
            "-----BEGIN PRIVATE KEY-----\nnot-a-real-key\n",
        )
        .unwrap();
        fs::write(temp.path().join(".aws/credentials"), "[default]\n").unwrap();
        fs::write(temp.path().join(".ssh/id_rsa"), "not-a-real-key\n").unwrap();
        fs::write(
            temp.path()
                .join(".config/gcloud/application_default_credentials.json"),
            "{}\n",
        )
        .unwrap();
        fs::write(temp.path().join("certs/server.pem"), "certificate\n").unwrap();
        fs::write(
            temp.path().join("config.json"),
            "{\"api_key\": \"private-value\"}\n",
        )
        .unwrap();
        fs::write(temp.path().join("settings.yaml"), "token: private-value\n").unwrap();
        fs::write(
            temp.path().join("notes-camel.txt"),
            "{\"privateKey\": \"private-value\"}\n",
        )
        .unwrap();
        fs::write(
            temp.path().join("db.txt"),
            "DATABASE_URL=postgres://user:private-value@localhost/db\n",
        )
        .unwrap();
        fs::write(
            temp.path().join("uppercase.txt"),
            "API_TOKEN=SUPERSECRET123\n",
        )
        .unwrap();
        fs::write(
            temp.path().join("http.txt"),
            "Authorization: Bearer private-value\n",
        )
        .unwrap();
        fs::write(temp.path().join("prod.env"), "API_TOKEN=private-value\n").unwrap();
        fs::create_dir_all(temp.path().join("docs")).unwrap();
        fs::write(
            temp.path().join("docs/setup.txt"),
            "API_TOKEN=your_token_here\nDATABASE_URL=postgres://localhost/db\n",
        )
        .unwrap();
        fs::write(
            temp.path().join("src/config.rs"),
            "const ACCESS_TOKEN: &str = \"private-value\";\n",
        )
        .unwrap();
        fs::write(
            temp.path().join("src/normal_config.rs"),
            "pub fn safe_config() -> usize {\n    let token_count = 0;\n    let api_key_path = \"/tmp/key\";\n    token_count + api_key_path.len()\n}\n",
        )
        .unwrap();
        let registry = WorkspaceRegistry::new();
        let id = registry.register(temp.path()).unwrap().id;
        for blocked in [
            ".env.local",
            "prod.env",
            "src/config.rs",
            "src/key.txt",
            ".aws/credentials",
            ".ssh/id_rsa",
            ".config/gcloud/application_default_credentials.json",
            "certs/server.pem",
            "config.json",
            "settings.yaml",
            "notes-camel.txt",
            "db.txt",
            "uppercase.txt",
            "http.txt",
        ] {
            assert!(
                matches!(registry.read_file(&id, blocked), Err(ToolError::Sensitive)),
                "expected sensitive rejection for {blocked}"
            );
        }
        assert!(registry
            .read_file(&id, "src/lib.rs")
            .unwrap()
            .contains("pub fn safe"));
        assert!(registry
            .read_file(&id, "src/auth.rs")
            .unwrap()
            .contains("acquire_token"));
        assert!(registry
            .read_file(&id, "src/credentials.rs")
            .unwrap()
            .contains("load_credentials"));
        assert!(registry
            .read_file(&id, "docs/setup.txt")
            .unwrap()
            .contains("your_token_here"));
        assert!(registry
            .read_file(&id, "src/normal_config.rs")
            .unwrap()
            .contains("safe_config"));
        let search = registry.search(&id, ".", "private-value", 20).unwrap();
        assert!(search.items.is_empty());
        assert!(search.metadata.skipped_entries >= 2);
    }

    #[test]
    fn resolves_unknown_directory_entry_types_with_descriptor_metadata() {
        use std::os::unix::net::UnixListener;

        let (temp, registry, id) = fixture();
        let root = temp.path().join("project");
        let directory = open_absolute_directory(&root).unwrap();
        assert_eq!(
            entry_kind(directory.0, "src").unwrap(),
            Some(DirType::Directory)
        );
        assert_eq!(
            entry_kind(directory.0, "Cargo.toml").unwrap(),
            Some(DirType::File)
        );
        symlink(root.join("src/lib.rs"), root.join("inside-link")).unwrap();
        assert_eq!(
            entry_kind(directory.0, "inside-link").unwrap(),
            Some(DirType::Symlink)
        );
        let _socket = UnixListener::bind(root.join("entry.sock")).unwrap();
        assert_eq!(entry_kind(directory.0, "entry.sock").unwrap(), None);

        let listing = registry.list_files(&id, ".", false, 0, 500).unwrap();
        assert!(listing.items.iter().any(|entry| entry.path == "src"));
        assert!(listing
            .items
            .iter()
            .any(|entry| entry.path == "inside-link" && entry.kind == "symlink"));
        assert!(!listing.items.iter().any(|entry| entry.path == "entry.sock"));
        assert!(listing.metadata.skipped_entries >= 1);
        assert!(!listing.metadata.complete);
    }
}
