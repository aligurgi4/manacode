//! Provider-agnostic agent runtime for MANACODE.
//!
//! The crate owns the agent session state machine, bounded context, explicit
//! model-visible tool catalog, planner abstraction, secure dispatcher,
//! permission and approval enforcement, audit fail-closed boundary, bounded
//! result processing, and cancellation/limit handling. It has no dependency on
//! Ollama or the local IPC transport.

pub mod catalog;
pub mod context;
pub mod dispatcher;
pub mod error;
pub mod events;
pub mod permission;
pub mod planner;
pub mod result;
pub mod runtime;
pub mod state;

pub use catalog::{ToolArguments, ToolCatalog, ToolCategory, ValidatedToolCall};
pub use context::ContextManager;
pub use dispatcher::{DispatchError, Dispatcher};
pub use error::AgentError;
pub use events::{AgentEvent, ApprovalPrompt};
pub use permission::{
    AgentPersistence, ApprovalDecision, ApprovalRegistration, PermissionManager, StorePersistence,
};
pub use planner::Planner;
pub use result::ResultProcessor;
pub use runtime::{
    AgentRunOutcome, AgentRunRequest, AgentRuntime, CancellationToken, GatePermit, PermitGate,
    UnlimitedGate,
};
pub use state::{SessionState, StateMachine};
