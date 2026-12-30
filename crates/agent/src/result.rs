//! Bounded provider-neutral tool result construction.

use manacode_tools::ToolError;
use serde_json::{json, Value};

use crate::dispatcher::DispatchError;

/// Converts tool outcomes into bounded JSON text suitable for a tool-result
/// chat message. Raw output is never logged here.
#[derive(Debug, Clone, Copy)]
pub struct ResultProcessor {
    max_bytes: usize,
}

impl ResultProcessor {
    /// Creates a processor enforcing a byte bound for one result message.
    #[must_use]
    pub fn new(max_bytes: usize) -> Self {
        Self { max_bytes }
    }

    /// Builds a successful result, truncating oversized payloads fail-closed to
    /// a bounded JSON preview.
    #[must_use]
    pub fn success(&self, tool: &str, payload: Value) -> String {
        let value = json!({"ok": true, "tool": tool, "result": payload});
        if let Ok(encoded) = serde_json::to_string(&value) {
            if encoded.len() <= self.max_bytes {
                return encoded;
            }
        }
        let preview = serde_json::to_string(&payload).unwrap_or_default();
        bounded_preview(true, tool, "result", &preview, self.max_bytes)
    }

    /// Builds a safe worker/tool failure result.
    #[must_use]
    pub fn failure(&self, tool: &str, error: &DispatchError) -> String {
        let (code, message) = dispatch_error_info(error);
        self.error(tool, code, message)
    }

    /// Builds a safe policy/approval denial result.
    #[must_use]
    pub fn denied(&self, tool: &str, reason: &str) -> String {
        self.error(tool, "permission_denied", reason)
    }

    /// Builds a safe invalid-call rejection result.
    #[must_use]
    pub fn invalid(&self, tool: &str, message: &str) -> String {
        self.error(tool, "invalid_tool_call", message)
    }

    /// Builds a safe error result with a stable code and bounded message.
    #[must_use]
    pub fn error(&self, tool: &str, code: &str, message: &str) -> String {
        let value = json!({
            "ok": false,
            "tool": tool,
            "error": code,
            "message": message
        });
        if let Ok(encoded) = serde_json::to_string(&value) {
            if encoded.len() <= self.max_bytes {
                return encoded;
            }
        }
        let minimal = json!({"ok": false, "tool": tool, "error": code, "truncated": true});
        match serde_json::to_string(&minimal) {
            Ok(encoded) if encoded.len() <= self.max_bytes => encoded,
            _ => "{}".to_owned(),
        }
    }

    /// Re-bounds already serialized result content when a tighter context
    /// budget is required.
    #[must_use]
    pub fn shrink(&self, tool: &str, content: &str) -> String {
        if content.len() <= self.max_bytes {
            return content.to_owned();
        }
        let parsed = serde_json::from_str::<Value>(content).ok();
        let ok = parsed
            .as_ref()
            .and_then(|value| value.get("ok"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let preview_source = parsed
            .as_ref()
            .and_then(|value| value.get("result").or_else(|| value.get("message")))
            .map(|value| match value {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            })
            .unwrap_or_else(|| content.to_owned());
        bounded_preview(ok, tool, "preview", &preview_source, self.max_bytes)
    }
}

fn bounded_preview(ok: bool, tool: &str, field: &str, source: &str, max_bytes: usize) -> String {
    let build = |prefix: &str| {
        let mut object = serde_json::Map::new();
        object.insert("ok".to_owned(), Value::Bool(ok));
        object.insert("tool".to_owned(), Value::String(tool.to_owned()));
        object.insert("truncated".to_owned(), Value::Bool(true));
        object.insert(field.to_owned(), Value::String(prefix.to_owned()));
        Value::Object(object)
    };
    let mut low = 0usize;
    let mut high = source.len();
    let mut best = String::from("{}");
    while low <= high {
        let middle = low + (high - low) / 2;
        let prefix = truncate_utf8(source, middle);
        let encoded = serde_json::to_string(&build(prefix)).unwrap_or_default();
        if encoded.len() <= max_bytes {
            best = encoded;
            low = middle.saturating_add(1);
        } else if middle == 0 {
            break;
        } else {
            high = middle.saturating_sub(1);
        }
    }
    best
}

fn truncate_utf8(value: &str, maximum_bytes: usize) -> &str {
    let mut end = maximum_bytes.min(value.len());
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

fn dispatch_error_info(error: &DispatchError) -> (&'static str, &'static str) {
    match error {
        DispatchError::Cancelled => ("cancelled", "Tool call was cancelled."),
        DispatchError::Serialization => ("tool_result_error", "Tool result could not be encoded."),
        DispatchError::Tool(error) => match error {
            ToolError::InvalidWorkspace => ("invalid_workspace", "Invalid workspace identifier."),
            ToolError::InvalidWorkspaceRoot => (
                "invalid_workspace",
                "Workspace root is unavailable or invalid.",
            ),
            ToolError::InvalidPath => ("invalid_path", "Path must be relative to the workspace."),
            ToolError::NotFound => ("not_found", "Workspace path was not found."),
            ToolError::NotFile => ("not_file", "Workspace path is not a regular file."),
            ToolError::TooLarge { .. } => ("too_large", "File exceeds the configured byte limit."),
            ToolError::Binary => ("binary", "File is binary or not valid UTF-8."),
            ToolError::Sensitive => (
                "sensitive_file_access_blocked",
                "Access blocked because the path or content may contain secrets.",
            ),
            ToolError::HardLink => ("hard_link", "Hard-linked files cannot be modified."),
            ToolError::NoMatch => ("no_match", "Edit target text was not found."),
            ToolError::AmbiguousMatch => (
                "ambiguous_match",
                "Edit target text matched more than once.",
            ),
            ToolError::InvalidArguments => ("invalid_arguments", "Invalid tool arguments."),
            ToolError::InvalidCommand => ("invalid_command", "Invalid or disallowed command."),
            ToolError::CommandSpawn => ("command_spawn", "Command could not be started."),
            ToolError::Io => ("io_error", "Filesystem operation failed."),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::ResultProcessor;
    use crate::dispatcher::DispatchError;
    use manacode_tools::ToolError;
    use serde_json::{json, Value};

    #[test]
    fn success_payload_is_bounded_and_truncation_stays_valid_json() {
        let processor = ResultProcessor::new(256);
        let payload = json!({"content": "secret-ish-content ".repeat(200)});
        let result = processor.success("filesystem.read", payload);
        assert!(result.len() <= 256);
        let parsed: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["truncated"], true);
        assert!(parsed["result"].as_str().unwrap().len() < 256);
    }

    #[test]
    fn errors_never_include_raw_tool_output_and_respect_bounds() {
        let processor = ResultProcessor::new(128);
        let failure = processor.failure(
            "filesystem.read",
            &DispatchError::Tool(ToolError::Sensitive),
        );
        assert!(failure.len() <= 128);
        let parsed: Value = serde_json::from_str(&failure).unwrap();
        assert_eq!(parsed["error"], "sensitive_file_access_blocked");
        assert!(!failure.contains("password"));
        let denied = processor.denied("command.run", "Local approval denied.");
        assert!(denied.len() <= 128);
        let parsed: Value = serde_json::from_str(&denied).unwrap();
        assert_eq!(parsed["error"], "permission_denied");
    }

    #[test]
    fn shrink_rebounds_serialized_content() {
        let processor = ResultProcessor::new(80);
        let original =
            json!({"ok": true, "tool": "filesystem.read", "result": "x".repeat(1000)}).to_string();
        let shrunk = processor.shrink("filesystem.read", &original);
        assert!(shrunk.len() <= 80);
        let parsed: Value = serde_json::from_str(&shrunk).unwrap();
        assert_eq!(parsed["truncated"], true);
    }
}
