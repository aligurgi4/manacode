//! Explicit model-visible tool catalog and argument validation.

use manacode_provider::chat::{
    validate_tool_definitions as validate_provider_tools, ToolCall,
    ToolDefinition as ProviderToolDefinition,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::error::AgentError;

/// Explicit allowlist of model-callable tools.
pub const MODEL_TOOL_ALLOWLIST: [&str; 8] = [
    "filesystem.list",
    "filesystem.read",
    "filesystem.search",
    "project.detect",
    "filesystem.write",
    "filesystem.edit",
    "filesystem.delete",
    "command.run",
];

/// Permission category of one tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCategory {
    /// Read-only bounded workspace inspection.
    ReadOnly,
    /// Workspace file mutation.
    FileWrite,
    /// Unsandboxed command execution.
    Command,
}

impl ToolCategory {
    /// Returns the lowercase protocol name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::FileWrite => "file_write",
            Self::Command => "command",
        }
    }
}

impl std::fmt::Display for ToolCategory {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Validated, server-bound tool arguments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "tool", rename_all = "snake_case")]
pub enum ToolArguments {
    /// List workspace entries.
    List {
        /// Workspace-relative path.
        path: String,
        /// Whether to recurse.
        recursive: bool,
        /// Maximum recursion depth.
        max_depth: usize,
        /// Maximum entries to return.
        max_entries: usize,
    },
    /// Read one workspace file.
    Read {
        /// Workspace-relative file path.
        path: String,
    },
    /// Search text files in the workspace.
    Search {
        /// Workspace-relative starting directory.
        path: String,
        /// Search query.
        query: String,
        /// Maximum matches.
        max_results: usize,
    },
    /// Detect project manifests.
    Detect,
    /// Create or replace a workspace file.
    Write {
        /// Workspace-relative file path.
        path: String,
        /// Complete UTF-8 content.
        content: String,
    },
    /// Replace exact text in a workspace file.
    Edit {
        /// Workspace-relative file path.
        path: String,
        /// Exact old text.
        old_text: String,
        /// Replacement text.
        new_text: String,
        /// Replace every occurrence.
        replace_all: bool,
    },
    /// Delete one regular workspace file.
    Delete {
        /// Workspace-relative file path.
        path: String,
    },
    /// Run an explicit executable in the workspace.
    Command {
        /// Executable path or name.
        executable: String,
        /// Argument vector.
        args: Vec<String>,
        /// Workspace-relative working directory.
        cwd: String,
    },
}

/// One model tool call validated against the catalog and bound to the
/// server-owned workspace identifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedToolCall {
    /// Internal call identifier used for events and approval correlation.
    pub call_id: String,
    /// Tool name.
    pub tool: String,
    /// Permission category of the tool.
    pub category: ToolCategory,
    /// Server-owned workspace identifier; never accepted from the model.
    pub workspace_id: String,
    /// Exact validated arguments with defaults applied.
    pub arguments: ToolArguments,
    /// Deterministic binding hash over tool, workspace, category, and canonical
    /// arguments.
    pub request_hash: String,
}

impl ValidatedToolCall {
    /// Returns a safe human-readable approval summary for this call.
    #[must_use]
    pub fn approval_summary(&self) -> String {
        match &self.arguments {
            ToolArguments::Write { path, content } => format!(
                "Write workspace file '{path}' ({} UTF-8 bytes, replacing any existing file).",
                content.len()
            ),
            ToolArguments::Edit {
                path,
                old_text,
                new_text,
                replace_all,
                ..
            } => format!(
                "Edit workspace file '{path}' (replace {} occurrence(s): {} -> {} bytes).",
                if *replace_all { "all" } else { "one" },
                old_text.len(),
                new_text.len()
            ),
            ToolArguments::Delete { path } => {
                format!("Delete regular workspace file '{path}'.")
            }
            ToolArguments::Command {
                executable,
                args,
                cwd,
            } => format!(
                "Run unsandboxed command in workspace cwd '{cwd}': {}{}{}. WARNING: commands run with the daemon user's full privileges and are not sandboxed.",
                executable,
                if args.is_empty() { "" } else { " " },
                args.join(" ")
            ),
            ToolArguments::List { path, .. } => format!("List workspace path '{path}'."),
            ToolArguments::Read { path } => format!("Read workspace file '{path}'."),
            ToolArguments::Search { path, query, .. } => {
                format!("Search workspace path '{path}' for '{query}'.")
            }
            ToolArguments::Detect => "Detect project manifests in the workspace.".to_owned(),
        }
    }

    /// Returns sanitized structured approval details. Raw file content and raw
    /// replacement text are intentionally omitted.
    #[must_use]
    pub fn approval_details(&self) -> Value {
        match &self.arguments {
            ToolArguments::Write { path, content } => json!({
                "operation": "write",
                "path": path,
                "content_bytes": content.len()
            }),
            ToolArguments::Edit {
                path,
                old_text,
                new_text,
                replace_all,
            } => json!({
                "operation": "edit",
                "path": path,
                "old_text_bytes": old_text.len(),
                "new_text_bytes": new_text.len(),
                "replace_all": replace_all
            }),
            ToolArguments::Delete { path } => json!({
                "operation": "delete",
                "path": path
            }),
            ToolArguments::Command {
                executable,
                args,
                cwd,
            } => json!({
                "operation": "command",
                "executable": executable,
                "args": args,
                "cwd": cwd,
                "sandboxed": false,
                "warning": "Commands run with the daemon user's full privileges and are not sandboxed."
            }),
            ToolArguments::List {
                path,
                recursive,
                max_depth,
                max_entries,
            } => json!({
                "operation": "list",
                "path": path,
                "recursive": recursive,
                "max_depth": max_depth,
                "max_entries": max_entries
            }),
            ToolArguments::Read { path } => json!({
                "operation": "read",
                "path": path
            }),
            ToolArguments::Search {
                path,
                query,
                max_results,
            } => json!({
                "operation": "search",
                "path": path,
                "query": query,
                "max_results": max_results
            }),
            ToolArguments::Detect => json!({"operation": "detect"}),
        }
    }
}

/// Model-visible tool catalog built from the explicit allowlist.
#[derive(Debug, Clone)]
pub struct ToolCatalog {
    tools: Vec<ProviderToolDefinition>,
}

impl ToolCatalog {
    /// Builds the model-visible catalog with `workspace_id` removed from every
    /// schema and validates it through the provider layer.
    pub fn new() -> Result<Self, AgentError> {
        let mut tools = Vec::new();
        for definition in manacode_tools::all_tool_definitions() {
            if !MODEL_TOOL_ALLOWLIST.contains(&definition.name) {
                continue;
            }
            let schema = strip_workspace_id(&definition.input_schema)?;
            tools.push(ProviderToolDefinition::new(
                definition.name,
                definition.description,
                schema,
            ));
        }
        for required in MODEL_TOOL_ALLOWLIST {
            if !tools.iter().any(|tool| tool.name == required) {
                return Err(AgentError::Internal("missing allowlisted tool definition"));
            }
        }
        validate_provider_tools(&tools)
            .map_err(|_| AgentError::Internal("invalid tool catalog"))?;
        Ok(Self { tools })
    }

    /// Returns model-visible tool definitions.
    #[must_use]
    pub fn definitions(&self) -> Vec<ProviderToolDefinition> {
        self.tools.clone()
    }

    /// Returns the permission category for a tool name.
    #[must_use]
    pub const fn category_for(tool: &str) -> Option<ToolCategory> {
        match tool.as_bytes() {
            b"filesystem.list" | b"filesystem.read" | b"filesystem.search" | b"project.detect" => {
                Some(ToolCategory::ReadOnly)
            }
            b"filesystem.write" | b"filesystem.edit" | b"filesystem.delete" => {
                Some(ToolCategory::FileWrite)
            }
            b"command.run" => Some(ToolCategory::Command),
            _ => None,
        }
    }

    /// Validates one model-requested tool call against the allowlist, exact
    /// argument schema, and server-owned workspace identity.
    pub fn validate_call(
        &self,
        call: &ToolCall,
        workspace_id: &str,
        step: u16,
        index: usize,
    ) -> Result<ValidatedToolCall, AgentError> {
        let category = Self::category_for(&call.name)
            .ok_or(AgentError::InvalidToolCall("tool is not allowlisted"))?;
        let object = call
            .arguments
            .as_object()
            .ok_or(AgentError::InvalidToolCall("arguments must be an object"))?;
        if object.contains_key("workspace_id") {
            return Err(AgentError::InvalidToolCall(
                "workspace_id is server-owned and must not be supplied by a model",
            ));
        }
        let arguments = match call.name.as_str() {
            "filesystem.list" => parse_list(object)?,
            "filesystem.read" => {
                reject_unknown_fields(object, &["path"])?;
                ToolArguments::Read {
                    path: required_string(object, "path")?,
                }
            }
            "filesystem.search" => parse_search(object)?,
            "project.detect" => {
                reject_unknown_fields(object, &[])?;
                ToolArguments::Detect
            }
            "filesystem.write" => {
                reject_unknown_fields(object, &["path", "content"])?;
                ToolArguments::Write {
                    path: required_string(object, "path")?,
                    content: required_string(object, "content")?,
                }
            }
            "filesystem.edit" => parse_edit(object)?,
            "filesystem.delete" => {
                reject_unknown_fields(object, &["path"])?;
                ToolArguments::Delete {
                    path: required_string(object, "path")?,
                }
            }
            "command.run" => parse_command(object)?,
            _ => return Err(AgentError::InvalidToolCall("tool is not allowlisted")),
        };
        validate_arguments(&call.name, &arguments)?;
        let canonical = serde_json::to_value(&arguments)
            .map_err(|_| AgentError::Internal("tool arguments are not serializable"))?;
        let request_hash = request_fingerprint(&call.name, workspace_id, category, &canonical);
        Ok(ValidatedToolCall {
            call_id: format!("call-{step}-{index}"),
            tool: call.name.clone(),
            category,
            workspace_id: workspace_id.to_owned(),
            arguments,
            request_hash,
        })
    }

    /// Returns a fingerprint binding exact tool, workspace, category, and
    /// canonical arguments.
    #[must_use]
    pub fn fingerprint_call(
        tool: &str,
        workspace_id: &str,
        category: ToolCategory,
        arguments: &ToolArguments,
    ) -> Option<String> {
        let canonical = serde_json::to_value(arguments).ok()?;
        Some(request_fingerprint(
            tool,
            workspace_id,
            category,
            &canonical,
        ))
    }
}

fn strip_workspace_id(schema: &Value) -> Result<Value, AgentError> {
    let mut schema = schema.clone();
    let root = schema
        .as_object_mut()
        .ok_or(AgentError::Internal("tool schema is not an object"))?;
    if let Some(properties) = root.get_mut("properties").and_then(Value::as_object_mut) {
        properties.remove("workspace_id");
    }
    if let Some(required) = root.get_mut("required").and_then(Value::as_array_mut) {
        required.retain(|entry| entry.as_str() != Some("workspace_id"));
    }
    root.insert("additionalProperties".to_owned(), Value::Bool(false));
    Ok(schema)
}

fn reject_unknown_fields(object: &Map<String, Value>, allowed: &[&str]) -> Result<(), AgentError> {
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(AgentError::InvalidToolCall(
            "unexpected tool argument field",
        ));
    }
    Ok(())
}

fn required_string(object: &Map<String, Value>, name: &str) -> Result<String, AgentError> {
    object
        .get(name)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or(AgentError::InvalidToolCall(
            "required string argument is missing",
        ))
}

fn optional_string(
    object: &Map<String, Value>,
    name: &str,
    default: &str,
) -> Result<String, AgentError> {
    match object.get(name) {
        None => Ok(default.to_owned()),
        Some(value) => value
            .as_str()
            .map(str::to_owned)
            .ok_or(AgentError::InvalidToolCall("argument must be a string")),
    }
}

fn optional_bool(
    object: &Map<String, Value>,
    name: &str,
    default: bool,
) -> Result<bool, AgentError> {
    match object.get(name) {
        None => Ok(default),
        Some(value) => value
            .as_bool()
            .ok_or(AgentError::InvalidToolCall("argument must be a boolean")),
    }
}

fn optional_bounded_usize(
    object: &Map<String, Value>,
    name: &str,
    default: usize,
    min: u64,
    max: u64,
) -> Result<usize, AgentError> {
    let raw = match object.get(name) {
        None => return Ok(default),
        Some(value) => value.as_u64().ok_or(AgentError::InvalidToolCall(
            "argument must be a non-negative integer",
        ))?,
    };
    if !(min..=max).contains(&raw) {
        return Err(AgentError::InvalidToolCall(
            "argument is outside its allowed range",
        ));
    }
    usize::try_from(raw).map_err(|_| AgentError::InvalidToolCall("integer argument is too large"))
}

fn parse_list(object: &Map<String, Value>) -> Result<ToolArguments, AgentError> {
    reject_unknown_fields(object, &["path", "recursive", "max_depth", "max_entries"])?;
    Ok(ToolArguments::List {
        path: optional_string(object, "path", ".")?,
        recursive: optional_bool(object, "recursive", false)?,
        max_depth: optional_bounded_usize(object, "max_depth", 2, 0, 8)?,
        max_entries: optional_bounded_usize(object, "max_entries", 200, 1, 500)?,
    })
}

fn parse_search(object: &Map<String, Value>) -> Result<ToolArguments, AgentError> {
    reject_unknown_fields(object, &["path", "query", "max_results"])?;
    let query = required_string(object, "query")?;
    if query.is_empty() || query.len() > 1024 {
        return Err(AgentError::InvalidToolCall("query must be 1..=1024 bytes"));
    }
    Ok(ToolArguments::Search {
        path: optional_string(object, "path", ".")?,
        query,
        max_results: optional_bounded_usize(object, "max_results", 50, 1, 100)?,
    })
}

fn parse_edit(object: &Map<String, Value>) -> Result<ToolArguments, AgentError> {
    reject_unknown_fields(object, &["path", "old_text", "new_text", "replace_all"])?;
    let old_text = required_string(object, "old_text")?;
    if old_text.is_empty() {
        return Err(AgentError::InvalidToolCall("old_text must not be empty"));
    }
    Ok(ToolArguments::Edit {
        path: required_string(object, "path")?,
        old_text,
        new_text: required_string(object, "new_text")?,
        replace_all: optional_bool(object, "replace_all", false)?,
    })
}

fn parse_command(object: &Map<String, Value>) -> Result<ToolArguments, AgentError> {
    reject_unknown_fields(object, &["executable", "args", "cwd"])?;
    let executable = required_string(object, "executable")?;
    if executable.is_empty() || executable.len() > 4096 || executable.contains('\0') {
        return Err(AgentError::InvalidToolCall("invalid executable"));
    }
    let args = match object.get("args") {
        None => {
            return Err(AgentError::InvalidToolCall(
                "required args array is missing",
            ))
        }
        Some(value) => value
            .as_array()
            .ok_or(AgentError::InvalidToolCall("args must be an array"))?,
    };
    if args.len() > 256 {
        return Err(AgentError::InvalidToolCall("too many command arguments"));
    }
    let mut total = 0usize;
    let mut parsed = Vec::with_capacity(args.len());
    for argument in args {
        let argument = argument.as_str().ok_or(AgentError::InvalidToolCall(
            "command arguments must be strings",
        ))?;
        if argument.len() > 16 * 1024 || argument.contains('\0') {
            return Err(AgentError::InvalidToolCall("command argument is invalid"));
        }
        total = total
            .checked_add(argument.len())
            .ok_or(AgentError::InvalidToolCall(
                "command arguments are too large",
            ))?;
        if total > 128 * 1024 {
            return Err(AgentError::InvalidToolCall(
                "command arguments are too large",
            ));
        }
        parsed.push(argument.to_owned());
    }
    Ok(ToolArguments::Command {
        executable,
        args: parsed,
        cwd: optional_string(object, "cwd", ".")?,
    })
}

fn validate_arguments(tool: &str, arguments: &ToolArguments) -> Result<(), AgentError> {
    if let ToolArguments::List {
        max_depth,
        max_entries,
        ..
    } = arguments
    {
        if *max_depth > 8 || *max_entries == 0 || *max_entries > 500 {
            return Err(AgentError::InvalidToolCall("list argument is out of range"));
        }
    }
    if let ToolArguments::Command { executable, .. } = arguments {
        if executable != executable.trim() || executable.chars().any(char::is_control) {
            return Err(AgentError::InvalidToolCall("invalid executable"));
        }
    }
    if ToolCatalog::category_for(tool).is_none() {
        return Err(AgentError::InvalidToolCall("tool is not allowlisted"));
    }
    Ok(())
}

fn request_fingerprint(
    tool: &str,
    workspace_id: &str,
    category: ToolCategory,
    canonical_arguments: &Value,
) -> String {
    let mut bytes = Vec::new();
    for part in [
        tool.as_bytes(),
        workspace_id.as_bytes(),
        category.as_str().as_bytes(),
    ] {
        bytes.extend_from_slice(&(part.len() as u64).to_le_bytes());
        bytes.extend_from_slice(part);
    }
    let encoded = serde_json::to_vec(canonical_arguments).unwrap_or_default();
    bytes.extend_from_slice(&(encoded.len() as u64).to_le_bytes());
    bytes.extend_from_slice(&encoded);
    let first = fnv1a64(&bytes, 0xcbf29ce484222325);
    let second = fnv1a64(&bytes, 0x84222325cbf29ce4);
    format!("{first:016x}{second:016x}")
}

fn fnv1a64(bytes: &[u8], offset: u64) -> u64 {
    let mut hash = offset;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::{ToolArguments, ToolCatalog, MODEL_TOOL_ALLOWLIST};
    use crate::error::AgentError;
    use manacode_provider::chat::{validate_tool_definitions, ToolCall};
    use serde_json::json;

    #[test]
    fn catalog_exposes_only_allowlisted_tools_without_workspace_identity() {
        let catalog = ToolCatalog::new().unwrap();
        let tools = catalog.definitions();
        assert_eq!(tools.len(), MODEL_TOOL_ALLOWLIST.len());
        for tool in &tools {
            assert!(MODEL_TOOL_ALLOWLIST.contains(&tool.name.as_str()));
            assert!(tool.parameters.get("workspace_id").is_none());
            assert!(tool.parameters["properties"].get("workspace_id").is_none());
            assert!(!tool.parameters["required"]
                .as_array()
                .unwrap()
                .iter()
                .any(|value| value == "workspace_id"));
        }
        validate_tool_definitions(&tools).unwrap();
    }

    #[test]
    fn validates_arguments_defaults_and_rejects_workspace_injection() {
        let catalog = ToolCatalog::new().unwrap();
        let call = ToolCall::new("filesystem.list", json!({})).with_id("a");
        let validated = catalog.validate_call(&call, "workspace-1", 1, 0).unwrap();
        assert_eq!(
            validated.arguments,
            ToolArguments::List {
                path: ".".into(),
                recursive: false,
                max_depth: 2,
                max_entries: 200
            }
        );
        assert_eq!(validated.workspace_id, "workspace-1");
        assert_eq!(validated.call_id, "call-1-0");

        let injected = ToolCall::new(
            "filesystem.read",
            json!({"workspace_id":"workspace-2","path":"a.txt"}),
        );
        assert!(matches!(
            catalog.validate_call(&injected, "workspace-1", 1, 0),
            Err(AgentError::InvalidToolCall(_))
        ));
    }

    #[test]
    fn rejects_unknown_tools_unexpected_fields_and_local_namespaces() {
        let catalog = ToolCatalog::new().unwrap();
        for name in [
            "workspace.register",
            "permissions.set",
            "settings.set",
            "command.exec",
            "filesystem.read",
        ] {
            let args = if name == "filesystem.read" {
                json!({"path":"a","extra":true})
            } else {
                json!({})
            };
            assert!(
                catalog
                    .validate_call(&ToolCall::new(name, args), "workspace-1", 1, 0)
                    .is_err(),
                "{name}"
            );
        }
    }

    #[test]
    fn command_validation_enforces_types_bounds_and_keeps_exact_argv() {
        let catalog = ToolCatalog::new().unwrap();
        let call = ToolCall::new(
            "command.run",
            json!({"executable":"echo","args":["a","b"],"cwd":"src"}),
        );
        let validated = catalog.validate_call(&call, "workspace-1", 2, 3).unwrap();
        assert_eq!(validated.category, super::ToolCategory::Command);
        assert_eq!(
            validated.arguments,
            ToolArguments::Command {
                executable: "echo".into(),
                args: vec!["a".into(), "b".into()],
                cwd: "src".into()
            }
        );
        assert!(validated.approval_summary().contains("unsandboxed"));
        assert!(validated.approval_summary().contains("echo a b"));
        assert_eq!(validated.approval_details()["args"], json!(["a", "b"]));
        assert_eq!(validated.approval_details()["cwd"], json!("src"));

        for invalid in [
            json!({"executable":"echo","args":"a"}),
            json!({"executable":"echo"}),
            json!({"executable":"","args":[]}),
            json!({"executable":"echo","args":[1]}),
            json!({"executable":"echo","args":[],"shell":true}),
        ] {
            assert!(catalog
                .validate_call(&ToolCall::new("command.run", invalid), "w", 1, 0)
                .is_err());
        }
    }

    #[test]
    fn fingerprint_changes_when_tool_workspace_or_arguments_change() {
        let catalog = ToolCatalog::new().unwrap();
        let first = catalog
            .validate_call(
                &ToolCall::new("filesystem.read", json!({"path":"a"})),
                "w1",
                1,
                0,
            )
            .unwrap();
        let second = catalog
            .validate_call(
                &ToolCall::new("filesystem.read", json!({"path":"b"})),
                "w1",
                1,
                0,
            )
            .unwrap();
        let third = catalog
            .validate_call(
                &ToolCall::new("filesystem.read", json!({"path":"a"})),
                "w2",
                1,
                0,
            )
            .unwrap();
        assert_ne!(first.request_hash, second.request_hash);
        assert_ne!(first.request_hash, third.request_hash);
        let repeat = catalog
            .validate_call(
                &ToolCall::new("filesystem.read", json!({"path":"a"})),
                "w1",
                9,
                9,
            )
            .unwrap();
        assert_eq!(first.request_hash, repeat.request_hash);
    }
}
