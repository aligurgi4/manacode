//! Provider-neutral events emitted by an agent session.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::catalog::ToolCategory;

/// Local approval prompt frozen for one validated tool call.
///
/// The prompt contains only sanitized operation metadata. It never contains
/// raw file content, command output, or secrets; exact arguments are bound by
/// `request_hash` and re-validated when a local decision is submitted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApprovalPrompt {
    /// Random, single-use approval identifier.
    pub approval_id: String,
    /// Agent session that requested the approval.
    pub session_id: String,
    /// Internal tool-call identifier within the session.
    pub call_id: String,
    /// Tool name requested by the model.
    pub tool: String,
    /// Permission category for the tool.
    pub category: ToolCategory,
    /// Server-owned workspace identifier.
    pub workspace_id: String,
    /// Hash binding the exact validated tool, workspace, and arguments.
    pub request_hash: String,
    /// Short human-readable description shown to the local user.
    pub summary: String,
    /// Sanitized structured details for the local approval UI.
    pub details: Value,
    /// True only for unsandboxed command execution.
    pub unsandboxed_command: bool,
    /// Prompt lifetime in milliseconds before it expires.
    pub timeout_ms: u64,
}

/// Event delivered to a local streaming client for one agent run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    /// Session was accepted and started.
    SessionStarted {
        /// Generated session identifier.
        session_id: String,
        /// Registered workspace bound to the session.
        workspace_id: String,
    },
    /// A new bounded planner/tool iteration started.
    StepStarted {
        /// One-based iteration number.
        step: u16,
    },
    /// Assistant text produced by the model.
    TextDelta {
        /// Bounded assistant text fragment.
        content: String,
    },
    /// The runtime is waiting for a local approval response.
    ApprovalRequired {
        /// Frozen approval prompt.
        approval: ApprovalPrompt,
    },
    /// A pending approval reached a decision or expiry.
    ApprovalResolved {
        /// Approval identifier that was resolved.
        approval_id: String,
        /// Decision name: `approved`, `denied`, or `expired`.
        decision: String,
    },
    /// A validated tool call is about to be executed.
    ToolStarted {
        /// Internal tool-call identifier.
        call_id: String,
        /// Tool name.
        tool: String,
        /// Permission category of the tool.
        category: ToolCategory,
    },
    /// A tool call was rejected without execution.
    ToolDenied {
        /// Internal tool-call identifier.
        call_id: String,
        /// Tool name.
        tool: String,
        /// Stable rejection reason.
        reason: String,
    },
    /// A tool call finished.
    ToolCompleted {
        /// Internal tool-call identifier.
        call_id: String,
        /// Tool name.
        tool: String,
        /// `ok`, `error`, or `denied`.
        outcome: String,
        /// Operation duration in milliseconds.
        duration_ms: u64,
    },
    /// The session produced a final answer and entered a terminal state.
    Completed {
        /// Session identifier.
        session_id: String,
        /// Number of loop iterations used.
        steps: u16,
    },
    /// The session failed with a structured error.
    Failed {
        /// Session identifier.
        session_id: String,
        /// Stable machine-readable error code.
        code: String,
        /// Bounded secret-safe error message.
        message: String,
    },
    /// The session was cancelled.
    Cancelled {
        /// Session identifier.
        session_id: String,
    },
}
