//! Sole execution path for validated agent tool calls.

use std::sync::Arc;

use manacode_tools::{ToolError, WorkspaceRegistry};
use serde_json::{json, Value};
use thiserror::Error;
use tokio::task::spawn_blocking;

use crate::{
    catalog::{ToolArguments, ValidatedToolCall},
    runtime::CancellationToken,
    PermitGate,
};

/// Error returned by the secure dispatcher.
#[derive(Debug, Error)]
pub enum DispatchError {
    /// The session was cancelled before or during execution.
    #[error("tool execution cancelled")]
    Cancelled,
    /// A bounded workspace tool operation failed.
    #[error(transparent)]
    Tool(#[from] ToolError),
    /// The tool result could not be serialized.
    #[error("tool result serialization failed")]
    Serialization,
}

/// Executes only [`ValidatedToolCall`] values with server-owned workspace
/// identity, optionally guarded by the daemon's filesystem concurrency gate.
pub struct Dispatcher {
    registry: Arc<WorkspaceRegistry>,
    filesystem_gate: Arc<dyn PermitGate>,
}

impl Dispatcher {
    /// Creates a dispatcher over the shared workspace registry.
    #[must_use]
    pub fn new(registry: Arc<WorkspaceRegistry>, filesystem_gate: Arc<dyn PermitGate>) -> Self {
        Self {
            registry,
            filesystem_gate,
        }
    }

    /// Returns whether the server-owned workspace identifier is registered.
    #[must_use]
    pub fn workspace_exists(&self, workspace_id: &str) -> bool {
        self.registry.list().is_ok_and(|workspaces| {
            workspaces
                .iter()
                .any(|workspace| workspace.id == workspace_id)
        })
    }

    /// Executes one validated call sequentially.
    pub async fn execute(
        &self,
        call: &ValidatedToolCall,
        cancel: CancellationToken,
    ) -> Result<Value, DispatchError> {
        if cancel.is_cancelled() {
            return Err(DispatchError::Cancelled);
        }
        if let ToolArguments::Command {
            executable,
            args,
            cwd,
        } = &call.arguments
        {
            let result = self
                .registry
                .run_command_cancellable(
                    &call.workspace_id,
                    executable,
                    args,
                    cwd,
                    cancel.cancelled(),
                )
                .await
                .map_err(DispatchError::Tool)?;
            // Keep the structured result: callers need to distinguish a
            // cancelled process from a dispatch failure for event and audit
            // reporting.
            return serde_json::to_value(result).map_err(|_| DispatchError::Serialization);
        }

        let permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(DispatchError::Cancelled),
            permit = self.filesystem_gate.acquire() => permit,
        };
        let registry = Arc::clone(&self.registry);
        let workspace_id = call.workspace_id.clone();
        let arguments = call.arguments.clone();
        let worker = spawn_blocking(move || {
            let _permit = permit;
            execute_blocking(&registry, &workspace_id, arguments)
        });
        // Once the blocking operation has started, always collect its actual
        // outcome. Dropping a JoinHandle does not stop the filesystem work.
        worker
            .await
            .map_err(|_| DispatchError::Tool(ToolError::Io))?
    }
}

fn execute_blocking(
    registry: &WorkspaceRegistry,
    workspace_id: &str,
    arguments: ToolArguments,
) -> Result<Value, DispatchError> {
    match arguments {
        ToolArguments::List {
            path,
            recursive,
            max_depth,
            max_entries,
        } => {
            let result =
                registry.list_files(workspace_id, &path, recursive, max_depth, max_entries)?;
            Ok(json!({
                "entries": result.items,
                "limit_reached": result.metadata.result_limit_reached,
                "metadata": result.metadata
            }))
        }
        ToolArguments::Read { path } => {
            let content = registry.read_file(workspace_id, &path)?;
            Ok(json!({"content": content, "bytes": content.len()}))
        }
        ToolArguments::Search {
            path,
            query,
            max_results,
        } => {
            let result = registry.search(workspace_id, &path, &query, max_results)?;
            Ok(json!({
                "matches": result.items,
                "limit_reached": result.metadata.result_limit_reached,
                "metadata": result.metadata
            }))
        }
        ToolArguments::Detect => registry
            .detect(workspace_id)
            .map(|detected| json!(detected))
            .map_err(Into::into),
        ToolArguments::Write { path, content } => registry
            .write_file(workspace_id, &path, &content)
            .map(|result| json!(result))
            .map_err(Into::into),
        ToolArguments::Edit {
            path,
            old_text,
            new_text,
            replace_all,
        } => registry
            .edit_file(workspace_id, &path, &old_text, &new_text, replace_all)
            .map(|result| json!(result))
            .map_err(Into::into),
        ToolArguments::Delete { path } => registry
            .delete_file(workspace_id, &path)
            .map(|result| json!(result))
            .map_err(Into::into),
        ToolArguments::Command { .. } => Err(DispatchError::Tool(ToolError::InvalidCommand)),
    }
}
