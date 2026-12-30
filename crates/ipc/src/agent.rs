//! Agent runtime and local control-plane IPC protocol helpers.
//!
//! These methods are deliberately separate from the model-visible tool surface:
//! `agent.run` is a local streaming session endpoint, while approval,
//! permission-policy, and audit methods are local-only administrative APIs.

use manacode_agent::{
    AgentError, AgentRunOutcome, AgentRunRequest, ApprovalDecision, PermissionManager,
};
pub use manacode_agent::{AgentEvent, ApprovalPrompt, ToolCategory};
use manacode_core::{AuditEvent, AuditEventInput, PermissionPolicy, MAX_AUDIT_LIST_LIMIT};
use manacode_store::Store;
use serde_json::{json, Map, Value};

use crate::{error_response, JSONRPC_VERSION};

/// JSON-RPC method that starts one streaming agent session.
pub const AGENT_RUN_METHOD: &str = "agent.run";
/// Notification method carrying one ordered agent session event.
pub const AGENT_EVENT_METHOD: &str = "agent.event";
/// Local-only method that resolves one single-use approval prompt.
pub const APPROVAL_RESPOND_METHOD: &str = "approval.respond";
/// Local-only method that reads the persisted permission policy.
pub const PERMISSIONS_GET_METHOD: &str = "permissions.get";
/// Local-only method that updates and audits the permission policy.
pub const PERMISSIONS_SET_METHOD: &str = "permissions.set";
/// Local-only method that lists bounded persistent audit events.
pub const AUDIT_LIST_METHOD: &str = "audit.list";
/// Default maximum number of audit events returned when `limit` is omitted.
pub const DEFAULT_AUDIT_LIST_LIMIT: usize = 100;

/// Maximum byte length accepted for an agent prompt (matches the runtime).
const MAX_AGENT_PROMPT_BYTES: usize = 1024 * 1024;
/// Maximum byte length accepted for a workspace identifier.
const MAX_WORKSPACE_ID_BYTES: usize = 128;
/// Maximum byte length accepted for an approval identifier.
const MAX_APPROVAL_ID_BYTES: usize = 512;
/// Maximum byte length accepted for a frozen request binding hash.
const MAX_REQUEST_HASH_BYTES: usize = 512;

/// Validated `agent.run` parameters with the JSON-RPC request id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRunParams {
    /// JSON-RPC request id used to correlate stream notifications.
    pub id: Value,
    /// Optional caller-selected session identifier.
    pub session_id: Option<String>,
    /// Server-verified workspace identifier from the local client.
    pub workspace_id: String,
    /// User prompt for this session.
    pub prompt: String,
}

impl AgentRunParams {
    /// Converts validated IPC parameters into a runtime request, injecting the
    /// server-owned local connection identity as the approval owner.
    #[must_use]
    pub fn into_run_request(self, owner_id: u64) -> AgentRunRequest {
        match self.session_id {
            Some(session_id) => AgentRunRequest::with_session_id(
                session_id,
                self.workspace_id,
                self.prompt,
                owner_id,
            ),
            None => AgentRunRequest::new(self.workspace_id, self.prompt, owner_id),
        }
    }
}

/// Returns whether a request names the streaming agent run method.
pub fn is_agent_run_method(request: &Value) -> bool {
    request.get("method").and_then(Value::as_str) == Some(AGENT_RUN_METHOD)
}

/// Returns whether a request names a local-only agent control method.
pub fn is_agent_control_method(request: &Value) -> bool {
    request
        .get("method")
        .and_then(Value::as_str)
        .is_some_and(|method| {
            matches!(
                method,
                APPROVAL_RESPOND_METHOD
                    | PERMISSIONS_GET_METHOD
                    | PERMISSIONS_SET_METHOD
                    | AUDIT_LIST_METHOD
            )
        })
}

/// Returns whether a request names any Phase 4 agent or local control method.
pub fn is_agent_method(request: &Value) -> bool {
    is_agent_run_method(request)
        || is_agent_control_method(request)
        || request.get("method").and_then(Value::as_str) == Some(AGENT_EVENT_METHOD)
}

/// Validates one `agent.run` JSON-RPC request.
///
/// Maximized submission fields are fixed: only `workspace_id`, `prompt`, and
/// optional `session_id` are accepted. The model or local client cannot submit
/// `owner_id`, policy, approval, or audit fields through this endpoint.
/// Notifications without an id are ignored because stream frames cannot be
/// correlated without a request id.
///
/// # Errors
///
/// Returns a complete JSON-RPC error response when the envelope or parameters
/// are malformed.
pub fn parse_agent_run_request(request: &Value) -> Result<Option<AgentRunParams>, Value> {
    let prelude = parse_prelude(request)?;
    let Some(id) = prelude.id else {
        return Ok(None);
    };
    if prelude.method != AGENT_RUN_METHOD {
        return Err(error_response(id, -32601, "Method not found"));
    }
    let (session_id, workspace_id, prompt) = match parse_agent_run_params(&prelude.params) {
        Ok(values) => values,
        Err(message) => return Err(error_response(id, -32602, message)),
    };
    Ok(Some(AgentRunParams {
        id,
        session_id,
        workspace_id,
        prompt,
    }))
}

/// Builds one `agent.event` notification correlated to a streaming request.
#[must_use]
pub fn agent_event_notification(request_id: &Value, event: &AgentEvent) -> Value {
    json!({
        "jsonrpc": JSONRPC_VERSION,
        "method": AGENT_EVENT_METHOD,
        "params": {"request_id": request_id, "event": event}
    })
}

/// Builds the successful terminal response for an `agent.run` stream.
#[must_use]
pub fn agent_stream_done_response(id: Value, outcome: &AgentRunOutcome) -> Value {
    json!({
        "jsonrpc": JSONRPC_VERSION,
        "id": id,
        "result": {
            "done": true,
            "session_id": outcome.session_id,
            "steps": outcome.steps,
            "state": outcome.state.as_str()
        }
    })
}

/// Builds a JSON-RPC error response for an agent runtime failure using a
/// stable code, safe message, and machine-readable `data.kind`.
#[must_use]
pub fn agent_error_response(id: Value, error: &AgentError) -> Value {
    let failure = agent_rpc_error(error);
    failure.into_response(id)
}

/// Parses one `agent.event` notification frame against the originating request.
///
/// Returns `Ok(None)` when the frame is not a notification, allowing the caller
/// to validate it as the final JSON-RPC response. Received event objects are
/// round-trip checked so unexpected fields are rejected.
///
/// # Errors
///
/// Returns a human-readable protocol error for malformed, mismatched, or
/// non-canonical event frames.
pub fn parse_agent_event_notification(
    frame: &Value,
    expected_request_id: &Value,
) -> Result<Option<AgentEvent>, String> {
    let Some(object) = frame.as_object() else {
        return Err("daemon event frame must be a JSON object".to_owned());
    };
    if !object.contains_key("method") {
        return Ok(None);
    }
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "jsonrpc" | "method" | "params"))
        || object.get("jsonrpc").and_then(Value::as_str) != Some(JSONRPC_VERSION)
    {
        return Err("daemon event notification has unexpected fields".to_owned());
    }
    if object.get("method").and_then(Value::as_str) != Some(AGENT_EVENT_METHOD) {
        return Err("daemon event used an unknown notification method".to_owned());
    }
    let params = object
        .get("params")
        .and_then(Value::as_object)
        .ok_or_else(|| "daemon event notification params must be an object".to_owned())?;
    if params.len() != 2
        || params.get("request_id") != Some(expected_request_id)
        || !params.contains_key("event")
    {
        return Err("daemon event notification does not match the request".to_owned());
    }
    let raw_event = params
        .get("event")
        .cloned()
        .ok_or_else(|| "daemon event payload is missing".to_owned())?;
    let event = serde_json::from_value::<AgentEvent>(raw_event.clone())
        .map_err(|_| "daemon event payload is invalid".to_owned())?;
    let canonical = serde_json::to_value(&event)
        .map_err(|_| "daemon event payload could not be normalized".to_owned())?;
    if canonical != raw_event {
        return Err("daemon event payload contains unexpected fields".to_owned());
    }
    Ok(Some(event))
}

/// Dispatches one local-only agent control request against shared daemon state.
///
/// This handles `approval.respond`, `permissions.get`, `permissions.set`, and
/// `audit.list`. Approvals are bound to `owner_id`, the server-owned identity
/// of the local connection that submitted the response. `permissions.set`
/// validates the complete policy, writes the pre-mutation audit record first
/// (fail-closed), and then persists the policy.
///
/// Returns `None` for notifications and unknown methods sent as notifications.
#[must_use]
pub fn dispatch_agent_control(
    request: &Value,
    store: &mut Store,
    permissions: &PermissionManager,
    owner_id: u64,
) -> Option<Value> {
    let prelude = match parse_prelude(request) {
        Ok(prelude) => prelude,
        Err(response) => return Some(response),
    };
    let id = prelude.id;
    let result = match prelude.method.as_str() {
        APPROVAL_RESPOND_METHOD => handle_approval_respond(&prelude.params, permissions, owner_id),
        PERMISSIONS_GET_METHOD => handle_permissions_get(&prelude.params, store),
        PERMISSIONS_SET_METHOD => handle_permissions_set(&prelude.params, store),
        AUDIT_LIST_METHOD => handle_audit_list(&prelude.params, store),
        _ => Err(RpcError::new(-32601, "Method not found")),
    };
    let id = id?;
    Some(match result {
        Ok(result) => json!({"jsonrpc": JSONRPC_VERSION, "id": id, "result": result}),
        Err(error) => error.into_response(id),
    })
}

struct RequestPrelude {
    id: Option<Value>,
    method: String,
    params: Value,
}

fn parse_prelude(request: &Value) -> Result<RequestPrelude, Value> {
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
        .unwrap_or_default()
        .to_owned();
    let params = object.get("params").cloned().unwrap_or_else(|| json!({}));
    Ok(RequestPrelude {
        id: response_id,
        method,
        params,
    })
}

fn parse_agent_run_params(
    params: &Value,
) -> Result<(Option<String>, String, String), &'static str> {
    let object = params.as_object().ok_or("Invalid params")?;
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "workspace_id" | "prompt" | "session_id"))
    {
        return Err("Invalid params");
    }
    let workspace_id = object
        .get("workspace_id")
        .and_then(Value::as_str)
        .ok_or("Invalid params")?;
    if workspace_id.is_empty() || workspace_id.len() > MAX_WORKSPACE_ID_BYTES {
        return Err("Invalid workspace identifier");
    }
    let prompt = object
        .get("prompt")
        .and_then(Value::as_str)
        .ok_or("Invalid params")?;
    if prompt.trim().is_empty() {
        return Err("Prompt must not be empty");
    }
    if prompt.len() > MAX_AGENT_PROMPT_BYTES {
        return Err("Prompt exceeds the maximum size");
    }
    let session_id = match object.get("session_id") {
        None => None,
        Some(Value::String(session_id)) => {
            if session_id.is_empty()
                || session_id.len() > MAX_WORKSPACE_ID_BYTES
                || !session_id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
            {
                return Err("Invalid session identifier");
            }
            Some(session_id.clone())
        }
        Some(_) => return Err("Invalid session identifier"),
    };
    Ok((session_id, workspace_id.to_owned(), prompt.to_owned()))
}

fn handle_approval_respond(
    params: &Value,
    permissions: &PermissionManager,
    owner_id: u64,
) -> Result<Value, RpcError> {
    let object = params.as_object().ok_or_else(RpcError::invalid_params)?;
    if object.len() != 3
        || !object.contains_key("approval_id")
        || !object.contains_key("request_hash")
        || !object.contains_key("decision")
    {
        return Err(RpcError::invalid_params());
    }
    let approval_id = object
        .get("approval_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= MAX_APPROVAL_ID_BYTES)
        .ok_or_else(RpcError::invalid_params)?;
    let request_hash = object
        .get("request_hash")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= MAX_REQUEST_HASH_BYTES)
        .ok_or_else(RpcError::invalid_params)?;
    let decision = object
        .get("decision")
        .and_then(Value::as_str)
        .and_then(ApprovalDecision::parse)
        .ok_or_else(RpcError::invalid_params)?;
    let resolved = permissions
        .resolve_approval(owner_id, approval_id, request_hash, decision)
        .map_err(|error| agent_rpc_error(&error))?;
    Ok(json!({
        "approval_id": approval_id,
        "decision": resolved.as_str()
    }))
}

fn handle_permissions_get(params: &Value, store: &Store) -> Result<Value, RpcError> {
    if !empty_object(params) {
        return Err(RpcError::invalid_params());
    }
    store
        .load_permission_policy()
        .map(|policy| json!(policy))
        .map_err(map_permissions_store_error)
}

fn handle_permissions_set(params: &Value, store: &mut Store) -> Result<Value, RpcError> {
    let object = params.as_object().ok_or_else(RpcError::invalid_params)?;
    if object.len() != 2 || !object.contains_key("file_write") || !object.contains_key("command") {
        return Err(RpcError::invalid_params());
    }
    let policy = serde_json::from_value::<PermissionPolicy>(params.clone())
        .map_err(|_| RpcError::invalid_params())?;
    let audit = AuditEventInput {
        session_id: None,
        workspace_id: None,
        actor: "local".to_owned(),
        action: "permissions.set".to_owned(),
        tool: None,
        decision: Some("authorized".to_owned()),
        outcome: Some("authorized".to_owned()),
        detail: Some(format!(
            "file_write={};command={}",
            policy.file_write, policy.command
        )),
        duration_ms: None,
    };
    // Audit before the mutation so an audit failure leaves the policy intact.
    store
        .append_audit_event(&audit)
        .map_err(map_permissions_store_error)?;
    store
        .save_permission_policy(&policy)
        .map_err(map_permissions_store_error)?;
    Ok(json!(policy))
}

fn handle_audit_list(params: &Value, store: &Store) -> Result<Value, RpcError> {
    let object = params.as_object().ok_or_else(RpcError::invalid_params)?;
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "after_id" | "session_id" | "limit"))
    {
        return Err(RpcError::invalid_params());
    }
    let after_id = match object.get("after_id") {
        None => None,
        Some(value) => Some(
            value
                .as_i64()
                .filter(|value| *value >= 0)
                .ok_or_else(RpcError::invalid_params)?,
        ),
    };
    let session_id = match object.get("session_id") {
        None => None,
        Some(value) => Some(
            value
                .as_str()
                .filter(|value| !value.is_empty() && value.len() <= 128)
                .ok_or_else(RpcError::invalid_params)?
                .to_owned(),
        ),
    };
    let limit = match object.get("limit") {
        None => DEFAULT_AUDIT_LIST_LIMIT,
        Some(value) => {
            let raw = value
                .as_u64()
                .and_then(|value| usize::try_from(value).ok())
                .ok_or_else(RpcError::invalid_params)?;
            if !(1..=MAX_AUDIT_LIST_LIMIT).contains(&raw) {
                return Err(RpcError::invalid_params());
            }
            raw
        }
    };
    let events = store
        .list_audit_events(after_id, session_id.as_deref(), limit)
        .map_err(map_permissions_store_error)?;
    let next_after_id = events
        .last()
        .map_or(after_id.unwrap_or(0), |event: &AuditEvent| event.id);
    Ok(json!({
        "events": events,
        "next_after_id": next_after_id
    }))
}

fn empty_object(params: &Value) -> bool {
    params.as_object().is_some_and(Map::is_empty)
}

fn map_permissions_store_error(error: manacode_store::StoreError) -> RpcError {
    match error {
        manacode_store::StoreError::Audit(_) => {
            RpcError::new(-32040, "Audit logging failed").with_kind("audit_failure")
        }
        manacode_store::StoreError::Limits(error) => {
            RpcError::new(-32602, format!("Invalid limits: {error}"))
        }
        manacode_store::StoreError::Setting(manacode_core::SettingError::InvalidKey(_)) => {
            RpcError::new(-32602, "Invalid setting key")
        }
        manacode_store::StoreError::Setting(manacode_core::SettingError::ReservedKey(_)) => {
            RpcError::new(-32602, "Reserved setting key")
        }
        other => {
            tracing::error!("agent local operation failed: {other}");
            RpcError::new(-32603, "Internal error")
        }
    }
}

struct RpcError {
    code: i64,
    message: String,
    kind: Option<String>,
}

impl RpcError {
    fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            kind: None,
        }
    }

    fn invalid_params() -> Self {
        Self::new(-32602, "Invalid params")
    }

    fn with_kind(mut self, kind: impl Into<String>) -> Self {
        self.kind = Some(kind.into());
        self
    }

    fn into_response(self, id: Value) -> Value {
        let mut error = json!({"code": self.code, "message": self.message});
        if let Some(kind) = self.kind {
            error["data"] = json!({"kind": kind});
        }
        json!({"jsonrpc": JSONRPC_VERSION, "id": id, "error": error})
    }
}

fn agent_rpc_error(error: &AgentError) -> RpcError {
    let code = match error {
        AgentError::InvalidRequest(_) | AgentError::InvalidToolCall(_) => -32602,
        AgentError::Provider(provider) => match provider {
            manacode_provider::ProviderError::Unavailable => -32001,
            manacode_provider::ProviderError::Timeout => -32002,
            manacode_provider::ProviderError::HttpStatus(_) => -32003,
            manacode_provider::ProviderError::InvalidResponse => -32004,
            manacode_provider::ProviderError::InvalidModel
            | manacode_provider::ProviderError::InvalidRequest(_) => -32602,
            manacode_provider::ProviderError::UnsupportedCapability(_) => -32005,
            manacode_provider::ProviderError::Request(_) => -32000,
        },
        AgentError::Audit => -32040,
        AgentError::Persistence => -32041,
        AgentError::Cancelled => -32042,
        AgentError::SessionConflict => -32043,
        AgentError::DurationLimit => -32044,
        AgentError::StepLimit => -32045,
        AgentError::ContextLimit(_) => -32046,
        AgentError::ToolCallLimit => -32047,
        AgentError::UnsupportedProvider => -32048,
        AgentError::InvalidState { .. } => -32049,
        AgentError::ApprovalNotFound => -32060,
        AgentError::ApprovalDuplicate => -32061,
        AgentError::ApprovalExpired => -32062,
        AgentError::ApprovalOwner => -32063,
        AgentError::ApprovalMismatch => -32064,
        AgentError::ApprovalUnavailable => -32065,
        AgentError::EventClosed | AgentError::Internal(_) => -32603,
    };
    RpcError::new(code, error.safe_message()).with_kind(error.code())
}

#[cfg(test)]
mod tests {
    use super::{
        agent_error_response, agent_event_notification, agent_stream_done_response,
        dispatch_agent_control, is_agent_control_method, is_agent_method, is_agent_run_method,
        parse_agent_event_notification, parse_agent_run_request, AGENT_RUN_METHOD,
        APPROVAL_RESPOND_METHOD, AUDIT_LIST_METHOD, PERMISSIONS_GET_METHOD, PERMISSIONS_SET_METHOD,
    };
    use manacode_agent::{
        AgentError, AgentEvent, AgentRunOutcome, ApprovalDecision, ApprovalRegistration,
        PermissionManager, SessionState, StorePersistence, ToolCategory,
    };
    use manacode_core::{ApprovalPolicy, PermissionPolicy};
    use manacode_store::Store;
    use serde_json::json;
    use std::{sync::Arc, time::Duration};
    use tokio::sync::Mutex as AsyncMutex;

    fn permissions() -> PermissionManager {
        let store = Arc::new(AsyncMutex::new(Store::open(":memory:").unwrap()));
        PermissionManager::new(Arc::new(StorePersistence::new(store)))
    }

    #[test]
    fn agent_run_request_validation_injects_no_owner_and_rejects_extra_fields() {
        assert!(is_agent_run_method(&json!({"method": AGENT_RUN_METHOD})));
        assert!(is_agent_control_method(
            &json!({"method": APPROVAL_RESPOND_METHOD})
        ));
        assert!(is_agent_control_method(
            &json!({"method": PERMISSIONS_GET_METHOD})
        ));
        assert!(is_agent_control_method(
            &json!({"method": PERMISSIONS_SET_METHOD})
        ));
        assert!(is_agent_control_method(
            &json!({"method": AUDIT_LIST_METHOD})
        ));
        assert!(is_agent_method(&json!({"method": AGENT_RUN_METHOD})));
        assert!(!is_agent_method(&json!({"method": "filesystem.read"})));

        let parsed = parse_agent_run_request(&json!({
            "jsonrpc":"2.0","id":7,"method":AGENT_RUN_METHOD,
            "params":{"workspace_id":"workspace-1","prompt":"inspect","session_id":"session-1"}
        }))
        .unwrap()
        .unwrap();
        assert_eq!(parsed.id, json!(7));
        assert_eq!(parsed.session_id.as_deref(), Some("session-1"));
        let request = parsed.into_run_request(42);
        assert_eq!(request.owner_id, 42);
        assert_eq!(request.workspace_id, "workspace-1");
        assert_eq!(request.prompt, "inspect");
        assert_eq!(request.session_id.as_deref(), Some("session-1"));

        assert_eq!(
            parse_agent_run_request(&json!({
                "jsonrpc":"2.0","method":AGENT_RUN_METHOD,
                "params":{"workspace_id":"workspace-1","prompt":"hi"}
            }))
            .unwrap(),
            None
        );
        assert_eq!(
            parse_agent_run_request(&json!({
                "jsonrpc":"2.0","id":8,"method":"permissions.get","params":{}
            }))
            .unwrap_err()["error"]["code"],
            -32601
        );
        for (params, code) in [
            (json!({}), -32602),
            (json!({"workspace_id":"w","prompt":"   "}), -32602),
            (
                json!({"workspace_id":"w","prompt":"hi","owner_id":1}),
                -32602,
            ),
            (
                json!({"workspace_id":"w","prompt":"hi","workspace":"other"}),
                -32602,
            ),
            (
                json!({"workspace_id":"w","prompt":"hi","session_id":"bad id"}),
                -32602,
            ),
        ] {
            let error = parse_agent_run_request(&json!({
                "jsonrpc":"2.0","id":9,"method":AGENT_RUN_METHOD,"params":params
            }))
            .unwrap_err();
            assert_eq!(error["error"]["code"], code, "response: {error}");
        }
        assert_eq!(
            parse_agent_run_request(&json!([])).unwrap_err()["error"]["code"],
            -32600
        );
    }

    #[test]
    fn agent_event_notifications_round_trip_and_reject_malformed_payloads() {
        let events = [
            AgentEvent::SessionStarted {
                session_id: "s1".into(),
                workspace_id: "w1".into(),
            },
            AgentEvent::StepStarted { step: 1 },
            AgentEvent::TextDelta {
                content: "hello".into(),
            },
            AgentEvent::ToolStarted {
                call_id: "c1".into(),
                tool: "filesystem.read".into(),
                category: ToolCategory::ReadOnly,
            },
            AgentEvent::ToolDenied {
                call_id: "c1".into(),
                tool: "filesystem.read".into(),
                reason: "policy_denied".into(),
            },
            AgentEvent::ToolCompleted {
                call_id: "c1".into(),
                tool: "filesystem.read".into(),
                outcome: "ok".into(),
                duration_ms: 3,
            },
            AgentEvent::Completed {
                session_id: "s1".into(),
                steps: 2,
            },
            AgentEvent::Failed {
                session_id: "s1".into(),
                code: "internal_error".into(),
                message: "failed".into(),
            },
            AgentEvent::Cancelled {
                session_id: "s1".into(),
            },
        ];
        for event in events {
            let frame = agent_event_notification(&json!(3), &event);
            assert_eq!(
                parse_agent_event_notification(&frame, &json!(3)).unwrap(),
                Some(event)
            );
        }
        let frame = agent_event_notification(&json!(3), &AgentEvent::StepStarted { step: 1 });
        assert_eq!(
            parse_agent_event_notification(
                &json!({"jsonrpc":"2.0","id":3,"result":true}),
                &json!(3)
            )
            .unwrap(),
            None
        );
        for (mut frame, expected) in [
            (frame.clone(), "does not match"),
            (
                {
                    let mut altered = frame.clone();
                    altered["params"]["event"]["extra"] = json!(true);
                    altered
                },
                "unexpected fields",
            ),
            (
                {
                    let mut altered = frame.clone();
                    altered["params"]["event"]["type"] = json!("unknown");
                    altered
                },
                "invalid",
            ),
            (
                {
                    let mut altered = frame.clone();
                    altered["method"] = json!("agent.unknown");
                    altered
                },
                "unknown",
            ),
        ] {
            let expected_id = if expected == "does not match" {
                json!(4)
            } else {
                json!(3)
            };
            assert!(
                parse_agent_event_notification(&frame, &expected_id)
                    .unwrap_err()
                    .contains(expected),
                "frame: {frame}"
            );
            frame["params"]["request_id"] = json!(3);
        }
        assert_eq!(
            agent_stream_done_response(
                json!(3),
                &AgentRunOutcome {
                    session_id: "s1".into(),
                    steps: 2,
                    final_text: "done".into(),
                    state: SessionState::Completed,
                }
            ),
            json!({
                "jsonrpc":"2.0","id":3,
                "result":{"done":true,"session_id":"s1","steps":2,"state":"completed"}
            })
        );
        let error = agent_error_response(json!(3), &AgentError::Audit);
        assert_eq!(error["error"]["code"], -32040);
        assert_eq!(error["error"]["message"], "audit logging failed");
        assert_eq!(error["error"]["data"]["kind"], "audit_failure");
    }

    #[test]
    fn permissions_control_validates_persists_and_audits() {
        let mut store = Store::open(":memory:").unwrap();
        let permissions = permissions();
        let response = dispatch_agent_control(
            &json!({"jsonrpc":"2.0","id":1,"method":"permissions.get","params":{}}),
            &mut store,
            &permissions,
            1,
        )
        .unwrap();
        assert_eq!(response["result"], json!(PermissionPolicy::default()));
        let response = dispatch_agent_control(
            &json!({
                "jsonrpc":"2.0","id":2,"method":"permissions.set",
                "params":{"file_write":"allow_session","command":"deny"}
            }),
            &mut store,
            &permissions,
            1,
        )
        .unwrap();
        assert_eq!(
            response["result"],
            json!({"file_write":"allow_session","command":"deny"})
        );
        assert_eq!(
            store.load_permission_policy().unwrap(),
            PermissionPolicy {
                file_write: ApprovalPolicy::AllowSession,
                command: ApprovalPolicy::Deny,
            }
        );
        let audit = store.list_audit_events(None, None, 10).unwrap();
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].action, "permissions.set");
        assert_eq!(audit[0].actor, "local");
        assert!(audit[0]
            .detail
            .as_deref()
            .unwrap()
            .contains("file_write=allow_session"));

        for (id, params) in [
            (3, json!({"file_write":"allow"})),
            (4, json!({"file_write":"allow","command":"always"})),
            (
                5,
                json!({"file_write":"allow","command":"ask","extra":true}),
            ),
            (6, json!({"policy":{"file_write":"allow","command":"ask"}})),
        ] {
            let response = dispatch_agent_control(
                &json!({"jsonrpc":"2.0","id":id,"method":"permissions.set","params":params}),
                &mut store,
                &permissions,
                1,
            )
            .unwrap();
            assert_eq!(response["error"]["code"], -32602, "response: {response}");
            assert_eq!(
                store.load_permission_policy().unwrap(),
                PermissionPolicy {
                    file_write: ApprovalPolicy::AllowSession,
                    command: ApprovalPolicy::Deny,
                }
            );
        }
        let notification = dispatch_agent_control(
            &json!({
                "jsonrpc":"2.0","method":"permissions.set",
                "params":{"file_write":"ask","command":"ask"}
            }),
            &mut store,
            &permissions,
            1,
        );
        assert_eq!(notification, None);
        assert_eq!(
            store.load_permission_policy().unwrap(),
            PermissionPolicy::default()
        );
    }

    #[test]
    fn audit_list_validates_query_and_paginates() {
        let mut store = Store::open(":memory:").unwrap();
        let permissions = permissions();
        for (index, session) in ["s1", "s2", "s1"].into_iter().enumerate() {
            store
                .append_audit_event(&manacode_core::AuditEventInput {
                    session_id: Some(session.to_owned()),
                    workspace_id: Some("w1".into()),
                    actor: "model".into(),
                    action: "tool.call".into(),
                    tool: None,
                    decision: None,
                    outcome: Some("authorized".into()),
                    detail: None,
                    duration_ms: None,
                })
                .unwrap();
            assert_eq!(index, index);
        }
        let response = dispatch_agent_control(
            &json!({"jsonrpc":"2.0","id":1,"method":"audit.list","params":{"limit":2}}),
            &mut store,
            &permissions,
            1,
        )
        .unwrap();
        assert_eq!(response["result"]["events"].as_array().unwrap().len(), 2);
        assert_eq!(response["result"]["next_after_id"], 2);
        let response = dispatch_agent_control(
            &json!({
                "jsonrpc":"2.0","id":2,"method":"audit.list",
                "params":{"after_id":2,"limit":2}
            }),
            &mut store,
            &permissions,
            1,
        )
        .unwrap();
        assert_eq!(response["result"]["events"].as_array().unwrap().len(), 1);
        assert_eq!(response["result"]["events"][0]["id"], 3);
        let response = dispatch_agent_control(
            &json!({
                "jsonrpc":"2.0","id":3,"method":"audit.list",
                "params":{"session_id":"s1"}
            }),
            &mut store,
            &permissions,
            1,
        )
        .unwrap();
        assert_eq!(response["result"]["events"].as_array().unwrap().len(), 2);
        for (id, params) in [
            (4, json!({"limit":0})),
            (5, json!({"limit":501})),
            (6, json!({"after_id":-1})),
            (7, json!({"session_id":""})),
            (8, json!({"extra":true})),
            (9, json!({"limit":"1"})),
        ] {
            let response = dispatch_agent_control(
                &json!({"jsonrpc":"2.0","id":id,"method":"audit.list","params":params}),
                &mut store,
                &permissions,
                1,
            )
            .unwrap();
            assert_eq!(response["error"]["code"], -32602, "response: {response}");
        }
    }

    #[test]
    fn approval_respond_enforces_owner_binding_and_exact_freeze() {
        let mut store = Store::open(":memory:").unwrap();
        let permissions = permissions();
        let receiver = permissions
            .register_approval(ApprovalRegistration {
                approval_id: "approval-1".into(),
                session_id: "s1".into(),
                owner_id: 7,
                workspace_id: "w1".into(),
                category: ToolCategory::FileWrite,
                tool: "filesystem.write".into(),
                call_id: "c1".into(),
                request_hash: "hash-1".into(),
                timeout: Duration::from_secs(5),
            })
            .unwrap();
        let mut request = |id: u64, owner: u64, params: serde_json::Value| {
            dispatch_agent_control(
                &json!({
                    "jsonrpc":"2.0","id":id,"method":APPROVAL_RESPOND_METHOD,
                    "params":params
                }),
                &mut store,
                &permissions,
                owner,
            )
            .unwrap()
        };
        let wrong_owner = request(
            1,
            8,
            json!({"approval_id":"approval-1","request_hash":"hash-1","decision":"approve"}),
        );
        assert_eq!(wrong_owner["error"]["code"], -32063);
        assert_eq!(
            wrong_owner["error"]["data"]["kind"],
            "approval_owner_mismatch"
        );
        let wrong_hash = request(
            2,
            7,
            json!({"approval_id":"approval-1","request_hash":"forged","decision":"approve"}),
        );
        assert_eq!(wrong_hash["error"]["code"], -32064);
        let invalid = request(
            3,
            7,
            json!({"approval_id":"approval-1","request_hash":"hash-1","decision":"maybe"}),
        );
        assert_eq!(invalid["error"]["code"], -32602);
        let resolved = request(
            4,
            7,
            json!({"approval_id":"approval-1","request_hash":"hash-1","decision":"approve"}),
        );
        assert_eq!(
            resolved["result"],
            json!({"approval_id":"approval-1","decision":"approve"})
        );
        assert_eq!(receiver.blocking_recv(), Ok(ApprovalDecision::Approve));
        let duplicate = request(
            5,
            7,
            json!({"approval_id":"approval-1","request_hash":"hash-1","decision":"deny"}),
        );
        assert_eq!(duplicate["error"]["code"], -32061);
        let missing = request(
            6,
            7,
            json!({"approval_id":"missing","request_hash":"hash-1","decision":"deny"}),
        );
        assert_eq!(missing["error"]["code"], -32060);
    }
}
