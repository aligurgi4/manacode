//! Provider-neutral planning step for the agent loop.

use std::sync::Arc;

use manacode_provider::{
    chat::{validate_tool_calls, ChatMessage, ChatResponse, ToolDefinition},
    Provider,
};

use crate::{error::AgentError, runtime::CancellationToken, PermitGate};

/// Calls the configured provider once per planning iteration while holding the
/// optional planner concurrency permit.
pub struct Planner {
    provider: Arc<dyn Provider>,
    tools: Vec<ToolDefinition>,
    gate: Arc<dyn PermitGate>,
}

impl Planner {
    /// Creates a planner with model-visible tool definitions and a concurrency
    /// gate.
    #[must_use]
    pub fn new(
        provider: Arc<dyn Provider>,
        tools: Vec<ToolDefinition>,
        gate: Arc<dyn PermitGate>,
    ) -> Self {
        Self {
            provider,
            tools,
            gate,
        }
    }

    /// Runs one provider tool-calling request with cancellation support.
    pub async fn plan(
        &self,
        messages: Vec<ChatMessage>,
        cancel: &CancellationToken,
    ) -> Result<ChatResponse, AgentError> {
        let _permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(AgentError::Cancelled),
            permit = self.gate.acquire() => permit,
        };
        let future = self.provider.chat_with_tools(messages, self.tools.clone());
        tokio::pin!(future);
        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(AgentError::Cancelled),
            result = &mut future => result.map_err(AgentError::Provider)?,
        };
        validate_tool_calls(&response.tool_calls).map_err(AgentError::InvalidToolCall)?;
        Ok(response)
    }
}
