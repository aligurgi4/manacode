//! IPC protocol constants for the MANACODE daemon.
//!
//! JSON-RPC settings protocol and stable IPC names.

mod agent;

pub use agent::*;

use manacode_core::{LimitProfile, LimitsConfig, LimitsHandle, ResourceLimits};
use manacode_provider::{
    chat::{
        validate_chat_messages, validate_tool_calls, validate_tool_definitions, ChatMessage,
        ToolCall, ToolDefinition,
    },
    Provider, ProviderError,
};
use manacode_store::{Store, StoreError};
use manacode_tools::{ToolError, WorkspaceRegistry};
use serde_json::{json, Value};
use std::{ffi::OsString, path::PathBuf};

/// Version of the MANACODE IPC protocol.
pub const PROTOCOL_VERSION: &str = "0.1.0";

/// JSON-RPC version used by the planned IPC protocol.
pub const JSONRPC_VERSION: &str = "2.0";

/// Default Unix domain socket file name used by the daemon.
pub const DEFAULT_SOCKET_FILE_NAME: &str = "manacoded.sock";

/// JSON-RPC method for streaming Ollama chat requests.
pub const CHAT_STREAM_METHOD: &str = "ollama.chat.stream";
/// Notification method carrying one incremental assistant text chunk.
pub const CHAT_STREAM_DELTA_METHOD: &str = "ollama.chat.delta";
/// Notification method carrying validated model-requested tool calls.
pub const CHAT_STREAM_TOOL_CALLS_METHOD: &str = "ollama.chat.tool_calls";

/// Returns whether a request names a chat method that occupies a chat worker.
pub fn is_chat_method(request: &Value) -> bool {
    request
        .get("method")
        .and_then(Value::as_str)
        .is_some_and(|method| matches!(method, "ollama.chat" | CHAT_STREAM_METHOD))
}

/// Returns whether a request names a resource-limits method.
pub fn is_limits_method(request: &Value) -> bool {
    request
        .get("method")
        .and_then(Value::as_str)
        .is_some_and(|method| matches!(method, "limits.get" | "limits.set"))
}

/// Returns whether a request names a workspace or read-only project tool method.
pub fn is_tool_method(request: &Value) -> bool {
    request
        .get("method")
        .and_then(Value::as_str)
        .is_some_and(|method| {
            matches!(
                method,
                "workspace.register" | "workspace.list" | "tools.list"
            ) || method.starts_with("filesystem.")
                || method == "project.detect"
        })
}

struct ToolRpcError {
    code: i64,
    message: String,
    data: Option<Value>,
}

impl ToolRpcError {
    fn params() -> Self {
        Self {
            code: -32602,
            message: "Invalid params".to_owned(),
            data: None,
        }
    }

    fn method_not_found() -> Self {
        Self {
            code: -32601,
            message: "Method not found".to_owned(),
            data: None,
        }
    }

    fn plain(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    fn into_response(self, id: Value) -> Value {
        let mut error = json!({"code": self.code, "message": self.message});
        if let Some(data) = self.data {
            error["data"] = data;
        }
        json!({"jsonrpc": JSONRPC_VERSION, "id": id, "error": error})
    }
}

/// Dispatches workspace registration and read-only filesystem tool requests.
pub fn dispatch_tools(request: &Value, registry: &WorkspaceRegistry) -> Option<Value> {
    let Some(object) = request.as_object() else {
        return Some(error_response(Value::Null, -32600, "Invalid Request"));
    };
    let response_id = match object.get("id") {
        Some(Value::Null | Value::String(_) | Value::Number(_)) => object.get("id").cloned(),
        Some(_) => return Some(error_response(Value::Null, -32600, "Invalid Request")),
        None => None,
    };
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "jsonrpc" | "method" | "params" | "id"))
        || object.get("jsonrpc").and_then(Value::as_str) != Some(JSONRPC_VERSION)
        || object.get("method").and_then(Value::as_str).is_none()
        || object.get("params").is_some_and(|value| !value.is_object())
    {
        return Some(error_response(
            response_id.unwrap_or(Value::Null),
            -32600,
            "Invalid Request",
        ));
    }
    let notification = response_id.is_none();
    let method = object
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = object.get("params").cloned().unwrap_or_else(|| json!({}));
    let result = dispatch_tool_method(method, &params, registry);
    if notification {
        return None;
    }
    let id = response_id?;
    Some(match result {
        Ok(value) => json!({"jsonrpc": JSONRPC_VERSION, "id": id, "result": value}),
        Err(error) => error.into_response(id),
    })
}

fn dispatch_tool_method(
    method: &str,
    params: &Value,
    registry: &WorkspaceRegistry,
) -> Result<Value, ToolRpcError> {
    match method {
        "workspace.register" => {
            if !valid_fields(params, &["root"]) {
                return Err(ToolRpcError::params());
            }
            let root = params
                .get("root")
                .and_then(Value::as_str)
                .ok_or_else(ToolRpcError::params)?;
            registry
                .register(std::path::Path::new(root))
                .map(|workspace| json!(workspace))
                .map_err(map_tool_error)
        }
        "workspace.list" => {
            if !valid_fields(params, &[]) {
                return Err(ToolRpcError::params());
            }
            registry
                .list()
                .map(|items| json!({"workspaces":items}))
                .map_err(map_tool_error)
        }
        "tools.list" => {
            if !valid_fields(params, &[]) {
                return Err(ToolRpcError::params());
            }
            Ok(json!({"tools":manacode_tools::tool_definitions()}))
        }
        "filesystem.list" => {
            let allowed = [
                "workspace_id",
                "path",
                "recursive",
                "max_depth",
                "max_entries",
            ];
            if !has_only_fields(params, &allowed) {
                return Err(ToolRpcError::params());
            }
            let workspace = string_field(params, "workspace_id")?;
            let path = optional_string(params, "path", ".")?;
            let recursive = optional_bool(params, "recursive", false)?;
            let depth = optional_usize(params, "max_depth", 2)?;
            let limit = optional_usize(params, "max_entries", 200)?;
            registry
                .list_files(workspace, path, recursive, depth, limit)
                .map(|result| {
                    json!({
                        "entries": result.items,
                        "limit_reached": result.metadata.result_limit_reached,
                        "metadata": result.metadata,
                    })
                })
                .map_err(map_tool_error)
        }
        "filesystem.read" => {
            if !valid_fields(params, &["workspace_id", "path"]) {
                return Err(ToolRpcError::params());
            }
            registry
                .read_file(
                    string_field(params, "workspace_id")?,
                    string_field(params, "path")?,
                )
                .map(|content| json!({"content":content,"bytes":content.len()}))
                .map_err(map_tool_error)
        }
        "filesystem.search" => {
            let allowed = ["workspace_id", "path", "query", "max_results"];
            if !has_only_fields(params, &allowed) {
                return Err(ToolRpcError::params());
            }
            let workspace = string_field(params, "workspace_id")?;
            let path = optional_string(params, "path", ".")?;
            let query = string_field(params, "query")?;
            let limit = optional_usize(params, "max_results", 50)?;
            registry
                .search(workspace, path, query, limit)
                .map(|result| {
                    json!({
                        "matches": result.items,
                        "limit_reached": result.metadata.result_limit_reached,
                        "metadata": result.metadata,
                    })
                })
                .map_err(map_tool_error)
        }
        "project.detect" => {
            if !valid_fields(params, &["workspace_id"]) {
                return Err(ToolRpcError::params());
            }
            registry
                .detect(string_field(params, "workspace_id")?)
                .map(|found| json!(found))
                .map_err(map_tool_error)
        }
        _ => Err(ToolRpcError::method_not_found()),
    }
}

fn has_only_fields(params: &Value, allowed: &[&str]) -> bool {
    params
        .as_object()
        .is_some_and(|object| object.keys().all(|key| allowed.contains(&key.as_str())))
}

fn string_field<'a>(params: &'a Value, name: &str) -> Result<&'a str, ToolRpcError> {
    params
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(ToolRpcError::params)
}

fn optional_string<'a>(
    params: &'a Value,
    name: &str,
    default: &'a str,
) -> Result<&'a str, ToolRpcError> {
    match params.get(name) {
        None => Ok(default),
        Some(value) => value.as_str().ok_or_else(ToolRpcError::params),
    }
}

fn optional_bool(params: &Value, name: &str, default: bool) -> Result<bool, ToolRpcError> {
    match params.get(name) {
        None => Ok(default),
        Some(value) => value.as_bool().ok_or_else(ToolRpcError::params),
    }
}

fn optional_usize(params: &Value, name: &str, default: usize) -> Result<usize, ToolRpcError> {
    match params.get(name) {
        None => Ok(default),
        Some(value) => value
            .as_u64()
            .and_then(|value| usize::try_from(value).ok())
            .ok_or_else(ToolRpcError::params),
    }
}

fn map_tool_error(error: ToolError) -> ToolRpcError {
    match error {
        ToolError::InvalidWorkspace => ToolRpcError::plain(-32010, "Invalid workspace identifier"),
        ToolError::InvalidWorkspaceRoot => {
            ToolRpcError::plain(-32011, "Workspace root is unavailable or invalid")
        }
        ToolError::InvalidPath => ToolRpcError::plain(-32012, "Invalid workspace-relative path"),
        ToolError::NotFound => {
            ToolRpcError::plain(-32013, "Workspace path was not found or is inaccessible")
        }
        ToolError::NotFile => ToolRpcError::plain(-32014, "Workspace path is not a regular file"),
        ToolError::TooLarge { limit } => {
            ToolRpcError::plain(-32015, format!("File exceeds the {limit} byte limit"))
        }
        ToolError::Binary => {
            ToolRpcError::plain(-32016, "File is binary or is not valid UTF-8 text")
        }
        ToolError::Sensitive => ToolRpcError {
            code: -32017,
            message: "Access blocked because this path or file content may contain secrets"
                .to_owned(),
            data: Some(json!({"kind": "sensitive_file_access_blocked"})),
        },
        ToolError::HardLink => ToolRpcError::plain(-32018, "Hard-linked files cannot be modified"),
        ToolError::NoMatch => ToolRpcError::plain(-32019, "Edit target text was not found"),
        ToolError::AmbiguousMatch => {
            ToolRpcError::plain(-32020, "Edit target text matched more than once")
        }
        ToolError::InvalidCommand => ToolRpcError::plain(-32021, "Invalid or disallowed command"),
        ToolError::CommandSpawn => ToolRpcError::plain(-32022, "Command could not be started"),
        ToolError::InvalidArguments => {
            ToolRpcError::plain(-32602, "Invalid params or resource limit")
        }
        ToolError::Io => ToolRpcError::plain(-32603, "Filesystem operation failed"),
    }
}

/// A malformed or missing path configuration value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathError {
    /// The path value was present but empty.
    Empty(&'static str),
    /// The path value was relative where an absolute path is required.
    Relative(&'static str, PathBuf),
    /// Neither `XDG_STATE_HOME` nor `HOME` was available.
    MissingStateDirectory,
}

impl std::fmt::Display for PathError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty(name) => write!(formatter, "{name} must not be empty"),
            Self::Relative(name, path) => {
                write!(
                    formatter,
                    "{name} must be an absolute path: {}",
                    path.display()
                )
            }
            Self::MissingStateDirectory => {
                formatter.write_str("HOME or XDG_STATE_HOME must be set")
            }
        }
    }
}

impl std::error::Error for PathError {}

/// Resolves the state directory shared by the daemon and CLI.
///
/// `XDG_STATE_HOME` takes precedence over `HOME`. A value that is explicitly
/// set but empty or relative is rejected rather than silently replaced.
pub fn resolve_state_dir(
    xdg_state_home: Option<OsString>,
    home: Option<OsString>,
) -> Result<PathBuf, PathError> {
    if let Some(path) = absolute_path("XDG_STATE_HOME", xdg_state_home)? {
        return Ok(path);
    }
    let home = absolute_path("HOME", home)?.ok_or(PathError::MissingStateDirectory)?;
    Ok(home.join(".local/state"))
}

/// Resolves the daemon socket path using the CLI and daemon path contract.
///
/// An explicit override takes precedence over `MANACODE_SOCKET`, which takes
/// precedence over the state-directory default. Explicit path values must be
/// absolute.
pub fn resolve_socket_path(
    override_path: Option<PathBuf>,
    manacode_socket: Option<OsString>,
    xdg_state_home: Option<OsString>,
    home: Option<OsString>,
) -> Result<PathBuf, PathError> {
    if let Some(path) = override_path {
        return require_absolute("--socket", path);
    }
    if let Some(path) = absolute_path("MANACODE_SOCKET", manacode_socket)? {
        return Ok(path);
    }
    Ok(resolve_state_dir(xdg_state_home, home)?
        .join("manacode")
        .join(DEFAULT_SOCKET_FILE_NAME))
}

fn absolute_path(
    name: &'static str,
    value: Option<OsString>,
) -> Result<Option<PathBuf>, PathError> {
    value
        .map(|value| require_absolute(name, PathBuf::from(value)))
        .transpose()
}

fn require_absolute(name: &'static str, path: PathBuf) -> Result<PathBuf, PathError> {
    if path.as_os_str().is_empty() {
        return Err(PathError::Empty(name));
    }
    if !path.is_absolute() {
        return Err(PathError::Relative(name, path));
    }
    Ok(path)
}

/// Dispatches one JSON-RPC request against the daemon's shared store.
///
/// The returned JSON value is a JSON-RPC response. Notifications do not have
/// an id and return `None` as required by JSON-RPC 2.0.
pub fn dispatch(request: &Value, store: &mut Store) -> Option<Value> {
    let Some(object) = request.as_object() else {
        return Some(error_response(Value::Null, -32600, "Invalid Request"));
    };
    let id = object.get("id");
    let response_id = match id {
        Some(Value::Null | Value::String(_) | Value::Number(_)) => id.cloned(),
        Some(_) => return Some(error_response(Value::Null, -32600, "Invalid Request")),
        None => None,
    };
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "jsonrpc" | "method" | "params" | "id"))
        || object.get("jsonrpc").and_then(Value::as_str) != Some(JSONRPC_VERSION)
        || object.get("method").and_then(Value::as_str).is_none()
        || object
            .get("params")
            .is_some_and(|params| !params.is_object() && !params.is_array())
    {
        return response_id
            .map(|id| error_response(id, -32600, "Invalid Request"))
            .or_else(|| Some(error_response(Value::Null, -32600, "Invalid Request")));
    }
    let notification = response_id.is_none();
    let method = object
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = object.get("params").cloned().unwrap_or_else(|| json!({}));
    let result = match method {
        "settings.list" => {
            if !params.as_object().is_some_and(serde_json::Map::is_empty) {
                Err((-32602, "Invalid params".to_owned()))
            } else {
                store
                    .list_settings()
                    .map(|values| json!(values))
                    .map_err(internal_error)
            }
        }
        "settings.get" => with_key(&params, |key| {
            let setting = store.get_setting(key).map_err(map_store_error)?;
            setting
                .map(|setting| json!(setting.value))
                .ok_or_else(|| (-32004, "Setting not found".to_owned()))
        }),
        "settings.set" => {
            let key = params.get("key").and_then(Value::as_str);
            let value = params.get("value");
            match (key, value) {
                (Some(key), Some(value)) if valid_fields(&params, &["key", "value"]) => store
                    .set_setting(key, value)
                    .map(|()| json!({"key": key, "value": value}))
                    .map_err(map_store_error),
                _ => Err((-32602, "Invalid params".to_owned())),
            }
        }
        "settings.delete" => with_key(&params, |key| {
            store
                .delete_setting(key)
                .map(|deleted| json!({"deleted": deleted}))
                .map_err(map_store_error)
        }),
        method if is_limits_method(request) => (|| {
            let config = store.load_limits_config().map_err(map_store_error)?;
            let runtime = LimitsHandle::new(&config).map_err(invalid_limits_error)?;
            handle_limits_method(method, &params, store, &runtime)
        })(),
        _ => Err((-32601, "Method not found".to_owned())),
    };
    if notification {
        return None;
    }
    let id = response_id?;
    Some(match result {
        Ok(result) => json!({"jsonrpc": JSONRPC_VERSION, "id": id, "result": result}),
        Err((code, message)) => error_response(id, code, &message),
    })
}

/// Dispatches a limits configuration request and applies it to `runtime`.
///
/// The configuration is validated and persisted before the shared runtime
/// snapshot is replaced. Invalid updates leave both persistence and runtime
/// unchanged.
pub fn dispatch_limits(
    request: &Value,
    store: &mut Store,
    runtime: &LimitsHandle,
) -> Option<Value> {
    let Some(object) = request.as_object() else {
        return Some(error_response(Value::Null, -32600, "Invalid Request"));
    };
    let id = object.get("id");
    let response_id = match id {
        Some(Value::Null | Value::String(_) | Value::Number(_)) => id.cloned(),
        Some(_) => return Some(error_response(Value::Null, -32600, "Invalid Request")),
        None => None,
    };
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "jsonrpc" | "method" | "params" | "id"))
        || object.get("jsonrpc").and_then(Value::as_str) != Some(JSONRPC_VERSION)
        || object.get("method").and_then(Value::as_str).is_none()
        || object
            .get("params")
            .is_some_and(|params| !params.is_object() && !params.is_array())
    {
        return response_id
            .map(|id| error_response(id, -32600, "Invalid Request"))
            .or_else(|| Some(error_response(Value::Null, -32600, "Invalid Request")));
    }
    let notification = response_id.is_none();
    let method = object
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = object.get("params").cloned().unwrap_or_else(|| json!({}));
    let result = handle_limits_method(method, &params, store, runtime);
    if notification {
        return None;
    }
    let id = response_id?;
    Some(match result {
        Ok(result) => json!({"jsonrpc": JSONRPC_VERSION, "id": id, "result": result}),
        Err((code, message)) => error_response(id, code, &message),
    })
}

fn handle_limits_method(
    method: &str,
    params: &Value,
    store: &mut Store,
    runtime: &LimitsHandle,
) -> Result<Value, (i64, String)> {
    match method {
        "limits.get" => {
            if !valid_fields(params, &[]) {
                return Err((-32602, "Invalid params".to_owned()));
            }
            Ok(json!(runtime.status()))
        }
        "limits.set" => {
            let config = parse_limits_config(params)?;
            store.save_limits_config(&config).map_err(map_store_error)?;
            let status = runtime.replace(&config).map_err(invalid_limits_error)?;
            Ok(json!(status))
        }
        _ => Err((-32601, "Method not found".to_owned())),
    }
}

fn parse_limits_config(params: &Value) -> Result<LimitsConfig, (i64, String)> {
    let object = params
        .as_object()
        .ok_or((-32602, "Invalid params".to_owned()))?;
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "profile" | "custom" | "limits"))
    {
        return Err((-32602, "Invalid params".to_owned()));
    }
    let profile_name = object.get("profile").and_then(Value::as_str).ok_or((
        -32602,
        "profile must be low, balanced, high, or custom".to_owned(),
    ))?;
    let profile = LimitProfile::parse(profile_name).ok_or((
        -32602,
        "profile must be low, balanced, high, or custom".to_owned(),
    ))?;
    let custom_value = match (object.get("custom"), object.get("limits")) {
        (Some(_), Some(_)) => {
            return Err((
                -32602,
                "specify either custom or limits, not both".to_owned(),
            ));
        }
        (Some(value), None) | (None, Some(value)) => Some(value),
        (None, None) => None,
    };
    if profile != LimitProfile::Custom {
        if custom_value.is_some() {
            return Err((
                -32602,
                "custom values are only valid with the custom profile".to_owned(),
            ));
        }
        let config = LimitsConfig {
            profile,
            custom: None,
        };
        config.validate().map_err(invalid_limits_error)?;
        return Ok(config);
    }
    let custom_value = custom_value
        .filter(|value| !value.is_null())
        .ok_or((-32602, "custom profile requires limits values".to_owned()))?;
    let custom = serde_json::from_value::<ResourceLimits>(custom_value.clone())
        .map_err(|error| (-32602, format!("Invalid custom limits: {error}")))?;
    let config = LimitsConfig {
        profile: LimitProfile::Custom,
        custom: Some(custom),
    };
    config.validate().map_err(invalid_limits_error)?;
    Ok(config)
}

fn invalid_limits_error(error: impl std::fmt::Display) -> (i64, String) {
    (-32602, format!("Invalid limits: {error}"))
}

/// Returns whether a request names an Ollama provider method.
pub fn is_provider_method(request: &Value) -> bool {
    request
        .get("method")
        .and_then(Value::as_str)
        .is_some_and(|method| method.starts_with("ollama."))
}

/// Validated parameters for a streaming chat request.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamingChatRequest {
    /// JSON-RPC request identifier used to correlate stream frames.
    pub id: Value,
    /// Provider-neutral conversation messages.
    pub messages: Vec<ChatMessage>,
    /// Optional model-visible tool definitions.
    pub tools: Vec<ToolDefinition>,
}

/// Validates a streaming chat JSON-RPC request.
///
/// Returns `Ok(None)` for notifications without a request id. A streaming
/// notification is ignored because event frames cannot be correlated without a
/// request id. Validation failures return a complete JSON-RPC error response.
pub fn parse_chat_stream_request(request: &Value) -> Result<Option<StreamingChatRequest>, Value> {
    let Some(object) = request.as_object() else {
        return Err(error_response(Value::Null, -32600, "Invalid Request"));
    };
    let id = object.get("id");
    let response_id = match id {
        Some(Value::Null | Value::String(_) | Value::Number(_)) => id.cloned(),
        Some(_) => return Err(error_response(Value::Null, -32600, "Invalid Request")),
        None => None,
    };
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "jsonrpc" | "method" | "params" | "id"))
        || object.get("jsonrpc").and_then(Value::as_str) != Some(JSONRPC_VERSION)
        || object.get("method").and_then(Value::as_str).is_none()
        || object
            .get("params")
            .is_some_and(|params| !params.is_object() && !params.is_array())
    {
        return Err(error_response(
            response_id.unwrap_or(Value::Null),
            -32600,
            "Invalid Request",
        ));
    }
    let method = object
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = object.get("params").cloned().unwrap_or_else(|| json!({}));
    let validated = if method == CHAT_STREAM_METHOD {
        parse_chat_stream_params(&params)
    } else {
        Err((-32601, "Method not found".to_owned()))
    };
    let Some(id) = response_id else {
        return Ok(None);
    };
    match validated {
        Ok((messages, tools)) => Ok(Some(StreamingChatRequest {
            id,
            messages,
            tools,
        })),
        Err((code, message)) => Err(error_response(id, code, &message)),
    }
}

fn parse_chat_stream_params(
    params: &Value,
) -> Result<(Vec<ChatMessage>, Vec<ToolDefinition>), (i64, String)> {
    let Some(object) = params.as_object() else {
        return Err((-32602, "Invalid params".to_owned()));
    };
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "messages" | "tools"))
        || !object.contains_key("messages")
    {
        return Err((-32602, "Invalid params".to_owned()));
    }
    let messages = serde_json::from_value::<Vec<ChatMessage>>(object["messages"].clone())
        .map_err(|_| (-32602, "Invalid chat messages".to_owned()))?;
    if messages.is_empty() {
        return Err((-32602, "At least one chat message is required".to_owned()));
    }
    validate_chat_messages(&messages).map_err(|_| (-32602, "Invalid chat messages".to_owned()))?;
    let tools = match object.get("tools") {
        None => Vec::new(),
        Some(value) => serde_json::from_value::<Vec<ToolDefinition>>(value.clone())
            .map_err(|_| (-32602, "Invalid tool definitions".to_owned()))?,
    };
    validate_tool_definitions(&tools)
        .map_err(|_| (-32602, "Invalid tool definitions".to_owned()))?;
    Ok((messages, tools))
}

/// Builds a notification carrying one streamed assistant text chunk.
pub fn chat_stream_delta_notification(request_id: &Value, content: &str) -> Value {
    json!({
        "jsonrpc": JSONRPC_VERSION,
        "method": CHAT_STREAM_DELTA_METHOD,
        "params": {"request_id": request_id, "content": content}
    })
}

/// Builds a notification carrying validated tool calls requested by the model.
pub fn chat_stream_tool_calls_notification(request_id: &Value, tool_calls: &[ToolCall]) -> Value {
    json!({
        "jsonrpc": JSONRPC_VERSION,
        "method": CHAT_STREAM_TOOL_CALLS_METHOD,
        "params": {"request_id": request_id, "tool_calls": tool_calls}
    })
}

/// One incremental notification delivered during a streaming chat request.
#[derive(Debug, Clone, PartialEq)]
pub enum ChatStreamNotification {
    /// Assistant text emitted as it becomes available.
    Delta(String),
    /// Validated model-requested tool calls.
    ToolCalls(Vec<ToolCall>),
}

/// Parses one streaming chat IPC line.
///
/// Returns `Ok(None)` when `frame` is not a notification, allowing the caller
/// to validate it as the final JSON-RPC response. Malformed notifications and
/// notifications correlated to another request are rejected.
///
/// # Errors
///
/// Returns a human-readable protocol error when the frame is malformed, has
/// unexpected fields, references a different request, or carries invalid
/// content or tool calls.
pub fn parse_chat_stream_notification(
    frame: &Value,
    expected_request_id: &Value,
) -> Result<Option<ChatStreamNotification>, String> {
    let Some(object) = frame.as_object() else {
        return Err("daemon stream frame must be a JSON object".to_owned());
    };
    if !object.contains_key("method") {
        return Ok(None);
    }
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "jsonrpc" | "method" | "params"))
        || object.get("jsonrpc").and_then(Value::as_str) != Some(JSONRPC_VERSION)
    {
        return Err("daemon stream notification has unexpected fields".to_owned());
    }
    let method = object
        .get("method")
        .and_then(Value::as_str)
        .ok_or_else(|| "daemon stream notification method must be a string".to_owned())?;
    let params = object
        .get("params")
        .and_then(Value::as_object)
        .ok_or_else(|| "daemon stream notification params must be an object".to_owned())?;
    if params.get("request_id") != Some(expected_request_id) {
        return Err("daemon stream notification does not match the request".to_owned());
    }
    match method {
        CHAT_STREAM_DELTA_METHOD => {
            if params.len() != 2 {
                return Err("daemon stream delta contains unexpected fields".to_owned());
            }
            let content = params
                .get("content")
                .and_then(Value::as_str)
                .ok_or_else(|| "daemon stream delta content must be a string".to_owned())?;
            if content.is_empty() {
                return Err("daemon stream returned an empty delta".to_owned());
            }
            Ok(Some(ChatStreamNotification::Delta(content.to_owned())))
        }
        CHAT_STREAM_TOOL_CALLS_METHOD => {
            if params.len() != 2 {
                return Err("daemon stream tool call frame contains unexpected fields".to_owned());
            }
            let raw = params
                .get("tool_calls")
                .cloned()
                .ok_or_else(|| "daemon stream tool calls are missing".to_owned())?;
            let tool_calls = serde_json::from_value::<Vec<ToolCall>>(raw)
                .map_err(|_| "daemon stream contained invalid tool calls".to_owned())?;
            if tool_calls.is_empty() || validate_tool_calls(&tool_calls).is_err() {
                return Err("daemon stream contained invalid tool calls".to_owned());
            }
            Ok(Some(ChatStreamNotification::ToolCalls(tool_calls)))
        }
        _ => Err("daemon stream used an unknown notification method".to_owned()),
    }
}

/// Builds a JSON-RPC error response for a provider failure.
pub fn provider_error_response(id: Value, error: ProviderError) -> Value {
    let (code, message) = map_provider_error(error);
    error_response(id, code, &message)
}

/// Dispatches one Ollama JSON-RPC request through the provider abstraction.
pub async fn dispatch_provider(request: &Value, provider: &dyn Provider) -> Option<Value> {
    let Some(object) = request.as_object() else {
        return Some(error_response(Value::Null, -32600, "Invalid Request"));
    };
    let id = object.get("id");
    let response_id = match id {
        Some(Value::Null | Value::String(_) | Value::Number(_)) => id.cloned(),
        Some(_) => return Some(error_response(Value::Null, -32600, "Invalid Request")),
        None => None,
    };
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "jsonrpc" | "method" | "params" | "id"))
        || object.get("jsonrpc").and_then(Value::as_str) != Some(JSONRPC_VERSION)
        || object.get("method").and_then(Value::as_str).is_none()
        || object
            .get("params")
            .is_some_and(|params| !params.is_object() && !params.is_array())
    {
        return Some(error_response(
            response_id.unwrap_or(Value::Null),
            -32600,
            "Invalid Request",
        ));
    }
    let notification = response_id.is_none();
    let method = object
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = object.get("params").cloned().unwrap_or_else(|| json!({}));
    let result = match method {
        "ollama.models" if valid_fields(&params, &[]) => provider
            .list_models()
            .await
            .and_then(|models| {
                serde_json::to_value(models).map_err(|_| ProviderError::InvalidResponse)
            })
            .map(|models| json!({"models": models, "selected_model": provider.selected_model()}))
            .map_err(map_provider_error),
        "ollama.select_model" => {
            if !valid_fields(&params, &["model"]) {
                Err((-32602, "Invalid params".to_owned()))
            } else if let Some(model) = params.get("model").and_then(Value::as_str) {
                provider
                    .select_model(model.to_owned())
                    .map(|()| json!({"model": model}))
                    .map_err(map_provider_error)
            } else {
                Err((-32602, "Invalid params".to_owned()))
            }
        }
        "ollama.chat" => {
            if !valid_fields(&params, &["messages"]) {
                Err((-32602, "Invalid params".to_owned()))
            } else {
                match serde_json::from_value::<Vec<ChatMessage>>(params["messages"].clone()) {
                    Err(_) => Err((-32602, "Invalid chat messages".to_owned())),
                    Ok(messages) if messages.is_empty() => {
                        Err((-32602, "At least one chat message is required".to_owned()))
                    }
                    // The provider future is awaited without a store lock.
                    Ok(messages) => provider
                        .chat(messages)
                        .await
                        .map(|content| json!({"content": content}))
                        .map_err(map_provider_error),
                }
            }
        }
        _ => Err((-32601, "Method not found".to_owned())),
    };
    if notification {
        return None;
    }
    let id = response_id?;
    Some(match result {
        Ok(result) => json!({"jsonrpc": JSONRPC_VERSION, "id": id, "result": result}),
        Err((code, message)) => error_response(id, code, &message),
    })
}

fn map_provider_error(error: ProviderError) -> (i64, String) {
    match error {
        ProviderError::Unavailable => (-32001, "Ollama is unavailable".to_owned()),
        ProviderError::Timeout => (-32002, "Ollama request timed out".to_owned()),
        ProviderError::HttpStatus(status) => {
            (-32003, format!("Ollama returned HTTP status {status}"))
        }
        ProviderError::InvalidResponse => (-32004, "Ollama returned invalid data".to_owned()),
        ProviderError::InvalidModel => (-32602, "Invalid or unselected model".to_owned()),
        ProviderError::InvalidRequest(_) => (-32602, "Invalid provider request".to_owned()),
        ProviderError::UnsupportedCapability(_) => (
            -32005,
            "Provider does not support the requested capability".to_owned(),
        ),
        ProviderError::Request(message) => {
            tracing::warn!("Ollama provider request failed: {message}");
            (-32000, "Ollama request failed".to_owned())
        }
    }
}

fn valid_fields(params: &Value, fields: &[&str]) -> bool {
    params.as_object().is_some_and(|object| {
        object.len() == fields.len() && fields.iter().all(|field| object.contains_key(*field))
    })
}

fn with_key(
    params: &Value,
    action: impl FnOnce(&str) -> Result<Value, (i64, String)>,
) -> Result<Value, (i64, String)> {
    if !valid_fields(params, &["key"]) {
        return Err((-32602, "Invalid params".to_owned()));
    }
    let key = params
        .get("key")
        .and_then(Value::as_str)
        .ok_or((-32602, "Invalid params".to_owned()))?;
    action(key)
}

fn map_store_error(error: StoreError) -> (i64, String) {
    match error {
        StoreError::Setting(manacode_core::SettingError::InvalidKey(_)) => {
            (-32602, "Invalid setting key".to_owned())
        }
        StoreError::Setting(manacode_core::SettingError::ReservedKey(_)) => {
            (-32602, "Reserved setting key".to_owned())
        }
        StoreError::Limits(error) => invalid_limits_error(error),
        other => internal_error(other),
    }
}

fn internal_error(error: impl std::fmt::Display) -> (i64, String) {
    tracing::error!("settings operation failed: {error}");
    (-32603, "Internal error".to_owned())
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": JSONRPC_VERSION, "id": id, "error": {"code": code, "message": message}})
}

#[cfg(test)]
mod tests {
    use super::{
        chat_stream_delta_notification, chat_stream_tool_calls_notification, dispatch,
        dispatch_limits, dispatch_provider, is_chat_method, is_limits_method,
        parse_chat_stream_notification, parse_chat_stream_request, provider_error_response,
        resolve_socket_path, resolve_state_dir, ChatStreamNotification, PathError,
        CHAT_STREAM_DELTA_METHOD, CHAT_STREAM_METHOD, CHAT_STREAM_TOOL_CALLS_METHOD,
        DEFAULT_SOCKET_FILE_NAME,
    };
    use manacode_core::{
        ApprovalPolicy, LimitProfile, LimitsConfig, LimitsHandle, PermissionPolicy, ResourceLimits,
        LIMITS_SETTING_KEY, PERMISSIONS_SETTING_KEY,
    };
    use manacode_provider::chat::{ChatMessage, ToolCall, ToolDefinition};
    use manacode_provider::ollama::OllamaProvider;
    use manacode_provider::{Provider, ProviderError};
    use manacode_store::Store;
    use serde_json::json;
    use std::{
        ffi::OsString,
        path::{Path, PathBuf},
    };

    #[test]
    fn default_socket_file_name_matches_architecture() {
        assert_eq!(DEFAULT_SOCKET_FILE_NAME, "manacoded.sock");
    }

    #[test]
    fn socket_path_uses_precedence_and_rejects_invalid_values() {
        let absolute = PathBuf::from("/tmp/manacode.sock");
        assert_eq!(
            resolve_socket_path(Some(absolute.clone()), None, None, None),
            Ok(absolute.clone())
        );
        assert_eq!(
            resolve_socket_path(None, Some(OsString::from("/tmp/manacode.sock")), None, None),
            Ok(absolute)
        );
        assert_eq!(
            resolve_socket_path(None, None, None, Some(OsString::from("/home/alice"))),
            Ok(Path::new("/home/alice/.local/state/manacode/manacoded.sock").to_path_buf())
        );
        assert_eq!(
            resolve_socket_path(
                None,
                None,
                Some(OsString::from("/var/lib/manacode")),
                Some(OsString::from("/home/alice"))
            ),
            Ok(Path::new("/var/lib/manacode/manacode/manacoded.sock").to_path_buf())
        );
        assert_eq!(
            resolve_socket_path(None, None, None, None),
            Err(PathError::MissingStateDirectory)
        );
    }

    #[test]
    fn relative_and_empty_path_values_are_rejected() {
        assert_eq!(
            resolve_socket_path(Some(PathBuf::from("relative.sock")), None, None, None),
            Err(PathError::Relative(
                "--socket",
                PathBuf::from("relative.sock")
            ))
        );
        assert_eq!(
            resolve_socket_path(None, Some(OsString::from("relative.sock")), None, None),
            Err(PathError::Relative(
                "MANACODE_SOCKET",
                PathBuf::from("relative.sock")
            ))
        );
        assert_eq!(
            resolve_socket_path(None, None, Some(OsString::from("state")), None),
            Err(PathError::Relative(
                "XDG_STATE_HOME",
                PathBuf::from("state")
            ))
        );
        assert_eq!(
            resolve_state_dir(None, Some(OsString::from("home"))),
            Err(PathError::Relative("HOME", PathBuf::from("home")))
        );
        assert_eq!(
            resolve_socket_path(None, Some(OsString::new()), None, None),
            Err(PathError::Empty("MANACODE_SOCKET"))
        );
        assert_eq!(
            resolve_state_dir(Some(OsString::new()), None),
            Err(PathError::Empty("XDG_STATE_HOME"))
        );
        assert_eq!(
            resolve_state_dir(None, Some(OsString::new())),
            Err(PathError::Empty("HOME"))
        );
    }

    #[test]
    fn limits_dispatch_gets_sets_validates_and_persists() {
        let mut store = Store::open(":memory:").unwrap();
        let runtime = LimitsHandle::new(&LimitsConfig::default()).unwrap();
        assert!(is_limits_method(&json!({"method":"limits.get"})));
        assert!(is_limits_method(&json!({"method":"limits.set"})));

        let response = dispatch_limits(
            &json!({"jsonrpc":"2.0","id":1,"method":"limits.get","params":{}}),
            &mut store,
            &runtime,
        )
        .unwrap();
        assert_eq!(response["result"]["profile"], "balanced");
        assert_eq!(
            response["result"]["limits"],
            json!(ResourceLimits::default())
        );
        assert_eq!(response["result"]["custom"], json!(null));

        let response = dispatch_limits(
            &json!({"jsonrpc":"2.0","id":2,"method":"limits.set","params":{"profile":"low"}}),
            &mut store,
            &runtime,
        )
        .unwrap();
        assert_eq!(response["result"]["profile"], "low");
        assert_eq!(response["result"]["limits"], json!(ResourceLimits::low()));
        assert_eq!(runtime.limits(), ResourceLimits::low());
        assert_eq!(
            store.load_limits_config().unwrap().profile,
            LimitProfile::Low
        );

        let before = runtime.status();
        for (id, params) in [
            (3, json!({"profile":"unknown"})),
            (4, json!({"profile":"custom"})),
            (
                5,
                json!({"profile":"custom","custom":{"max_connections":0}}),
            ),
            (
                6,
                json!({"profile":"custom","custom":json!(ResourceLimits {
                    max_connections: 65,
                    ..ResourceLimits::default()
                })}),
            ),
            (
                7,
                json!({"profile":"low","custom":json!(ResourceLimits::default())}),
            ),
            (8, json!({"profile":"low","extra":true})),
        ] {
            let response = dispatch_limits(
                &json!({"jsonrpc":"2.0","id":id,"method":"limits.set","params":params}),
                &mut store,
                &runtime,
            )
            .unwrap();
            assert_eq!(response["error"]["code"], -32602, "response: {response}");
            assert_eq!(runtime.status(), before, "invalid update changed runtime");
            assert_eq!(
                store.load_limits_config().unwrap().profile,
                LimitProfile::Low,
                "invalid update changed persistence"
            );
        }

        let custom = ResourceLimits {
            max_connections: 7,
            ..ResourceLimits::low()
        };
        let response = dispatch_limits(
            &json!({
                "jsonrpc":"2.0",
                "id":9,
                "method":"limits.set",
                "params":{"profile":"custom","limits":custom}
            }),
            &mut store,
            &runtime,
        )
        .unwrap();
        assert_eq!(response["result"]["profile"], "custom");
        assert_eq!(response["result"]["limits"], json!(custom));
        assert_eq!(response["result"]["custom"], json!(custom));
        assert_eq!(runtime.limits(), custom);
        let persisted = store.load_limits_config().unwrap();
        assert_eq!(persisted.profile, LimitProfile::Custom);
        assert_eq!(persisted.custom, Some(custom));

        let generic = dispatch(
            &json!({"jsonrpc":"2.0","id":10,"method":"limits.get","params":{}}),
            &mut store,
        )
        .unwrap();
        assert_eq!(generic["result"]["profile"], "custom");
        assert_eq!(generic["result"]["limits"], json!(custom));

        let notification = dispatch_limits(
            &json!({"jsonrpc":"2.0","method":"limits.set","params":{"profile":"high"}}),
            &mut store,
            &runtime,
        );
        assert_eq!(notification, None);
        assert_eq!(runtime.limits(), ResourceLimits::high());
        assert_eq!(
            store.load_limits_config().unwrap().profile,
            LimitProfile::High
        );
    }

    #[test]
    fn settings_dispatch_validates_and_handles_crud() {
        let mut store = Store::open(":memory:").unwrap();
        let response = dispatch(&json!({"jsonrpc":"2.0","id":1,"method":"settings.set","params":{"key":"theme","value":"dark"}}), &mut store).unwrap();
        assert_eq!(response["result"]["value"], "dark");
        let response = dispatch(
            &json!({"jsonrpc":"2.0","id":2,"method":"settings.get","params":{"key":"theme"}}),
            &mut store,
        )
        .unwrap();
        assert_eq!(response["result"], "dark");
        let response = dispatch(
            &json!({"jsonrpc":"2.0","id":6,"method":"settings.list"}),
            &mut store,
        )
        .unwrap();
        assert_eq!(response["result"][0]["key"], "theme");
        let response = dispatch(
            &json!({"jsonrpc":"2.0","id":3,"method":"settings.get","params":{"key":"bad key"}}),
            &mut store,
        )
        .unwrap();
        assert_eq!(response["error"]["code"], -32602);
        let response = dispatch(
            &json!({"jsonrpc":"2.0","id":7,"method":"settings.get","params":{"key":"absent"}}),
            &mut store,
        )
        .unwrap();
        assert_eq!(response["error"]["code"], -32004);
        let response = dispatch(
            &json!({"jsonrpc":"2.0","id":8,"method":"settings.delete","params":{"key":"theme"}}),
            &mut store,
        )
        .unwrap();
        assert_eq!(response["result"]["deleted"], true);
        let response = dispatch(
            &json!({"jsonrpc":"2.0","id":4,"method":"settings.nope"}),
            &mut store,
        )
        .unwrap();
        assert_eq!(response["error"]["code"], -32601);
        let response = dispatch(
            &json!({"jsonrpc":"2.0","id":5,"method":"settings.get","params":{"key":3}}),
            &mut store,
        )
        .unwrap();
        assert_eq!(response["error"]["code"], -32602);
    }

    #[test]
    fn settings_dispatch_rejects_reserved_keys_without_modifying_storage() {
        let mut store = Store::open(":memory:").unwrap();
        let runtime = LimitsHandle::new(&LimitsConfig::default()).unwrap();
        let limits = LimitsConfig {
            profile: LimitProfile::Low,
            custom: None,
        };
        let permissions = PermissionPolicy {
            file_write: ApprovalPolicy::AllowSession,
            command: ApprovalPolicy::Deny,
        };
        let response = dispatch_limits(
            &json!({
                "jsonrpc":"2.0",
                "id":1,
                "method":"limits.set",
                "params":{"profile":limits.profile}
            }),
            &mut store,
            &runtime,
        )
        .unwrap();
        assert_eq!(response["result"]["profile"], "low");
        store.save_permission_policy(&permissions).unwrap();
        let limits_before = store.get_setting(LIMITS_SETTING_KEY).unwrap().unwrap();
        let permissions_before = store.get_setting(PERMISSIONS_SETTING_KEY).unwrap().unwrap();

        for (id, key) in [(2, LIMITS_SETTING_KEY), (3, PERMISSIONS_SETTING_KEY)] {
            let set = dispatch(
                &json!({
                    "jsonrpc":"2.0",
                    "id":id,
                    "method":"settings.set",
                    "params":{"key":key,"value":{"tampered":true}}
                }),
                &mut store,
            )
            .unwrap();
            assert_eq!(set["error"]["code"], -32602, "set response: {set}");
            assert_eq!(set["error"]["message"], "Reserved setting key");

            let delete = dispatch(
                &json!({
                    "jsonrpc":"2.0",
                    "id":id + 10,
                    "method":"settings.delete",
                    "params":{"key":key}
                }),
                &mut store,
            )
            .unwrap();
            assert_eq!(delete["error"]["code"], -32602, "delete response: {delete}");
            assert_eq!(delete["error"]["message"], "Reserved setting key");

            let set_notification = json!({
                "jsonrpc":"2.0",
                "method":"settings.set",
                "params":{"key":key,"value":{"tampered":true}}
            });
            assert_eq!(dispatch(&set_notification, &mut store), None);
            let delete_notification = json!({
                "jsonrpc":"2.0",
                "method":"settings.delete",
                "params":{"key":key}
            });
            assert_eq!(dispatch(&delete_notification, &mut store), None);
        }

        assert_eq!(
            store.get_setting(LIMITS_SETTING_KEY).unwrap().unwrap(),
            limits_before
        );
        assert_eq!(
            store.get_setting(PERMISSIONS_SETTING_KEY).unwrap().unwrap(),
            permissions_before
        );
        assert_eq!(store.load_limits_config().unwrap(), limits);
        assert_eq!(store.load_permission_policy().unwrap(), permissions);
        assert_eq!(runtime.limits(), ResourceLimits::low());
    }

    #[test]
    fn notifications_execute_without_responses() {
        let mut store = Store::open(":memory:").unwrap();
        let request = json!({"jsonrpc":"2.0","method":"settings.set","params":{"key":"from_notification","value":42}});
        assert_eq!(dispatch(&request, &mut store), None);
        assert_eq!(
            store
                .get_setting("from_notification")
                .unwrap()
                .unwrap()
                .value,
            json!(42)
        );
        let unknown = json!({"jsonrpc":"2.0","method":"settings.unknown"});
        assert_eq!(dispatch(&unknown, &mut store), None);
    }

    #[test]
    fn malformed_requests_and_ids_use_invalid_request() {
        let mut store = Store::open(":memory:").unwrap();
        for request in [
            json!([]),
            json!({"jsonrpc":"1.0","id":1,"method":"settings.list"}),
            json!({"jsonrpc":"2.0","id":true,"method":"settings.list"}),
            json!({"jsonrpc":"2.0","id":{},"method":"settings.list"}),
            json!({"jsonrpc":"2.0","id":1,"method":"settings.list","extra":true}),
        ] {
            let response = dispatch(&request, &mut store).unwrap();
            assert_eq!(response["error"]["code"], -32600, "request: {request}");
        }
    }

    #[tokio::test]
    async fn provider_dispatch_validates_and_selects_models() {
        let provider = OllamaProvider::new(None).unwrap();
        let selected = dispatch_provider(
            &json!({"jsonrpc":"2.0","id":1,"method":"ollama.select_model","params":{"model":"qwen:latest"}}),
            &provider,
        )
        .await
        .unwrap();
        assert_eq!(selected["result"]["model"], "qwen:latest");
        assert_eq!(provider.selected_model().as_deref(), Some("qwen:latest"));

        let invalid = dispatch_provider(
            &json!({"jsonrpc":"2.0","id":2,"method":"ollama.select_model","params":{"model":""}}),
            &provider,
        )
        .await
        .unwrap();
        assert_eq!(invalid["error"]["code"], -32602);

        let malformed_chat = dispatch_provider(
            &json!({"jsonrpc":"2.0","id":3,"method":"ollama.chat","params":{"messages":[{"role":"tool","content":"bad"}]}}),
            &provider,
        )
        .await
        .unwrap();
        assert_eq!(malformed_chat["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn provider_notifications_return_no_response() {
        let provider = OllamaProvider::new(None).unwrap();
        assert_eq!(
            dispatch_provider(
                &json!({"jsonrpc":"2.0","method":"ollama.select_model","params":{"model":"qwen"}}),
                &provider,
            )
            .await,
            None
        );
        assert_eq!(provider.selected_model().as_deref(), Some("qwen"));
    }

    #[test]
    fn streaming_chat_request_validation_covers_messages_tools_and_notifications() {
        assert!(is_chat_method(&json!({"method":"ollama.chat"})));
        assert!(is_chat_method(&json!({"method":CHAT_STREAM_METHOD})));
        assert!(!is_chat_method(&json!({"method":"ollama.models"})));

        let valid = json!({
            "jsonrpc":"2.0","id":7,"method":CHAT_STREAM_METHOD,
            "params":{"messages":[{"role":"user","content":"hi"}]}
        });
        let parsed = parse_chat_stream_request(&valid).unwrap().unwrap();
        assert_eq!(parsed.id, json!(7));
        assert_eq!(parsed.messages, vec![ChatMessage::user("hi")]);
        assert!(parsed.tools.is_empty());

        let with_tools = json!({
            "jsonrpc":"2.0","id":"stream-1","method":CHAT_STREAM_METHOD,
            "params":{
                "messages":[{"role":"user","content":"inspect"}],
                "tools":[{
                    "name":"filesystem.read",
                    "description":"Read a file.",
                    "parameters":{"type":"object"}
                }]
            }
        });
        let parsed = parse_chat_stream_request(&with_tools).unwrap().unwrap();
        assert_eq!(parsed.id, json!("stream-1"));
        assert_eq!(
            parsed.tools,
            vec![ToolDefinition::new(
                "filesystem.read",
                "Read a file.",
                json!({"type":"object"})
            )]
        );

        assert_eq!(
            parse_chat_stream_request(&json!({
                "jsonrpc":"2.0","method":CHAT_STREAM_METHOD,
                "params":{"messages":[{"role":"user","content":"hi"}]}
            }))
            .unwrap(),
            None
        );

        for (request, code, message) in [
            (
                json!({"jsonrpc":"2.0","id":1,"method":CHAT_STREAM_METHOD,"params":{}}),
                -32602,
                "Invalid params",
            ),
            (
                json!({"jsonrpc":"2.0","id":2,"method":CHAT_STREAM_METHOD,"params":{"messages":[]}}),
                -32602,
                "At least one chat message is required",
            ),
            (
                json!({"jsonrpc":"2.0","id":3,"method":CHAT_STREAM_METHOD,"params":{"messages":[{"role":"tool","content":"bad"}]}}),
                -32602,
                "Invalid chat messages",
            ),
            (
                json!({"jsonrpc":"2.0","id":4,"method":CHAT_STREAM_METHOD,"params":{"messages":[{"role":"user","content":"hi"}],"tools":"bad"}}),
                -32602,
                "Invalid tool definitions",
            ),
            (
                json!({"jsonrpc":"2.0","id":5,"method":CHAT_STREAM_METHOD,"params":{"messages":[{"role":"user","content":"hi"}],"extra":true}}),
                -32602,
                "Invalid params",
            ),
            (
                json!({"jsonrpc":"2.0","id":6,"method":"ollama.models","params":{}}),
                -32601,
                "Method not found",
            ),
        ] {
            let error = parse_chat_stream_request(&request).unwrap_err();
            assert_eq!(error["error"]["code"], code, "response: {error}");
            assert_eq!(error["error"]["message"], message, "response: {error}");
        }
        let malformed = parse_chat_stream_request(&json!([])).unwrap_err();
        assert_eq!(malformed["error"]["code"], -32600);
    }

    #[test]
    fn streaming_notifications_and_provider_errors_use_the_stable_wire_shape() {
        assert_eq!(
            chat_stream_delta_notification(&json!(3), "Hello"),
            json!({
                "jsonrpc":"2.0",
                "method":CHAT_STREAM_DELTA_METHOD,
                "params":{"request_id":3,"content":"Hello"}
            })
        );
        let call = ToolCall::new("filesystem.read", json!({"path":"a"})).with_id("call-1");
        assert_eq!(
            chat_stream_tool_calls_notification(&json!("r"), std::slice::from_ref(&call)),
            json!({
                "jsonrpc":"2.0",
                "method":CHAT_STREAM_TOOL_CALLS_METHOD,
                "params":{
                    "request_id":"r",
                    "tool_calls":[{"id":"call-1","name":"filesystem.read","arguments":{"path":"a"}}]
                }
            })
        );

        let error = provider_error_response(json!(9), ProviderError::InvalidResponse);
        assert_eq!(error["id"], 9);
        assert_eq!(error["error"]["code"], -32004);
        assert_eq!(error["error"]["message"], "Ollama returned invalid data");
        let error = provider_error_response(json!(10), ProviderError::Timeout);
        assert_eq!(error["error"]["code"], -32002);
    }

    #[test]
    fn streaming_notification_parser_accepts_deltas_tool_calls_and_rejects_malformed_frames() {
        let request_id = json!(7);
        assert_eq!(
            parse_chat_stream_notification(
                &json!({
                    "jsonrpc":"2.0","method":CHAT_STREAM_DELTA_METHOD,
                    "params":{"request_id":7,"content":"Hel"}
                }),
                &request_id
            )
            .unwrap(),
            Some(ChatStreamNotification::Delta("Hel".into()))
        );
        let call = ToolCall::new("filesystem.read", json!({"path":"a"})).with_id("call-1");
        assert_eq!(
            parse_chat_stream_notification(
                &json!({
                    "jsonrpc":"2.0","method":CHAT_STREAM_TOOL_CALLS_METHOD,
                    "params":{"request_id":7,"tool_calls":[call.clone()]}
                }),
                &request_id
            )
            .unwrap(),
            Some(ChatStreamNotification::ToolCalls(vec![call]))
        );
        let final_response = json!({"jsonrpc":"2.0","id":7,"result":{"done":true}});
        assert_eq!(
            parse_chat_stream_notification(&final_response, &request_id).unwrap(),
            None
        );

        for (frame, expected) in [
            (
                json!({"jsonrpc":"2.0","method":CHAT_STREAM_DELTA_METHOD,"params":{"request_id":8,"content":"x"}}),
                "does not match",
            ),
            (
                json!({"jsonrpc":"2.0","method":CHAT_STREAM_DELTA_METHOD,"params":{"request_id":7,"content":""}}),
                "empty delta",
            ),
            (
                json!({"jsonrpc":"2.0","method":CHAT_STREAM_DELTA_METHOD,"params":{"request_id":7,"content":3}}),
                "must be a string",
            ),
            (
                json!({"jsonrpc":"2.0","method":CHAT_STREAM_DELTA_METHOD,"params":{"request_id":7,"content":"x","extra":1}}),
                "unexpected fields",
            ),
            (
                json!({"jsonrpc":"2.0","id":7,"method":CHAT_STREAM_DELTA_METHOD,"params":{"request_id":7,"content":"x"}}),
                "unexpected fields",
            ),
            (
                json!({"jsonrpc":"1.0","method":CHAT_STREAM_DELTA_METHOD,"params":{"request_id":7,"content":"x"}}),
                "unexpected fields",
            ),
            (
                json!({"jsonrpc":"2.0","method":"ollama.chat.unknown","params":{"request_id":7}}),
                "unknown notification method",
            ),
            (
                json!({"jsonrpc":"2.0","method":CHAT_STREAM_TOOL_CALLS_METHOD,"params":{"request_id":7,"tool_calls":[]}}),
                "invalid tool calls",
            ),
            (
                json!({"jsonrpc":"2.0","method":CHAT_STREAM_TOOL_CALLS_METHOD,"params":{"request_id":7,"tool_calls":[{"name":"bad name","arguments":{}}]}}),
                "invalid tool calls",
            ),
            (
                json!({"jsonrpc":"2.0","method":CHAT_STREAM_TOOL_CALLS_METHOD,"params":{"request_id":7,"tool_calls":[{"name":"filesystem.read","arguments":[]}]}}),
                "invalid tool calls",
            ),
            (
                json!({"jsonrpc":"2.0","method":CHAT_STREAM_TOOL_CALLS_METHOD,"params":{"request_id":7,"tool_calls":[{"name":"filesystem.read","arguments":{}}],"extra":1}}),
                "unexpected fields",
            ),
            (json!("not-an-object"), "must be a JSON object"),
        ] {
            let error = parse_chat_stream_notification(&frame, &request_id).unwrap_err();
            assert!(
                error.contains(expected),
                "frame {frame}: unexpected error {error:?}"
            );
        }
    }
}

#[cfg(test)]
mod tool_dispatch_tests {
    use super::{dispatch_tools, is_tool_method};
    use manacode_tools::WorkspaceRegistry;
    use serde_json::{json, Value};
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("manacode-ipc-tools-{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn call(registry: &WorkspaceRegistry, id: u64, method: &str, params: Value) -> Value {
        dispatch_tools(
            &json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
            registry,
        )
        .unwrap()
    }

    #[test]
    fn workspace_tools_validate_arguments_and_preserve_rpc_contract() {
        let temp = TempDir::new();
        fs::write(temp.0.join("Cargo.toml"), "[package]\n").unwrap();
        fs::create_dir_all(temp.0.join("src")).unwrap();
        fs::write(temp.0.join("src/lib.rs"), "pub fn marker() {}\n").unwrap();
        let registry = WorkspaceRegistry::new();
        assert!(is_tool_method(&json!({"method":"filesystem.read"})));
        let registered = call(&registry, 1, "workspace.register", json!({"root":temp.0}));
        let workspace_id = registered["result"]["id"].as_str().unwrap();
        assert!(workspace_id.starts_with("workspace-"));
        assert_eq!(
            call(&registry, 2, "workspace.list", json!({}))["result"]["workspaces"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            call(
                &registry,
                3,
                "filesystem.read",
                json!({"workspace_id":workspace_id,"path":"src/lib.rs"})
            )["result"]["content"],
            "pub fn marker() {}\n"
        );
        assert_eq!(
            call(
                &registry,
                4,
                "project.detect",
                json!({"workspace_id":workspace_id})
            )["result"]["project_types"][0],
            "rust-cargo"
        );
        assert_eq!(
            call(
                &registry,
                5,
                "filesystem.read",
                json!({"workspace_id":"workspace-unknown","path":"src/lib.rs"})
            )["error"]["code"],
            -32010
        );
        assert_eq!(
            call(
                &registry,
                6,
                "filesystem.read",
                json!({"workspace_id":workspace_id,"path":"../outside"})
            )["error"]["code"],
            -32012
        );
        assert_eq!(
            call(
                &registry,
                7,
                "filesystem.read",
                json!({"workspace_id":workspace_id,"path":"src/lib.rs","extra":true})
            )["error"]["code"],
            -32602
        );
        assert_eq!(
            call(&registry, 8, "tools.list", json!({}))["result"]["tools"]
                .as_array()
                .unwrap()
                .len(),
            4
        );
    }

    #[test]
    fn mutating_and_command_tools_are_not_dispatched_without_approval() {
        let temp = TempDir::new();
        fs::create_dir_all(temp.0.join("src")).unwrap();
        fs::write(temp.0.join("src/lib.rs"), "unchanged\n").unwrap();
        let registry = WorkspaceRegistry::new();
        let registered = call(&registry, 1, "workspace.register", json!({"root":temp.0}));
        let workspace_id = registered["result"]["id"].as_str().unwrap();

        for (index, (method, params)) in [
            (
                "filesystem.write",
                json!({
                    "workspace_id":workspace_id,
                    "path":"src/lib.rs",
                    "content":"changed"
                }),
            ),
            (
                "filesystem.edit",
                json!({
                    "workspace_id":workspace_id,
                    "path":"src/lib.rs",
                    "old_text":"unchanged",
                    "new_text":"changed"
                }),
            ),
            (
                "filesystem.delete",
                json!({"workspace_id":workspace_id,"path":"src/lib.rs"}),
            ),
            (
                "command.run",
                json!({
                    "workspace_id":workspace_id,
                    "executable":"sh",
                    "args":["-c","touch executed"],
                    "cwd":"."
                }),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let response = call(&registry, 10 + index as u64, method, params);
            assert_eq!(
                response["error"]["code"], -32601,
                "{method} must not be reachable through the read-only IPC surface"
            );
            assert_eq!(
                fs::read_to_string(temp.0.join("src/lib.rs")).unwrap(),
                "unchanged\n"
            );
            assert!(!temp.0.join("executed").exists());
        }
    }

    #[test]
    fn tool_notifications_execute_without_responses() {
        let temp = TempDir::new();
        let registry = WorkspaceRegistry::new();
        let request = json!({
            "jsonrpc":"2.0",
            "method":"workspace.register",
            "params":{"root":temp.0}
        });
        assert_eq!(dispatch_tools(&request, &registry), None);
        assert_eq!(registry.list().unwrap().len(), 1);
        let notification = json!({
            "jsonrpc":"2.0",
            "method":"filesystem.list",
            "params":{"workspace_id":"workspace-1"}
        });
        assert_eq!(dispatch_tools(&notification, &registry), None);
    }

    #[test]
    fn workspace_tools_report_metadata_limits_and_sensitive_errors() {
        let temp = TempDir::new();
        fs::create_dir_all(temp.0.join("src")).unwrap();
        fs::write(temp.0.join("Cargo.toml"), "[package]\n").unwrap();
        fs::write(temp.0.join("src/lib.rs"), "pub fn marker() {}\n").unwrap();
        fs::write(temp.0.join(".env"), "API_TOKEN=not-for-display\n").unwrap();
        fs::write(
            temp.0.join("src/config.rs"),
            "const API_TOKEN: &str = \"not-for-display\";\n",
        )
        .unwrap();
        let registry = WorkspaceRegistry::new();
        let registered = call(&registry, 1, "workspace.register", json!({"root":temp.0}));
        let workspace_id = registered["result"]["id"].as_str().unwrap();
        assert_eq!(
            call(
                &registry,
                2,
                "workspace.register",
                json!({"root":"relative/path"})
            )["error"]["code"],
            -32011
        );
        let workspaces = call(&registry, 3, "workspace.list", json!({}));
        assert!(workspaces["result"]["workspaces"][0].get("root").is_none());

        let all = call(
            &registry,
            4,
            "filesystem.list",
            json!({"workspace_id":workspace_id,"max_entries":500}),
        );
        let total = all["result"]["entries"].as_array().unwrap().len();
        assert_eq!(total, 3);
        assert_eq!(all["result"]["metadata"]["complete"], true);
        assert_eq!(all["result"]["limit_reached"], false);
        let exact = call(
            &registry,
            5,
            "filesystem.list",
            json!({"workspace_id":workspace_id,"max_entries":total}),
        );
        assert_eq!(exact["result"]["metadata"]["complete"], true);
        assert_eq!(exact["result"]["limit_reached"], false);
        let limited = call(
            &registry,
            6,
            "filesystem.list",
            json!({"workspace_id":workspace_id,"max_entries":total - 1}),
        );
        assert_eq!(limited["result"]["metadata"]["complete"], false);
        assert_eq!(limited["result"]["metadata"]["result_limit_reached"], true);
        assert_eq!(limited["result"]["limit_reached"], true);

        let search = call(
            &registry,
            7,
            "filesystem.search",
            json!({"workspace_id":workspace_id,"query":"not-for-display"}),
        );
        assert!(search["result"]["matches"].as_array().unwrap().is_empty());
        assert!(
            search["result"]["metadata"]["skipped_entries"]
                .as_u64()
                .unwrap()
                >= 2
        );
        assert_eq!(search["result"]["metadata"]["complete"], false);
        assert_eq!(search["result"]["limit_reached"], false);

        for id in [8, 9] {
            let path = if id == 8 { ".env" } else { "src/config.rs" };
            let blocked = call(
                &registry,
                id,
                "filesystem.read",
                json!({"workspace_id":workspace_id,"path":path}),
            );
            assert_eq!(blocked["error"]["code"], -32017);
            assert_eq!(
                blocked["error"]["data"]["kind"],
                "sensitive_file_access_blocked"
            );
            assert!(!blocked.to_string().contains("not-for-display"));
        }
        assert_eq!(
            call(
                &registry,
                10,
                "filesystem.read",
                json!({"workspace_id":workspace_id,"path":"src/lib.rs"})
            )["result"]["content"],
            "pub fn marker() {}\n"
        );

        let detected = call(
            &registry,
            11,
            "project.detect",
            json!({"workspace_id":workspace_id}),
        );
        assert_eq!(detected["result"]["project_types"][0], "rust-cargo");
        assert_eq!(detected["result"]["metadata"]["complete"], true);

        let tools = call(&registry, 12, "tools.list", json!({}));
        let names: Vec<&str> = tools["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "filesystem.list",
                "filesystem.read",
                "filesystem.search",
                "project.detect"
            ]
        );
    }
}
