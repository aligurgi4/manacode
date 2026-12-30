//! Provider abstraction for MANACODE.

pub mod chat;
pub mod ollama;

use async_trait::async_trait;
use chat::{ChatMessage, ChatResponse, ChatStreamEvent, ToolDefinition};
use serde::{Deserialize, Serialize};

/// Provider identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderInfo {
    /// Stable provider identifier.
    pub id: String,
    /// Human-readable provider name.
    pub name: String,
}

/// Installed provider model and the metadata supplied by the provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelInfo {
    /// Model name used when selecting and calling the model.
    pub name: String,
    /// Last modification time reported by the provider, when available.
    pub modified_at: Option<String>,
    /// Stored model size in bytes, when available.
    pub size: Option<u64>,
    /// Provider digest, when available.
    pub digest: Option<String>,
    /// Provider-specific model details.
    pub details: Option<ModelDetails>,
}

/// Metadata describing a model's format and parameterization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelDetails {
    /// Model file format.
    pub format: Option<String>,
    /// Model family.
    pub family: Option<String>,
    /// Model families, when reported.
    pub families: Option<Vec<String>>,
    /// Human-readable parameter count.
    pub parameter_size: Option<String>,
    /// Quantization level.
    pub quantization_level: Option<String>,
}

/// Provider capabilities that callers can inspect before sending requests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProviderCapabilities {
    /// Whether the provider implements model tool calling.
    pub tool_calling: bool,
    /// Whether the provider implements incremental chat streaming.
    pub streaming: bool,
}

/// Common provider error.
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    /// The provider endpoint could not be reached.
    #[error("provider is unavailable")]
    Unavailable,

    /// The provider request exceeded its configured timeout.
    #[error("provider request timed out")]
    Timeout,

    /// The provider rejected the request with an HTTP status.
    #[error("provider returned HTTP status {0}")]
    HttpStatus(u16),

    /// The provider request failed for another transport reason.
    #[error("provider request failed: {0}")]
    Request(String),

    /// The provider response did not match the expected format.
    #[error("provider returned invalid data")]
    InvalidResponse,

    /// A model name was invalid or no model has been selected.
    #[error("invalid model selection")]
    InvalidModel,

    /// The caller supplied an invalid provider request.
    #[error("invalid provider request: {0}")]
    InvalidRequest(&'static str),

    /// The provider does not implement the requested capability.
    #[error("provider does not support {0}")]
    UnsupportedCapability(&'static str),
}

/// Incremental stream returned by [`Provider::chat_stream`].
#[async_trait]
pub trait ProviderStream: Send {
    /// Returns the next event, or `None` after the provider has completed the
    /// response cleanly.
    async fn next_event(&mut self) -> Result<Option<ChatStreamEvent>, ProviderError>;

    /// Returns the complete assistant response once the stream has finished.
    ///
    /// Implementations must fail with [`ProviderError::InvalidResponse`] if
    /// called before the stream completed successfully.
    fn response(&self) -> Result<ChatResponse, ProviderError>;
}

/// Common interface implemented by all AI providers.
#[async_trait]
pub trait Provider: Send + Sync {
    /// Returns stable identity information for this provider.
    fn info(&self) -> ProviderInfo;

    /// Reports optional provider capabilities.
    ///
    /// Providers that do not override this method are treated as plain-chat
    /// only; [`Provider::chat_with_tools`] fails closed with
    /// [`ProviderError::UnsupportedCapability`].
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::default()
    }

    /// Lists models currently installed by this provider.
    async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError>;

    /// Selects the model used by subsequent requests.
    fn select_model(&self, model: String) -> Result<(), ProviderError>;

    /// Returns the currently selected model, if one is configured.
    fn selected_model(&self) -> Option<String>;

    /// Sends a non-streaming chat request and returns assistant content.
    async fn chat(&self, messages: Vec<ChatMessage>) -> Result<String, ProviderError>;

    /// Sends a non-streaming chat request with model-visible tool definitions
    /// and returns assistant text and any requested tool calls.
    async fn chat_with_tools(
        &self,
        messages: Vec<ChatMessage>,
        tools: Vec<ToolDefinition>,
    ) -> Result<ChatResponse, ProviderError> {
        let _ = (messages, tools);
        Err(ProviderError::UnsupportedCapability("tool calling"))
    }

    /// Starts a streaming chat request and returns its event stream.
    ///
    /// Providers that do not override this method fail closed with
    /// [`ProviderError::UnsupportedCapability`].
    async fn chat_stream(
        &self,
        messages: Vec<ChatMessage>,
        tools: Vec<ToolDefinition>,
    ) -> Result<Box<dyn ProviderStream>, ProviderError> {
        let _ = (messages, tools);
        Err(ProviderError::UnsupportedCapability("chat streaming"))
    }
}
