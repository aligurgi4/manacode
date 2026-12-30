//! Typed errors returned by the agent runtime and its supporting components.

use manacode_provider::ProviderError;
use thiserror::Error;

use crate::state::SessionState;

/// Error returned while validating, planning, authorizing, or executing an
/// agent session.
#[derive(Debug, Error)]
pub enum AgentError {
    /// The request parameters were missing or malformed.
    #[error("invalid agent request: {0}")]
    InvalidRequest(&'static str),
    /// A requested state transition is not valid from the current state.
    #[error("invalid session transition from {} to {}", from.as_str(), to.as_str())]
    InvalidState {
        /// Current session state.
        from: SessionState,
        /// Requested target state.
        to: SessionState,
    },
    /// The bounded agent context could not accept more messages.
    #[error("agent context limit exceeded: {0}")]
    ContextLimit(&'static str),
    /// The configured maximum number of model/tool loop iterations was reached.
    #[error("agent step limit exceeded")]
    StepLimit,
    /// The session exceeded its snapshot duration budget.
    #[error("agent duration limit exceeded")]
    DurationLimit,
    /// The model requested more tool calls than allowed for one turn.
    #[error("too many tool calls in one turn")]
    ToolCallLimit,
    /// A model-requested tool call failed catalog validation.
    #[error("invalid tool call: {0}")]
    InvalidToolCall(&'static str),
    /// The provider failed while planning the next step.
    #[error("provider error: {0}")]
    Provider(#[from] ProviderError),
    /// Auditing failed and the operation was stopped fail-closed.
    #[error("audit logging failed")]
    Audit,
    /// Loading or persisting agent permission state failed.
    #[error("agent persistence failed")]
    Persistence,
    /// The approval identifier is unknown or was never issued.
    #[error("approval not found")]
    ApprovalNotFound,
    /// The approval was already consumed.
    #[error("approval was already resolved")]
    ApprovalDuplicate,
    /// The approval expired before a decision arrived.
    #[error("approval expired")]
    ApprovalExpired,
    /// The approval belongs to a different local client connection.
    #[error("approval does not belong to this connection")]
    ApprovalOwner,
    /// The approval response did not match the frozen request binding.
    #[error("approval does not match the requested operation")]
    ApprovalMismatch,
    /// The approval waiter was no longer active.
    #[error("approval requester is no longer active")]
    ApprovalUnavailable,
    /// The session was cancelled by the local client or daemon.
    #[error("agent session cancelled")]
    Cancelled,
    /// A session with the requested identifier is already active.
    #[error("agent session is already active")]
    SessionConflict,
    /// The local event receiver was closed.
    #[error("agent event stream closed")]
    EventClosed,
    /// The configured provider does not support model tool calling.
    #[error("provider does not support model tool calling")]
    UnsupportedProvider,
    /// An internal invariant failed without exposing sensitive detail.
    #[error("internal agent error: {0}")]
    Internal(&'static str),
}

impl AgentError {
    /// Returns a stable machine-readable error code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidRequest(_) => "invalid_request",
            Self::InvalidState { .. } => "invalid_state",
            Self::ContextLimit(_) => "context_limit",
            Self::StepLimit => "step_limit",
            Self::DurationLimit => "duration_limit",
            Self::ToolCallLimit => "tool_call_limit",
            Self::InvalidToolCall(_) => "invalid_tool_call",
            Self::Provider(error) => match error {
                ProviderError::Unavailable => "provider_unavailable",
                ProviderError::Timeout => "provider_timeout",
                ProviderError::HttpStatus(_) => "provider_http_status",
                ProviderError::Request(_) => "provider_request",
                ProviderError::InvalidResponse => "provider_invalid_response",
                ProviderError::InvalidModel => "provider_invalid_model",
                ProviderError::InvalidRequest(_) => "provider_invalid_request",
                ProviderError::UnsupportedCapability(_) => "provider_unsupported_capability",
            },
            Self::Audit => "audit_failure",
            Self::Persistence => "persistence_failure",
            Self::ApprovalNotFound => "approval_not_found",
            Self::ApprovalDuplicate => "approval_duplicate",
            Self::ApprovalExpired => "approval_expired",
            Self::ApprovalOwner => "approval_owner_mismatch",
            Self::ApprovalMismatch => "approval_mismatch",
            Self::ApprovalUnavailable => "approval_unavailable",
            Self::Cancelled => "cancelled",
            Self::SessionConflict => "session_conflict",
            Self::EventClosed => "event_stream_closed",
            Self::UnsupportedProvider => "unsupported_provider",
            Self::Internal(_) => "internal_error",
        }
    }

    /// Returns a bounded, secret-safe message suitable for a local client
    /// notification or JSON-RPC error.
    #[must_use]
    pub fn safe_message(&self) -> String {
        match self {
            Self::Provider(error) => match error {
                ProviderError::Unavailable => "Provider is unavailable".to_owned(),
                ProviderError::Timeout => "Provider request timed out".to_owned(),
                ProviderError::HttpStatus(status) => {
                    format!("Provider returned HTTP status {status}")
                }
                ProviderError::Request(_) => "Provider request failed".to_owned(),
                ProviderError::InvalidResponse => "Provider returned invalid data".to_owned(),
                ProviderError::InvalidModel => "Invalid or unselected model".to_owned(),
                ProviderError::InvalidRequest(_) => "Invalid provider request".to_owned(),
                ProviderError::UnsupportedCapability(_) => {
                    "Provider does not support the requested capability".to_owned()
                }
            },
            other => other.to_string(),
        }
    }
}
