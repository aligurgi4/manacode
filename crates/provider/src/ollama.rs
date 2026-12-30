//! Ollama's local HTTP API provider.

use crate::{
    chat::{
        normalize_tool_arguments, validate_tool_definitions, ChatMessage, ChatResponse, ChatRole,
        ChatStreamEvent, ToolCall, ToolDefinition, MAX_TOOL_CALLS_PER_RESPONSE,
    },
    ModelDetails, ModelInfo, Provider, ProviderCapabilities, ProviderError, ProviderInfo,
    ProviderStream,
};
use reqwest::Client;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use std::{collections::VecDeque, sync::RwLock, time::Duration};

/// Default local Ollama endpoint.
pub const DEFAULT_ENDPOINT: &str = "http://localhost:11434";
/// Default TCP connection timeout.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// Default full request timeout.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(180);
/// Strict maximum HTTP response-body size accepted from the provider.
///
/// This cap applies to declared `Content-Length` values and to bodies streamed
/// without a length or with chunked transfer encoding. Oversized responses are
/// rejected as [`ProviderError::InvalidResponse`] without buffering them.
pub const MAX_RESPONSE_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Provider backed by a locally running Ollama server.
pub struct OllamaProvider {
    endpoint: String,
    client: Client,
    model: RwLock<Option<String>>,
    response_body_limit: usize,
}

impl OllamaProvider {
    /// Creates a provider using the default local endpoint and timeouts.
    pub fn new(model: Option<String>) -> Result<Self, ProviderError> {
        Self::with_options(
            DEFAULT_ENDPOINT,
            model,
            DEFAULT_CONNECT_TIMEOUT,
            DEFAULT_REQUEST_TIMEOUT,
        )
    }

    /// Creates a provider with a configurable endpoint and timeout limits.
    pub fn with_options(
        endpoint: impl Into<String>,
        model: Option<String>,
        connect_timeout: Duration,
        request_timeout: Duration,
    ) -> Result<Self, ProviderError> {
        let endpoint = endpoint.into().trim_end_matches('/').to_owned();
        if endpoint.is_empty() {
            return Err(ProviderError::InvalidResponse);
        }
        let client = Client::builder()
            .connect_timeout(connect_timeout)
            .timeout(request_timeout)
            .build()
            .map_err(map_request_error)?;
        let model = model.filter(|model| !model.trim().is_empty());
        Ok(Self {
            endpoint,
            client,
            model: RwLock::new(model),
            response_body_limit: MAX_RESPONSE_BODY_BYTES,
        })
    }

    /// Returns installed Ollama models and their reported metadata.
    pub async fn models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        let response = self
            .client
            .get(format!("{}/api/tags", self.endpoint))
            .send()
            .await
            .map_err(map_request_error)?;
        let response = checked_response(response)?;
        let body: TagsResponse = read_bounded_json(response, self.response_body_limit).await?;
        Ok(body
            .models
            .into_iter()
            .map(|model| ModelInfo {
                name: model.name,
                modified_at: model.modified_at,
                size: model.size,
                digest: model.digest,
                details: model.details.map(Into::into),
            })
            .collect())
    }

    fn selected_model_snapshot(&self) -> Result<String, ProviderError> {
        self.model
            .read()
            .map_err(|_| ProviderError::Request("model selection is unavailable".to_owned()))?
            .clone()
            .filter(|model| !model.trim().is_empty())
            .ok_or(ProviderError::InvalidModel)
    }

    fn prepare_chat_request(
        &self,
        messages: Vec<ChatMessage>,
        tools: &[ToolDefinition],
        stream: bool,
    ) -> Result<(ChatRequest, bool), ProviderError> {
        let model = self.selected_model_snapshot()?;
        if messages.is_empty() {
            return Err(ProviderError::InvalidResponse);
        }
        validate_tool_definitions(tools).map_err(ProviderError::InvalidRequest)?;
        let messages = messages
            .iter()
            .map(OllamaMessage::try_from)
            .collect::<Result<Vec<_>, _>>()
            .map_err(ProviderError::InvalidRequest)?;
        let tool_calling = !tools.is_empty();
        let tools = tool_calling.then(|| tools.iter().map(OllamaTool::from).collect());
        Ok((
            ChatRequest {
                model,
                messages,
                stream,
                tools,
            },
            tool_calling,
        ))
    }

    async fn send_chat(
        &self,
        messages: Vec<ChatMessage>,
        tools: &[ToolDefinition],
    ) -> Result<ChatResponse, ProviderError> {
        let (payload, tool_calling) = self.prepare_chat_request(messages, tools, false)?;
        let response = self
            .client
            .post(format!("{}/api/chat", self.endpoint))
            .json(&payload)
            .send()
            .await
            .map_err(map_request_error)?;
        let response = checked_response(response)?;
        let body: ChatResponsePayload =
            read_bounded_json(response, self.response_body_limit).await?;
        parse_chat_response(body, tool_calling)
    }

    async fn send_chat_stream(
        &self,
        messages: Vec<ChatMessage>,
        tools: Vec<ToolDefinition>,
    ) -> Result<Box<dyn ProviderStream>, ProviderError> {
        let (payload, tool_calling) = self.prepare_chat_request(messages, &tools, true)?;
        let response = self
            .client
            .post(format!("{}/api/chat", self.endpoint))
            .json(&payload)
            .send()
            .await
            .map_err(map_request_error)?;
        let response = checked_response(response)?;
        if response
            .content_length()
            .is_some_and(|length| length > self.response_body_limit as u64)
        {
            return Err(ProviderError::InvalidResponse);
        }
        Ok(Box::new(OllamaChatStream::new(
            response,
            self.response_body_limit,
            tool_calling,
        )))
    }
}

#[async_trait::async_trait]
impl Provider for OllamaProvider {
    fn info(&self) -> ProviderInfo {
        ProviderInfo {
            id: "ollama".to_owned(),
            name: "Ollama".to_owned(),
        }
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            tool_calling: true,
            streaming: true,
        }
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        self.models().await
    }

    fn select_model(&self, model: String) -> Result<(), ProviderError> {
        if model.trim().is_empty() {
            return Err(ProviderError::InvalidModel);
        }
        *self
            .model
            .write()
            .map_err(|_| ProviderError::Request("model selection is unavailable".to_owned()))? =
            Some(model);
        Ok(())
    }

    fn selected_model(&self) -> Option<String> {
        self.model.read().ok().and_then(|model| model.clone())
    }

    async fn chat(&self, messages: Vec<ChatMessage>) -> Result<String, ProviderError> {
        Ok(self.send_chat(messages, &[]).await?.content)
    }

    async fn chat_with_tools(
        &self,
        messages: Vec<ChatMessage>,
        tools: Vec<ToolDefinition>,
    ) -> Result<ChatResponse, ProviderError> {
        self.send_chat(messages, &tools).await
    }

    async fn chat_stream(
        &self,
        messages: Vec<ChatMessage>,
        tools: Vec<ToolDefinition>,
    ) -> Result<Box<dyn ProviderStream>, ProviderError> {
        self.send_chat_stream(messages, tools).await
    }
}

fn parse_chat_response(
    body: ChatResponsePayload,
    tool_calling: bool,
) -> Result<ChatResponse, ProviderError> {
    let message = body.message;
    if message.role != ChatRole::Assistant {
        return Err(ProviderError::InvalidResponse);
    }
    let tool_calls = convert_tool_calls(
        message.tool_calls,
        tool_calling,
        MAX_TOOL_CALLS_PER_RESPONSE,
    )?;
    Ok(ChatResponse {
        content: message.content,
        tool_calls,
    })
}

fn convert_tool_calls(
    raw_calls: Vec<OllamaToolCall>,
    tool_calling: bool,
    max_calls: usize,
) -> Result<Vec<ToolCall>, ProviderError> {
    if !tool_calling && !raw_calls.is_empty() {
        return Err(ProviderError::InvalidResponse);
    }
    if raw_calls.len() > max_calls {
        return Err(ProviderError::InvalidResponse);
    }
    raw_calls
        .into_iter()
        .map(|raw| {
            let arguments = normalize_tool_arguments(raw.function.arguments)
                .map_err(|_| ProviderError::InvalidResponse)?;
            let call = ToolCall {
                id: raw.id,
                name: raw.function.name,
                arguments,
            };
            call.validate()
                .map_err(|_| ProviderError::InvalidResponse)?;
            Ok(call)
        })
        .collect()
}

struct OllamaChatStream {
    response: reqwest::Response,
    body_limit: usize,
    body_bytes: usize,
    pending: Vec<u8>,
    events: VecDeque<ChatStreamEvent>,
    content: String,
    tool_calls: Vec<ToolCall>,
    tool_calling: bool,
    done: bool,
    eof: bool,
}

impl OllamaChatStream {
    fn new(response: reqwest::Response, body_limit: usize, tool_calling: bool) -> Self {
        Self {
            response,
            body_limit,
            body_bytes: 0,
            pending: Vec::new(),
            events: VecDeque::new(),
            content: String::new(),
            tool_calls: Vec::new(),
            tool_calling,
            done: false,
            eof: false,
        }
    }

    fn parse_line(&mut self, line: &[u8]) -> Result<(), ProviderError> {
        if line.iter().all(u8::is_ascii_whitespace) {
            return Ok(());
        }
        let payload: StreamChatPayload =
            serde_json::from_slice(line).map_err(|_| ProviderError::InvalidResponse)?;
        if payload.message.role != ChatRole::Assistant {
            return Err(ProviderError::InvalidResponse);
        }
        if !payload.message.content.is_empty() {
            self.content
                .try_reserve(payload.message.content.len())
                .map_err(|_| ProviderError::InvalidResponse)?;
            self.content.push_str(&payload.message.content);
            self.events
                .push_back(ChatStreamEvent::Delta(payload.message.content));
        }
        let remaining = MAX_TOOL_CALLS_PER_RESPONSE.saturating_sub(self.tool_calls.len());
        let calls = convert_tool_calls(payload.message.tool_calls, self.tool_calling, remaining)?;
        if !calls.is_empty() {
            self.tool_calls.extend(calls.iter().cloned());
            self.events.push_back(ChatStreamEvent::ToolCalls(calls));
        }
        if payload.done {
            self.done = true;
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl ProviderStream for OllamaChatStream {
    async fn next_event(&mut self) -> Result<Option<ChatStreamEvent>, ProviderError> {
        loop {
            if let Some(event) = self.events.pop_front() {
                return Ok(Some(event));
            }
            if self.done {
                return Ok(None);
            }
            if let Some(newline) = self.pending.iter().position(|byte| *byte == b'\n') {
                let mut line: Vec<u8> = self.pending.drain(..=newline).collect();
                line.pop();
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                self.parse_line(&line)?;
                continue;
            }
            if self.eof {
                if self.pending.iter().any(|byte| !byte.is_ascii_whitespace()) {
                    let line = std::mem::take(&mut self.pending);
                    self.parse_line(&line)?;
                    continue;
                }
                return Err(ProviderError::InvalidResponse);
            }
            match self.response.chunk().await {
                Ok(Some(chunk)) => {
                    let next = self
                        .body_bytes
                        .checked_add(chunk.len())
                        .ok_or(ProviderError::InvalidResponse)?;
                    if next > self.body_limit {
                        return Err(ProviderError::InvalidResponse);
                    }
                    self.body_bytes = next;
                    self.pending.extend_from_slice(&chunk);
                }
                Ok(None) => self.eof = true,
                Err(error) if error.is_timeout() => return Err(ProviderError::Timeout),
                Err(_) => return Err(ProviderError::InvalidResponse),
            }
        }
    }

    fn response(&self) -> Result<ChatResponse, ProviderError> {
        if !self.done {
            return Err(ProviderError::InvalidResponse);
        }
        Ok(ChatResponse {
            content: self.content.clone(),
            tool_calls: self.tool_calls.clone(),
        })
    }
}

fn checked_response(response: reqwest::Response) -> Result<reqwest::Response, ProviderError> {
    if response.status().is_success() {
        Ok(response)
    } else {
        Err(ProviderError::HttpStatus(response.status().as_u16()))
    }
}

async fn read_bounded_json<T: DeserializeOwned>(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<T, ProviderError> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(ProviderError::InvalidResponse);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| ProviderError::InvalidResponse)?
    {
        let next_len = body
            .len()
            .checked_add(chunk.len())
            .ok_or(ProviderError::InvalidResponse)?;
        if next_len > limit {
            return Err(ProviderError::InvalidResponse);
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|_| ProviderError::InvalidResponse)
}

fn map_request_error(error: reqwest::Error) -> ProviderError {
    if error.is_timeout() {
        ProviderError::Timeout
    } else if error.is_connect() {
        ProviderError::Unavailable
    } else {
        ProviderError::Request(error.without_url().to_string())
    }
}

#[derive(Debug, Deserialize)]
struct TagsResponse {
    models: Vec<TagsModel>,
}

#[derive(Debug, Deserialize)]
struct TagsModel {
    name: String,
    #[serde(default)]
    modified_at: Option<String>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    digest: Option<String>,
    #[serde(default)]
    details: Option<TagsModelDetails>,
}

#[derive(Debug, Deserialize)]
struct TagsModelDetails {
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    family: Option<String>,
    #[serde(default)]
    families: Option<Vec<String>>,
    #[serde(default)]
    parameter_size: Option<String>,
    #[serde(default)]
    quantization_level: Option<String>,
}

impl From<TagsModelDetails> for ModelDetails {
    fn from(details: TagsModelDetails) -> Self {
        Self {
            format: details.format,
            family: details.family,
            families: details.families,
            parameter_size: details.parameter_size,
            quantization_level: details.quantization_level,
        }
    }
}

#[derive(Debug, Serialize)]
struct ChatRequest {
    model: String,
    messages: Vec<OllamaMessage>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<OllamaTool>>,
}

#[derive(Debug, Serialize)]
struct OllamaMessage {
    role: ChatRole,
    content: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tool_calls: Vec<OllamaToolCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_name: Option<String>,
}

impl TryFrom<&ChatMessage> for OllamaMessage {
    type Error = &'static str;

    fn try_from(message: &ChatMessage) -> Result<Self, Self::Error> {
        message.validate()?;
        Ok(Self {
            role: message.role.clone(),
            content: message.content.clone(),
            tool_calls: message
                .tool_calls
                .iter()
                .map(|call| OllamaToolCall {
                    id: call.id.clone(),
                    function: OllamaToolCallFunction {
                        name: call.name.clone(),
                        arguments: call.arguments.clone(),
                    },
                })
                .collect(),
            tool_name: message.tool_name.clone(),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OllamaToolCall {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    function: OllamaToolCallFunction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OllamaToolCallFunction {
    name: String,
    arguments: Value,
}

#[derive(Debug, Serialize)]
struct OllamaTool {
    #[serde(rename = "type")]
    kind: &'static str,
    function: OllamaToolFunction,
}

impl From<&ToolDefinition> for OllamaTool {
    fn from(tool: &ToolDefinition) -> Self {
        Self {
            kind: "function",
            function: OllamaToolFunction {
                name: tool.name.clone(),
                description: tool.description.clone(),
                parameters: tool.parameters.clone(),
            },
        }
    }
}

#[derive(Debug, Serialize)]
struct OllamaToolFunction {
    name: String,
    description: String,
    parameters: Value,
}

#[derive(Debug, Deserialize)]
struct ChatResponsePayload {
    message: ChatResponseMessage,
}

#[derive(Debug, Deserialize)]
struct StreamChatPayload {
    message: ChatResponseMessage,
    #[serde(default)]
    done: bool,
}

#[derive(Debug, Deserialize)]
struct ChatResponseMessage {
    role: ChatRole,
    #[serde(default)]
    content: String,
    #[serde(default)]
    tool_calls: Vec<OllamaToolCall>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::ChatRole;
    use serde_json::json;
    use std::{
        io,
        net::{TcpListener, TcpStream},
        thread,
    };

    fn read_http_request(stream: &mut TcpStream) -> String {
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut request = Vec::new();
        let mut buffer = [0; 4096];
        loop {
            let count = io::Read::read(stream, &mut buffer).unwrap();
            if count == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..count]);
            if let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&request[..end]);
                let expected = headers.lines().find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length: ")?
                        .parse::<usize>()
                        .ok()
                });
                let body_start = end + 4;
                if expected.is_none_or(|length| request.len() >= body_start + length) {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&request).into_owned()
    }

    fn mock_server_sequence(
        responses: Vec<(&'static str, &'static str)>,
    ) -> (String, thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let handle = thread::spawn(move || {
            let mut requests = Vec::with_capacity(responses.len());
            for (response, status) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let captured = read_http_request(&mut stream);
                let bytes = response.as_bytes();
                use io::Write;
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                )
                .unwrap();
                stream.write_all(bytes).unwrap();
                requests.push(captured);
            }
            requests
        });
        (endpoint, handle)
    }

    fn mock_server(
        response: &'static str,
        status: &'static str,
    ) -> (String, thread::JoinHandle<String>) {
        let (endpoint, handle) = mock_server_sequence(vec![(response, status)]);
        let handle = thread::spawn(move || handle.join().unwrap().remove(0));
        (endpoint, handle)
    }

    fn json_request_body(request: &str) -> Value {
        let (_, body) = request
            .split_once("\r\n\r\n")
            .expect("HTTP request must contain a body");
        serde_json::from_str(body).unwrap()
    }

    fn test_provider(endpoint: String) -> OllamaProvider {
        OllamaProvider::with_options(
            endpoint,
            Some("qwen:latest".into()),
            Duration::from_secs(1),
            Duration::from_secs(2),
        )
        .unwrap()
    }

    fn raw_mock_server(parts: Vec<Vec<u8>>) -> (String, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let captured = read_http_request(&mut stream);
            for part in parts {
                let _ = io::Write::write_all(&mut stream, &part);
            }
            let _ = io::Write::flush(&mut stream);
            captured
        });
        (endpoint, handle)
    }

    fn sample_tools() -> Vec<ToolDefinition> {
        vec![
            ToolDefinition::new(
                "filesystem.read",
                "Read a bounded UTF-8 file from a workspace.",
                json!({
                    "type": "object",
                    "required": ["workspace_id", "path"],
                    "properties": {
                        "workspace_id": {"type": "string"},
                        "path": {"type": "string"}
                    },
                    "additionalProperties": false
                }),
            ),
            ToolDefinition::new(
                "filesystem.list",
                "List bounded workspace entries.",
                json!({
                    "type": "object",
                    "required": ["workspace_id"],
                    "properties": {"workspace_id": {"type": "string"}},
                    "additionalProperties": false
                }),
            ),
        ]
    }

    #[tokio::test]
    async fn lists_model_metadata_from_ollama() {
        let response = r#"{"models":[{"name":"qwen:latest","modified_at":"2026-01-02T03:04:05Z","size":123,"digest":"abc","details":{"format":"gguf","family":"qwen","families":["qwen"],"parameter_size":"7B","quantization_level":"Q4_K_M"}}]}"#;
        let (endpoint, server) = mock_server(response, "200 OK");
        let provider = OllamaProvider::with_options(
            endpoint,
            None,
            Duration::from_secs(1),
            Duration::from_secs(2),
        )
        .unwrap();
        let models = provider.models().await.unwrap();
        assert_eq!(models[0].name, "qwen:latest");
        assert_eq!(models[0].size, Some(123));
        assert_eq!(
            models[0]
                .details
                .as_ref()
                .unwrap()
                .parameter_size
                .as_deref(),
            Some("7B")
        );
        assert!(server.join().unwrap().starts_with("GET /api/tags "));
    }

    #[tokio::test]
    async fn chat_serializes_non_streaming_request_and_parses_assistant_content() {
        let (endpoint, server) = mock_server(
            r#"{"message":{"role":"assistant","content":"hello"},"done":true}"#,
            "200 OK",
        );
        let provider = OllamaProvider::with_options(
            endpoint,
            Some("qwen:latest".into()),
            Duration::from_secs(1),
            Duration::from_secs(2),
        )
        .unwrap();
        let answer = provider.chat(vec![ChatMessage::user("hi")]).await.unwrap();
        assert_eq!(answer, "hello");
        assert_eq!(
            provider.capabilities(),
            ProviderCapabilities {
                tool_calling: true,
                streaming: true,
            }
        );
        let request = server.join().unwrap();
        assert!(request.starts_with("POST /api/chat "));
        let body = json_request_body(&request);
        assert_eq!(body["model"], "qwen:latest");
        assert_eq!(body["stream"], false);
        assert_eq!(body["messages"], json!([{"role":"user","content":"hi"}]));
        assert!(body.get("tools").is_none());
        assert!(body["messages"][0].get("tool_calls").is_none());
        assert!(body["messages"][0].get("tool_name").is_none());
    }

    #[tokio::test]
    async fn tool_calling_round_trip_serializes_definitions_calls_and_results() {
        let responses = vec![
            (
                r#"{"message":{"role":"assistant","content":"","tool_calls":[{"id":"call_1","function":{"name":"filesystem.read","arguments":{"workspace_id":"workspace-1","path":"src/lib.rs"}}},{"function":{"name":"filesystem.list","arguments":"{\"workspace_id\":\"workspace-1\"}"}}]},"done":true}"#,
                "200 OK",
            ),
            (
                r#"{"message":{"role":"assistant","content":"done"},"done":true}"#,
                "200 OK",
            ),
        ];
        let (endpoint, server) = mock_server_sequence(responses);
        let provider = test_provider(endpoint);
        let tools = sample_tools();
        let mut messages = vec![
            ChatMessage::system("be concise"),
            ChatMessage::user("inspect the workspace"),
        ];

        let first = provider
            .chat_with_tools(messages.clone(), tools.clone())
            .await
            .unwrap();
        assert_eq!(first.content, "");
        assert_eq!(
            first.tool_calls,
            vec![
                ToolCall::new(
                    "filesystem.read",
                    json!({"workspace_id":"workspace-1","path":"src/lib.rs"})
                )
                .with_id("call_1"),
                ToolCall::new("filesystem.list", json!({"workspace_id":"workspace-1"})),
            ]
        );

        messages.push(ChatMessage::assistant_with_tools(
            first.content.clone(),
            first.tool_calls.clone(),
        ));
        messages.push(ChatMessage::tool_result_for_call(
            "call_1",
            "filesystem.read",
            "file contents",
        ));
        messages.push(ChatMessage::tool_result(
            "filesystem.list",
            "src/lib.rs\nsrc/main.rs",
        ));
        let second = provider.chat_with_tools(messages, tools).await.unwrap();
        assert_eq!(
            second,
            ChatResponse {
                content: "done".into(),
                tool_calls: Vec::new(),
            }
        );

        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].starts_with("POST /api/chat "));

        let first_body = json_request_body(&requests[0]);
        assert_eq!(first_body["model"], "qwen:latest");
        assert_eq!(first_body["stream"], false);
        assert_eq!(
            first_body["tools"],
            json!([
                {
                    "type": "function",
                    "function": {
                        "name": "filesystem.read",
                        "description": "Read a bounded UTF-8 file from a workspace.",
                        "parameters": {
                            "type": "object",
                            "required": ["workspace_id", "path"],
                            "properties": {
                                "workspace_id": {"type": "string"},
                                "path": {"type": "string"}
                            },
                            "additionalProperties": false
                        }
                    }
                },
                {
                    "type": "function",
                    "function": {
                        "name": "filesystem.list",
                        "description": "List bounded workspace entries.",
                        "parameters": {
                            "type": "object",
                            "required": ["workspace_id"],
                            "properties": {"workspace_id": {"type": "string"}},
                            "additionalProperties": false
                        }
                    }
                }
            ])
        );
        assert_eq!(
            first_body["messages"],
            json!([
                {"role": "system", "content": "be concise"},
                {"role": "user", "content": "inspect the workspace"}
            ])
        );

        let second_body = json_request_body(&requests[1]);
        assert_eq!(second_body["tools"], first_body["tools"]);
        assert_eq!(
            second_body["messages"],
            json!([
                {"role": "system", "content": "be concise"},
                {"role": "user", "content": "inspect the workspace"},
                {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [
                        {
                            "id": "call_1",
                            "function": {
                                "name": "filesystem.read",
                                "arguments": {
                                    "workspace_id": "workspace-1",
                                    "path": "src/lib.rs"
                                }
                            }
                        },
                        {
                            "function": {
                                "name": "filesystem.list",
                                "arguments": {"workspace_id": "workspace-1"}
                            }
                        }
                    ]
                },
                {
                    "role": "tool",
                    "content": "file contents",
                    "tool_name": "filesystem.read"
                },
                {
                    "role": "tool",
                    "content": "src/lib.rs\nsrc/main.rs",
                    "tool_name": "filesystem.list"
                }
            ])
        );
    }

    #[tokio::test]
    async fn tool_chat_with_empty_tools_remains_plain_chat() {
        let (endpoint, server) = mock_server(
            r#"{"message":{"role":"assistant","content":"plain"},"done":true}"#,
            "200 OK",
        );
        let provider = test_provider(endpoint);
        let response = provider
            .chat_with_tools(vec![ChatMessage::user("hi")], Vec::new())
            .await
            .unwrap();
        assert_eq!(
            response,
            ChatResponse {
                content: "plain".into(),
                tool_calls: Vec::new(),
            }
        );
        let body = json_request_body(&server.join().unwrap());
        assert!(body.get("tools").is_none());
    }

    #[tokio::test]
    async fn rejects_http_and_invalid_json_responses() {
        let (endpoint, server) = mock_server("{}", "500 Internal Server Error");
        let provider = OllamaProvider::with_options(
            endpoint,
            None,
            Duration::from_secs(1),
            Duration::from_secs(2),
        )
        .unwrap();
        assert!(matches!(
            provider.models().await,
            Err(ProviderError::HttpStatus(500))
        ));
        server.join().unwrap();

        let (endpoint, server) = mock_server("{bad", "200 OK");
        let provider = OllamaProvider::with_options(
            endpoint,
            None,
            Duration::from_secs(1),
            Duration::from_secs(2),
        )
        .unwrap();
        assert!(matches!(
            provider.models().await,
            Err(ProviderError::InvalidResponse)
        ));
        server.join().unwrap();
    }

    #[tokio::test]
    async fn tool_chat_rejects_malformed_responses_and_plain_chat_never_drops_tool_calls() {
        let malformed = [
            r#"{"message":{"role":"user","content":"wrong role"}}"#,
            r#"{"message":{"role":"assistant","content":"","tool_calls":[{"function":{"name":"filesystem.read","arguments":[]}}]}}"#,
            r#"{"message":{"role":"assistant","content":"","tool_calls":[{"function":{"name":"filesystem.read","arguments":"not-json"}}]}}"#,
            r#"{"message":{"role":"assistant","content":"","tool_calls":[{"function":{"arguments":{}}}]}}"#,
            r#"{"message":{"role":"assistant","content":"","tool_calls":[{"function":{"name":"bad name","arguments":{}}}]}}"#,
            r#"{"message":{"role":"assistant","content":42}}"#,
            r#"{"not_message":true}"#,
        ];
        let tools = sample_tools();
        for response in malformed {
            let (endpoint, server) = mock_server(response, "200 OK");
            let provider = test_provider(endpoint);
            let error = provider
                .chat_with_tools(vec![ChatMessage::user("hi")], tools.clone())
                .await
                .unwrap_err();
            assert!(
                matches!(error, ProviderError::InvalidResponse),
                "response: {response}, error: {error}"
            );
            server.join().unwrap();
        }

        let (endpoint, server) = mock_server(
            r#"{"message":{"role":"assistant","content":"","tool_calls":[{"function":{"name":"filesystem.read","arguments":{}}}]}}"#,
            "200 OK",
        );
        let provider = test_provider(endpoint);
        assert!(matches!(
            provider.chat(vec![ChatMessage::user("hi")]).await,
            Err(ProviderError::InvalidResponse)
        ));
        server.join().unwrap();
    }

    #[tokio::test]
    async fn tool_chat_preserves_provider_errors() {
        let tools = sample_tools();
        let (endpoint, server) = mock_server("{}", "500 Internal Server Error");
        let provider = test_provider(endpoint);
        assert!(matches!(
            provider
                .chat_with_tools(vec![ChatMessage::user("hi")], tools.clone())
                .await,
            Err(ProviderError::HttpStatus(500))
        ));
        server.join().unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_http_request(&mut stream);
            thread::sleep(Duration::from_millis(120));
        });
        let provider = OllamaProvider::with_options(
            endpoint,
            Some("qwen:latest".into()),
            Duration::from_secs(1),
            Duration::from_millis(30),
        )
        .unwrap();
        assert!(matches!(
            provider
                .chat_with_tools(vec![ChatMessage::user("hi")], tools)
                .await,
            Err(ProviderError::Timeout)
        ));
        server.join().unwrap();
    }

    #[tokio::test]
    async fn rejects_invalid_tool_definitions_and_messages_before_network_io() {
        let provider = OllamaProvider::with_options(
            "http://127.0.0.1:1",
            Some("qwen:latest".into()),
            Duration::from_millis(10),
            Duration::from_millis(10),
        )
        .unwrap();

        for name in [
            "settings.set",
            "limits.set",
            "permissions.set",
            "approval.respond",
            "workspace.register",
            "agent.start",
            "audit.list",
            "tools.list",
            "ollama.chat",
        ] {
            let error = provider
                .chat_with_tools(
                    vec![ChatMessage::user("hi")],
                    vec![ToolDefinition::new(name, "local", json!({"type":"object"}))],
                )
                .await
                .unwrap_err();
            assert!(
                matches!(error, ProviderError::InvalidRequest(_)),
                "reserved tool {name}: {error}"
            );
        }
        assert!(matches!(
            provider
                .chat_with_tools(
                    vec![ChatMessage::user("hi")],
                    vec![
                        ToolDefinition::new("filesystem.read", "one", json!({"type":"object"})),
                        ToolDefinition::new("filesystem.read", "two", json!({"type":"object"})),
                    ],
                )
                .await,
            Err(ProviderError::InvalidRequest(_))
        ));
        assert!(matches!(
            provider
                .chat_with_tools(
                    vec![ChatMessage::user("hi")],
                    vec![ToolDefinition::new(
                        "filesystem.read",
                        "bad schema",
                        json!([])
                    )],
                )
                .await,
            Err(ProviderError::InvalidRequest(_))
        ));

        let invalid_messages = [
            ChatMessage {
                role: ChatRole::Tool,
                content: "missing tool name".into(),
                tool_calls: Vec::new(),
                tool_call_id: None,
                tool_name: None,
            },
            ChatMessage::assistant_with_tools(
                "",
                vec![ToolCall::new("filesystem.read", json!([]))],
            ),
            ChatMessage {
                role: ChatRole::User,
                content: "unexpected tool name".into(),
                tool_calls: Vec::new(),
                tool_call_id: None,
                tool_name: Some("filesystem.read".into()),
            },
        ];
        for message in invalid_messages {
            let error = provider
                .chat_with_tools(vec![message], Vec::new())
                .await
                .unwrap_err();
            assert!(matches!(error, ProviderError::InvalidRequest(_)), "{error}");
        }
    }

    struct PlainOnlyProvider;

    #[async_trait::async_trait]
    impl Provider for PlainOnlyProvider {
        fn info(&self) -> ProviderInfo {
            ProviderInfo {
                id: "plain".into(),
                name: "Plain".into(),
            }
        }

        async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
            Ok(Vec::new())
        }

        fn select_model(&self, _model: String) -> Result<(), ProviderError> {
            Ok(())
        }

        fn selected_model(&self) -> Option<String> {
            None
        }

        async fn chat(&self, _messages: Vec<ChatMessage>) -> Result<String, ProviderError> {
            Ok("plain".into())
        }
    }

    #[tokio::test]
    async fn provider_default_capabilities_fail_closed_for_tool_calling() {
        let provider = PlainOnlyProvider;
        assert_eq!(provider.capabilities(), ProviderCapabilities::default());
        assert!(!provider.capabilities().tool_calling);
        assert!(!provider.capabilities().streaming);
        assert_eq!(
            provider.chat(vec![ChatMessage::user("hi")]).await.unwrap(),
            "plain"
        );
        let error = provider
            .chat_with_tools(
                vec![ChatMessage::user("hi")],
                vec![ToolDefinition::new(
                    "filesystem.read",
                    "read",
                    json!({"type":"object"}),
                )],
            )
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            ProviderError::UnsupportedCapability("tool calling")
        ));
        let error = match provider
            .chat_stream(vec![ChatMessage::user("hi")], Vec::new())
            .await
        {
            Ok(_) => panic!("plain provider unexpectedly streamed"),
            Err(error) => error,
        };
        assert!(matches!(
            error,
            ProviderError::UnsupportedCapability("chat streaming")
        ));
    }

    #[tokio::test]
    async fn request_timeout_is_reported() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (_stream, _) = listener.accept().unwrap();
            thread::sleep(Duration::from_millis(120));
        });
        let provider = OllamaProvider::with_options(
            endpoint,
            None,
            Duration::from_secs(1),
            Duration::from_millis(30),
        )
        .unwrap();
        assert!(matches!(
            provider.models().await,
            Err(ProviderError::Timeout)
        ));
        server.join().unwrap();
    }

    #[tokio::test]
    async fn connection_failure_is_reported_as_unavailable() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let provider = OllamaProvider::with_options(
            endpoint,
            None,
            Duration::from_millis(100),
            Duration::from_secs(1),
        )
        .unwrap();
        assert!(matches!(
            provider.models().await,
            Err(ProviderError::Unavailable)
        ));
    }

    #[tokio::test]
    async fn rejects_declared_oversized_response_without_waiting_for_body() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_http_request(&mut stream);
            io::Write::write_all(
                &mut stream,
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 65\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
            io::Write::flush(&mut stream).unwrap();
            let _ = release_rx.recv();
        });

        let mut provider = test_provider(endpoint);
        provider.response_body_limit = 64;
        let started = std::time::Instant::now();
        assert!(matches!(
            provider.models().await,
            Err(ProviderError::InvalidResponse)
        ));
        assert!(started.elapsed() < Duration::from_secs(1));
        release_tx.send(()).unwrap();
        server.join().unwrap();
    }

    #[tokio::test]
    async fn rejects_streamed_oversized_response_bodies_for_models_and_chat() {
        let header =
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n"
                .to_vec();
        let oversized = vec![b'x'; 65];
        for chat in [false, true] {
            let (endpoint, server) = raw_mock_server(vec![header.clone(), oversized.clone()]);
            let mut provider = test_provider(endpoint);
            provider.response_body_limit = 64;
            let error = if chat {
                provider
                    .chat(vec![ChatMessage::user("hi")])
                    .await
                    .unwrap_err()
            } else {
                provider.models().await.unwrap_err()
            };
            assert!(
                matches!(error, ProviderError::InvalidResponse),
                "chat={chat}: {error}"
            );
            server.join().unwrap();
        }
    }

    #[tokio::test]
    async fn rejects_chunked_oversized_response_bodies_for_models_and_chat() {
        let mut parts = vec![
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec(),
        ];
        let chunk = vec![b'a'; 40];
        parts.push(format!("{:x}\r\n", chunk.len()).into_bytes());
        parts.push(chunk.clone());
        parts.push(b"\r\n".to_vec());
        parts.push(format!("{:x}\r\n", chunk.len()).into_bytes());
        parts.push(chunk);
        parts.push(b"\r\n".to_vec());
        parts.push(b"0\r\n\r\n".to_vec());
        for chat in [false, true] {
            let (endpoint, server) = raw_mock_server(parts.clone());
            let mut provider = test_provider(endpoint);
            provider.response_body_limit = 64;
            let error = if chat {
                provider
                    .chat(vec![ChatMessage::user("hi")])
                    .await
                    .unwrap_err()
            } else {
                provider.models().await.unwrap_err()
            };
            assert!(
                matches!(error, ProviderError::InvalidResponse),
                "chat={chat}: {error}"
            );
            server.join().unwrap();
        }
    }

    #[tokio::test]
    async fn accepts_exact_response_body_limit_and_rejects_one_byte_over() {
        let body = br#"{"message":{"role":"assistant","content":"ok"}}"#.to_vec();
        let exact_limit = body.len();
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );

        let (endpoint, server) = raw_mock_server(vec![head.as_bytes().to_vec(), body.clone()]);
        let mut provider = test_provider(endpoint);
        provider.response_body_limit = exact_limit;
        assert_eq!(
            provider.chat(vec![ChatMessage::user("hi")]).await.unwrap(),
            "ok"
        );
        server.join().unwrap();

        let (endpoint, server) = raw_mock_server(vec![head.into_bytes(), body]);
        let mut provider = test_provider(endpoint);
        provider.response_body_limit = exact_limit - 1;
        assert!(matches!(
            provider.chat(vec![ChatMessage::user("hi")]).await,
            Err(ProviderError::InvalidResponse)
        ));
        server.join().unwrap();
    }

    fn write_http_chunk(stream: &mut TcpStream, data: &[u8]) {
        io::Write::write_all(stream, format!("{:x}\r\n", data.len()).as_bytes()).unwrap();
        io::Write::write_all(stream, data).unwrap();
        io::Write::write_all(stream, b"\r\n").unwrap();
        io::Write::flush(stream).unwrap();
    }

    const STREAM_HEADERS: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";

    #[tokio::test]
    async fn streaming_chat_forwards_deltas_before_completion_and_returns_final_response() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_http_request(&mut stream);
            io::Write::write_all(&mut stream, STREAM_HEADERS).unwrap();
            write_http_chunk(
                &mut stream,
                b"{\"message\":{\"role\":\"assistant\",\"content\":\"Hel\"},\"done\":false}\n",
            );
            if release_rx.recv_timeout(Duration::from_secs(2)).is_err() {
                return request;
            }
            write_http_chunk(
                &mut stream,
                b"{\"message\":{\"role\":\"assistant\",\"content\":\"lo \"},\"done\":false}\n{\"message\":{\"role\":\"assistant\",\"content\":\"world\"},\"done\":true}\n",
            );
            io::Write::write_all(&mut stream, b"0\r\n\r\n").unwrap();
            io::Write::flush(&mut stream).unwrap();
            request
        });

        let provider = test_provider(endpoint);
        assert_eq!(
            provider.capabilities(),
            ProviderCapabilities {
                tool_calling: true,
                streaming: true,
            }
        );
        let mut stream = provider
            .chat_stream(vec![ChatMessage::user("hi")], Vec::new())
            .await
            .unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), stream.next_event())
                .await
                .expect("first delta must arrive before the response completes")
                .unwrap(),
            Some(ChatStreamEvent::Delta("Hel".into()))
        );
        release_tx.send(()).unwrap();
        assert_eq!(
            stream.next_event().await.unwrap(),
            Some(ChatStreamEvent::Delta("lo ".into()))
        );
        assert_eq!(
            stream.next_event().await.unwrap(),
            Some(ChatStreamEvent::Delta("world".into()))
        );
        assert_eq!(stream.next_event().await.unwrap(), None);
        assert_eq!(
            stream.response().unwrap(),
            ChatResponse {
                content: "Hello world".into(),
                tool_calls: Vec::new(),
            }
        );

        let request = server.join().unwrap();
        assert!(request.starts_with("POST /api/chat "));
        let body = json_request_body(&request);
        assert_eq!(body["stream"], true);
        assert_eq!(body["messages"], json!([{"role":"user","content":"hi"}]));
        assert!(body.get("tools").is_none());
    }

    #[tokio::test]
    async fn streaming_chat_emits_tool_calls_and_validates_plain_chat() {
        let response = concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nConnection: close\r\n\r\n",
            "{\"message\":{\"role\":\"assistant\",\"content\":\"checking \"},\"done\":false}\n",
            "{\"message\":{\"role\":\"assistant\",\"content\":\"\",\"tool_calls\":[{\"id\":\"call_1\",\"function\":{\"name\":\"filesystem.read\",\"arguments\":\"{\\\"workspace_id\\\":\\\"w\\\",\\\"path\\\":\\\"a\\\"}\"}}]},\"done\":true}\n"
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_http_request(&mut stream);
            io::Write::write_all(&mut stream, response.as_bytes()).unwrap();
            request
        });
        let provider = test_provider(endpoint);
        let tools = sample_tools();
        let mut stream = provider
            .chat_stream(vec![ChatMessage::user("inspect")], tools)
            .await
            .unwrap();
        assert_eq!(
            stream.next_event().await.unwrap(),
            Some(ChatStreamEvent::Delta("checking ".into()))
        );
        let expected_call =
            ToolCall::new("filesystem.read", json!({"workspace_id":"w","path":"a"}))
                .with_id("call_1");
        assert_eq!(
            stream.next_event().await.unwrap(),
            Some(ChatStreamEvent::ToolCalls(vec![expected_call.clone()]))
        );
        assert_eq!(stream.next_event().await.unwrap(), None);
        assert_eq!(
            stream.response().unwrap(),
            ChatResponse {
                content: "checking ".into(),
                tool_calls: vec![expected_call],
            }
        );
        let request = server.join().unwrap();
        let body = json_request_body(&request);
        assert_eq!(body["stream"], true);
        assert_eq!(body["tools"].as_array().unwrap().len(), 2);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_http_request(&mut stream);
            io::Write::write_all(
                &mut stream,
                b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{\"message\":{\"role\":\"assistant\",\"content\":\"\",\"tool_calls\":[{\"function\":{\"name\":\"filesystem.read\",\"arguments\":{}}}]},\"done\":true}\n",
            )
            .unwrap();
        });
        let provider = test_provider(endpoint);
        let mut stream = provider
            .chat_stream(vec![ChatMessage::user("hi")], Vec::new())
            .await
            .unwrap();
        assert!(matches!(
            stream.next_event().await,
            Err(ProviderError::InvalidResponse)
        ));
        server.join().unwrap();
    }

    #[tokio::test]
    async fn streaming_chat_rejects_incomplete_and_malformed_responses() {
        for body in [
            "{\"message\":{\"role\":\"assistant\",\"content\":\"partial\"},\"done\":false}\n",
            "not-json\n",
            "{\"message\":{\"role\":\"user\",\"content\":\"wrong role\"},\"done\":true}\n",
            "{\"message\":{\"role\":\"assistant\",\"content\":\"missing done\"}}\n",
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let endpoint = format!("http://{}", listener.local_addr().unwrap());
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = read_http_request(&mut stream);
                io::Write::write_all(
                    &mut stream,
                    format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{body}").as_bytes(),
                )
                .unwrap();
            });
            let provider = test_provider(endpoint);
            let mut stream = provider
                .chat_stream(vec![ChatMessage::user("hi")], Vec::new())
                .await
                .unwrap();
            let mut error = None;
            while let Ok(Some(_)) = stream.next_event().await {}
            // A second call after the content event reaches the incomplete or
            // malformed terminator.
            if let Err(found) = stream.next_event().await {
                error = Some(found);
            }
            assert!(
                matches!(error, Some(ProviderError::InvalidResponse)),
                "body {body:?} unexpectedly completed"
            );
            assert!(matches!(
                stream.response(),
                Err(ProviderError::InvalidResponse)
            ));
            server.join().unwrap();
        }
    }

    #[tokio::test]
    async fn streaming_chat_rejects_declared_and_chunked_oversized_bodies() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_http_request(&mut stream);
            io::Write::write_all(
                &mut stream,
                b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nContent-Length: 65\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
            io::Write::flush(&mut stream).unwrap();
            let _ = release_rx.recv();
        });
        let mut provider = test_provider(endpoint);
        provider.response_body_limit = 64;
        let started = std::time::Instant::now();
        let error = match provider
            .chat_stream(vec![ChatMessage::user("hi")], Vec::new())
            .await
        {
            Ok(_) => panic!("declared oversized stream was accepted"),
            Err(error) => error,
        };
        assert!(matches!(error, ProviderError::InvalidResponse));
        assert!(started.elapsed() < Duration::from_secs(1));
        release_tx.send(()).unwrap();
        server.join().unwrap();

        let chunk_a = vec![b'a'; 40];
        let chunk_b = vec![b'b'; 40];
        let mut parts = vec![STREAM_HEADERS.to_vec()];
        for chunk in [&chunk_a, &chunk_b] {
            parts.push(format!("{:x}\r\n", chunk.len()).into_bytes());
            parts.push(chunk.clone());
            parts.push(b"\r\n".to_vec());
        }
        parts.push(b"0\r\n\r\n".to_vec());
        let (endpoint, server) = raw_mock_server(parts);
        let mut provider = test_provider(endpoint);
        provider.response_body_limit = 64;
        let mut stream = provider
            .chat_stream(vec![ChatMessage::user("hi")], Vec::new())
            .await
            .unwrap();
        assert!(matches!(
            stream.next_event().await,
            Err(ProviderError::InvalidResponse)
        ));
        server.join().unwrap();
    }

    #[test]
    fn provider_body_limit_is_bounded() {
        assert_eq!(MAX_RESPONSE_BODY_BYTES, 16 * 1024 * 1024);
    }
}
