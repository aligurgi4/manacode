//! Provider-neutral chat and tool-calling models.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Maximum number of tool definitions accepted in one provider request.
pub(crate) const MAX_TOOL_DEFINITIONS: usize = 64;
/// Maximum number of tool calls accepted from one model response.
pub(crate) const MAX_TOOL_CALLS_PER_RESPONSE: usize = 64;
/// Maximum byte length of a tool name.
const MAX_TOOL_NAME_BYTES: usize = 128;
/// Maximum byte length of a tool description.
const MAX_TOOL_DESCRIPTION_BYTES: usize = 4096;
/// Maximum serialized byte length of a tool parameter schema.
const MAX_TOOL_SCHEMA_BYTES: usize = 64 * 1024;
/// Maximum serialized byte length of one tool call's arguments.
const MAX_TOOL_ARGUMENT_BYTES: usize = 1024 * 1024;
/// Maximum byte length of an opaque provider tool-call identifier.
const MAX_TOOL_CALL_ID_BYTES: usize = 128;

/// Local-only daemon namespaces that must never be exposed as model tools.
const RESERVED_LOCAL_TOOL_NAMESPACES: [&str; 11] = [
    "settings",
    "limits",
    "permissions",
    "permission",
    "approvals",
    "approval",
    "audit",
    "agent",
    "workspace",
    "ollama",
    "tools",
];

/// Role attached to a provider-neutral chat message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatRole {
    /// System instruction.
    System,
    /// User input.
    User,
    /// Assistant response, optionally containing tool calls.
    Assistant,
    /// Result returned for a previously requested tool call.
    Tool,
}

/// Provider-neutral tool definition advertised to a model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDefinition {
    /// Stable tool name.
    pub name: String,
    /// Human-readable purpose of the tool.
    pub description: String,
    /// JSON Schema object describing accepted arguments.
    pub parameters: Value,
}

impl ToolDefinition {
    /// Creates a tool definition from its provider-neutral fields.
    #[must_use]
    pub fn new(name: impl Into<String>, description: impl Into<String>, parameters: Value) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            parameters,
        }
    }

    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        validate_tool_name(&self.name)?;
        if is_reserved_local_tool_name(&self.name) {
            return Err("local-only daemon operations cannot be exposed as model tools");
        }
        if self.description.len() > MAX_TOOL_DESCRIPTION_BYTES {
            return Err("tool description exceeds the size bound");
        }
        if !self.parameters.is_object() {
            return Err("tool parameters must be a JSON Schema object");
        }
        let schema_size = serde_json::to_vec(&self.parameters)
            .map_err(|_| "tool parameters are not valid JSON")?
            .len();
        if schema_size > MAX_TOOL_SCHEMA_BYTES {
            return Err("tool parameter schema exceeds the size bound");
        }
        Ok(())
    }
}

/// One provider-neutral tool invocation requested by a model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    /// Optional provider-assigned call identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Name of the tool requested by the model.
    pub name: String,
    /// Arguments object decoded from the provider response.
    pub arguments: Value,
}

impl ToolCall {
    /// Creates a tool call without a provider-assigned identifier.
    #[must_use]
    pub fn new(name: impl Into<String>, arguments: Value) -> Self {
        Self {
            id: None,
            name: name.into(),
            arguments,
        }
    }

    /// Attaches an opaque provider call identifier.
    #[must_use]
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        validate_tool_name(&self.name)?;
        if let Some(id) = &self.id {
            validate_tool_call_id(id)?;
        }
        validate_tool_arguments(&self.arguments)
    }
}

/// Validates a non-empty list of chat messages for provider requests.
///
/// # Errors
///
/// Returns a static description when any message has inconsistent role,
/// content, tool-call, or tool-result metadata.
pub fn validate_chat_messages(messages: &[ChatMessage]) -> Result<(), &'static str> {
    if messages.is_empty() {
        return Err("at least one chat message is required");
    }
    for message in messages {
        message.validate()?;
    }
    Ok(())
}

/// Validates a list of model-requested tool calls against structural and
/// count bounds.
///
/// # Errors
///
/// Returns a static description when the list exceeds the per-response limit
/// or any call has an invalid name, identifier, or argument object.
pub fn validate_tool_calls(tool_calls: &[ToolCall]) -> Result<(), &'static str> {
    if tool_calls.len() > MAX_TOOL_CALLS_PER_RESPONSE {
        return Err("too many tool calls in one response");
    }
    for call in tool_calls {
        call.validate()?;
    }
    Ok(())
}

/// Text message exchanged with a provider.
///
/// Plain messages serialize without tool fields, preserving compatibility with
/// existing chat payloads. Tool calls are attached to assistant messages and
/// tool results use [`ChatRole::Tool`] with a `tool_name`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    /// Message speaker.
    pub role: ChatRole,
    /// Text content, empty when an assistant response contains only tool calls.
    pub content: String,
    /// Tool calls requested by an assistant message.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    /// Provider-neutral identifier correlating a tool result to a call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Name of the tool for a tool-result message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
}

impl ChatMessage {
    /// Creates a plain message with no tool metadata.
    fn plain(role: ChatRole, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
        }
    }

    /// Creates a system instruction message.
    #[must_use]
    pub fn system(content: impl Into<String>) -> Self {
        Self::plain(ChatRole::System, content)
    }

    /// Creates a user message.
    #[must_use]
    pub fn user(content: impl Into<String>) -> Self {
        Self::plain(ChatRole::User, content)
    }

    /// Creates a plain assistant message.
    #[must_use]
    pub fn assistant(content: impl Into<String>) -> Self {
        Self::plain(ChatRole::Assistant, content)
    }

    /// Creates an assistant message carrying model-requested tool calls.
    #[must_use]
    pub fn assistant_with_tools(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            role: ChatRole::Assistant,
            content: content.into(),
            tool_calls,
            tool_call_id: None,
            tool_name: None,
        }
    }

    /// Creates a tool-result message identified by the tool name.
    #[must_use]
    pub fn tool_result(tool_name: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::Tool,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: Some(tool_name.into()),
        }
    }

    /// Creates a tool-result message with both call identifier and tool name.
    #[must_use]
    pub fn tool_result_for_call(
        tool_call_id: impl Into<String>,
        tool_name: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            role: ChatRole::Tool,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.into()),
            tool_name: Some(tool_name.into()),
        }
    }

    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        match self.role {
            ChatRole::System | ChatRole::User => {
                if !self.tool_calls.is_empty()
                    || self.tool_call_id.is_some()
                    || self.tool_name.is_some()
                {
                    return Err("only assistant and tool messages may carry tool metadata");
                }
            }
            ChatRole::Assistant => {
                if self.tool_call_id.is_some() || self.tool_name.is_some() {
                    return Err("assistant messages cannot be tool results");
                }
                for call in &self.tool_calls {
                    call.validate()?;
                }
            }
            ChatRole::Tool => {
                if !self.tool_calls.is_empty() {
                    return Err("tool-result messages cannot contain tool calls");
                }
                let tool_name = self
                    .tool_name
                    .as_deref()
                    .ok_or("tool-result messages require tool_name")?;
                validate_tool_name(tool_name)?;
                if let Some(tool_call_id) = &self.tool_call_id {
                    validate_tool_call_id(tool_call_id)?;
                }
            }
        }
        Ok(())
    }
}

/// Complete assistant reply returned by a tool-capable provider request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatResponse {
    /// Assistant text content; may be empty when only tool calls are returned.
    pub content: String,
    /// Tool calls requested by the assistant.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
}

/// Incremental event emitted while a provider streams a chat response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatStreamEvent {
    /// Assistant text emitted as it becomes available.
    Delta(String),
    /// Tool calls requested by the model, emitted once their arguments are
    /// complete and validated.
    ToolCalls(Vec<ToolCall>),
}

/// Validates model-visible tool definitions for structural, size, duplicate,
/// and local-only namespace constraints.
///
/// # Errors
///
/// Returns a static description when the list exceeds its bound or any tool
/// definition is invalid.
pub fn validate_tool_definitions(tools: &[ToolDefinition]) -> Result<(), &'static str> {
    if tools.len() > MAX_TOOL_DEFINITIONS {
        return Err("too many tool definitions");
    }
    for (index, tool) in tools.iter().enumerate() {
        tool.validate()?;
        if tools[..index].iter().any(|other| other.name == tool.name) {
            return Err("duplicate tool definition name");
        }
    }
    Ok(())
}

pub(crate) fn normalize_tool_arguments(arguments: Value) -> Result<Value, &'static str> {
    let arguments = match arguments {
        Value::Object(_) => arguments,
        Value::String(raw) => {
            if raw.len() > MAX_TOOL_ARGUMENT_BYTES {
                return Err("tool call arguments exceed the size bound");
            }
            serde_json::from_str::<Value>(&raw)
                .map_err(|_| "tool call arguments must contain valid JSON")?
        }
        _ => return Err("tool call arguments must be a JSON object"),
    };
    validate_tool_arguments(&arguments)?;
    Ok(arguments)
}

fn validate_tool_arguments(arguments: &Value) -> Result<(), &'static str> {
    if !arguments.is_object() {
        return Err("tool call arguments must be a JSON object");
    }
    let arguments_size = serde_json::to_vec(arguments)
        .map_err(|_| "tool call arguments are not valid JSON")?
        .len();
    if arguments_size > MAX_TOOL_ARGUMENT_BYTES {
        return Err("tool call arguments exceed the size bound");
    }
    Ok(())
}

pub(crate) fn validate_tool_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() || name.len() > MAX_TOOL_NAME_BYTES {
        return Err("tool name must be 1..=128 bytes");
    }
    if !name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        return Err("tool name contains unsupported characters");
    }
    Ok(())
}

fn validate_tool_call_id(id: &str) -> Result<(), &'static str> {
    if id.is_empty() || id.len() > MAX_TOOL_CALL_ID_BYTES {
        return Err("tool call id must be 1..=128 bytes");
    }
    if !id.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err("tool call id contains unsupported characters");
    }
    Ok(())
}

fn is_reserved_local_tool_name(name: &str) -> bool {
    RESERVED_LOCAL_TOOL_NAMESPACES.iter().any(|namespace| {
        name == *namespace
            || name
                .strip_prefix(namespace)
                .is_some_and(|suffix| suffix.starts_with('.'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn plain_messages_keep_legacy_wire_shape_and_decode_new_fields_by_default() {
        let message = ChatMessage::user("hello");
        let encoded = serde_json::to_value(&message).unwrap();
        assert_eq!(encoded, json!({"role":"user","content":"hello"}));
        let decoded: ChatMessage =
            serde_json::from_value(json!({"role":"user","content":"hello"})).unwrap();
        assert_eq!(decoded, message);

        let tool_call =
            ToolCall::new("filesystem.read", json!({"path":"src/lib.rs"})).with_id("call-1");
        let assistant = ChatMessage::assistant_with_tools("", vec![tool_call.clone()]);
        assert_eq!(
            serde_json::from_value::<ChatMessage>(serde_json::to_value(&assistant).unwrap())
                .unwrap(),
            assistant
        );
        let result = ChatMessage::tool_result_for_call("call-1", "filesystem.read", "contents");
        assert_eq!(
            serde_json::from_value::<ChatMessage>(serde_json::to_value(&result).unwrap()).unwrap(),
            result
        );
    }

    #[test]
    fn tool_definitions_reject_invalid_and_local_only_names_and_bounds() {
        let valid = ToolDefinition::new(
            "filesystem.read",
            "Read a file.",
            json!({"type":"object","properties":{"path":{"type":"string"}}}),
        );
        assert_eq!(valid.validate(), Ok(()));
        validate_tool_definitions(std::slice::from_ref(&valid)).unwrap();
        assert_eq!(
            validate_tool_definitions(&[valid.clone(), valid.clone()]),
            Err("duplicate tool definition name")
        );

        for (name, expected) in [
            ("", "tool name must be 1..=128 bytes"),
            ("bad name", "tool name contains unsupported characters"),
            (
                "settings.set",
                "local-only daemon operations cannot be exposed as model tools",
            ),
            (
                "limits.set",
                "local-only daemon operations cannot be exposed as model tools",
            ),
            (
                "permissions.set",
                "local-only daemon operations cannot be exposed as model tools",
            ),
            (
                "approval.respond",
                "local-only daemon operations cannot be exposed as model tools",
            ),
            (
                "workspace.register",
                "local-only daemon operations cannot be exposed as model tools",
            ),
            (
                "agent.start",
                "local-only daemon operations cannot be exposed as model tools",
            ),
            (
                "audit.list",
                "local-only daemon operations cannot be exposed as model tools",
            ),
            (
                "tools.list",
                "local-only daemon operations cannot be exposed as model tools",
            ),
            (
                "ollama.chat",
                "local-only daemon operations cannot be exposed as model tools",
            ),
        ] {
            let tool = ToolDefinition::new(name, "description", json!({"type":"object"}));
            assert_eq!(tool.validate(), Err(expected), "tool name {name}");
        }
        assert!(ToolDefinition::new(
            "filesystem.read",
            "x".repeat(MAX_TOOL_DESCRIPTION_BYTES + 1),
            json!({"type":"object"})
        )
        .validate()
        .is_err());
        assert!(
            ToolDefinition::new("filesystem.read", "description", json!([]))
                .validate()
                .is_err()
        );
    }

    #[test]
    fn tool_calls_normalize_object_or_json_string_arguments_and_reject_malformed_shapes() {
        assert_eq!(
            normalize_tool_arguments(json!({"path":"src/lib.rs"})).unwrap(),
            json!({"path":"src/lib.rs"})
        );
        assert_eq!(
            normalize_tool_arguments(json!("{\"path\":\"src/lib.rs\"}")).unwrap(),
            json!({"path":"src/lib.rs"})
        );
        for invalid in [
            json!("not-json"),
            json!("[]"),
            json!([]),
            json!("null"),
            json!(42),
            Value::Null,
        ] {
            assert!(
                normalize_tool_arguments(invalid.clone()).is_err(),
                "{invalid}"
            );
        }
        assert!(ToolCall::new("bad name", json!({})).validate().is_err());
        assert!(ToolCall::new("filesystem.read", json!([]))
            .validate()
            .is_err());
        assert!(ToolCall::new("filesystem.read", json!({}))
            .with_id("")
            .validate()
            .is_err());
    }

    #[test]
    fn message_validation_rejects_inconsistent_tool_metadata() {
        let mut message = ChatMessage::user("hello");
        message.tool_name = Some("filesystem.read".into());
        assert!(message.validate().is_err());

        let mut message = ChatMessage::assistant("hello");
        message.tool_call_id = Some("call-1".into());
        assert!(message.validate().is_err());

        let mut message = ChatMessage::tool_result("filesystem.read", "contents");
        message.tool_calls = vec![ToolCall::new("filesystem.read", json!({}))];
        assert!(message.validate().is_err());

        let message = ChatMessage {
            role: ChatRole::Tool,
            content: "contents".into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
        };
        assert!(message.validate().is_err());

        let message = ChatMessage {
            role: ChatRole::Tool,
            content: "contents".into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: Some("bad name".into()),
        };
        assert!(message.validate().is_err());
    }
}
