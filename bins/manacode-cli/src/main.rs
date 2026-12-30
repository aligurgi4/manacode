//! Command-line client for MANACODE settings and experimental Ollama access.

use clap::{Parser, Subcommand};
use manacode_core::{ApprovalPolicy, LimitProfile, ResourceLimits};
use manacode_ipc::{AgentEvent, ApprovalPrompt, ChatStreamNotification};
use nix::{
    errno::Errno,
    poll::{poll, PollFd, PollFlags, PollTimeout},
    sys::socket::{
        connect as unix_connect, getsockopt, socket, sockopt::SocketError, AddressFamily, SockFlag,
        SockType, UnixAddr,
    },
};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    env,
    io::{self, Read, Write},
    net::Shutdown,
    os::fd::{AsFd, AsRawFd, OwnedFd},
    os::unix::net::UnixStream,
    path::PathBuf,
    process::ExitCode,
    sync::{
        atomic::{AtomicBool, Ordering as AtomicOrdering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

mod tui;

const REQUEST_ID: u64 = 1;
const MAX_RESPONSE_BYTES: u64 = 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);
const CHAT_RESPONSE_TIMEOUT: Duration = Duration::from_secs(190);
const AGENT_RESPONSE_TIMEOUT: Duration = Duration::from_secs(190);

/// Command-line client for MANACODE.
#[derive(Debug, Parser)]
#[command(name = "manacode-cli", version, about = "MANACODE command-line client")]
struct Cli {
    /// Override the daemon socket path.
    #[arg(long, global = true)]
    socket: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Settings management commands.
    Settings {
        #[command(subcommand)]
        command: SettingsCommand,
    },
    /// Show or change daemon resource limits.
    Limits {
        #[command(subcommand)]
        command: Option<LimitsCommand>,
    },
    /// Experimental commands for the daemon-managed local Ollama provider.
    Ollama {
        #[command(subcommand)]
        command: OllamaCommand,
    },
    /// Run a bounded agent session against a registered workspace.
    Agent {
        #[command(subcommand)]
        command: AgentCommand,
    },
    /// Show or update the local permission policy.
    Permissions {
        #[command(subcommand)]
        command: PermissionsCommand,
    },
    /// Inspect persistent local audit events.
    Audit {
        #[command(subcommand)]
        command: AuditCommand,
    },
    /// Start an interactive chat session through the MANACODE daemon.
    Chat,
}

#[derive(Debug, Subcommand)]
enum AgentCommand {
    /// Start an agent session and stream its events and local approval prompts.
    Run {
        /// Registered workspace identifier from workspace.register/list.
        #[arg(long = "workspace-id")]
        workspace_id: String,
        /// Prompt to submit to the agent session.
        #[arg(long)]
        prompt: String,
        /// Optional caller-selected session identifier.
        #[arg(long = "session-id")]
        session_id: Option<String>,
        /// Non-interactive approval decision for mutating or command tool calls.
        #[arg(long, value_parser = ["approve", "deny"])]
        approval: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum PermissionsCommand {
    /// Display the persisted permission policy.
    Show,
    /// Replace the persisted permission policy.
    Set {
        /// Policy for workspace file mutations.
        #[arg(long = "file-write", value_parser = ["deny", "ask", "allow_session", "allow"])]
        file_write: String,
        /// Policy for command execution.
        #[arg(long, value_parser = ["deny", "ask", "allow_session", "allow"])]
        command: String,
    },
}

#[derive(Debug, Subcommand)]
enum AuditCommand {
    /// List persistent audit events in ascending id order.
    List {
        /// Only return events for this agent session.
        #[arg(long = "session-id")]
        session_id: Option<String>,
        /// Only return events with an id greater than this cursor.
        #[arg(long = "after-id")]
        after_id: Option<i64>,
        /// Maximum number of events to return (1..=500).
        #[arg(long)]
        limit: Option<usize>,
    },
}

#[derive(Debug, Subcommand)]
enum LimitsCommand {
    /// Display the current profile and effective limits.
    Show,
    /// Use conservative resource limits.
    Low,
    /// Use balanced default resource limits.
    Balanced,
    /// Use higher-concurrency resource limits within hard caps.
    High,
    /// Restore balanced defaults.
    Reset,
    /// Apply user-defined overrides as KEY=VALUE pairs.
    Custom {
        #[arg(required = true, value_name = "KEY=VALUE")]
        overrides: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
enum OllamaCommand {
    /// Check connectivity by listing locally installed models.
    Check,
    /// List locally installed Ollama models.
    Models,
    /// Select the model used by subsequent chat requests.
    Select { model: String },
    /// Send a one-message test chat request.
    Chat { message: String },
}

#[derive(Debug, Subcommand)]
enum SettingsCommand {
    /// List all settings.
    List,
    /// Read a setting by key.
    Get { key: String },
    /// Create or replace a setting. VALUE must be valid JSON.
    Set { key: String, value: String },
    /// Delete a setting by key.
    Delete { key: String },
}

fn socket_path(override_path: Option<PathBuf>) -> Result<PathBuf, String> {
    manacode_ipc::resolve_socket_path(
        override_path,
        env::var_os("MANACODE_SOCKET"),
        env::var_os("XDG_STATE_HOME"),
        env::var_os("HOME"),
    )
    .map_err(|error| error.to_string())
}

fn make_request(command: SettingsCommand) -> Result<Value, String> {
    let (method, params) = match command {
        SettingsCommand::List => ("settings.list", json!({})),
        SettingsCommand::Get { key } => ("settings.get", json!({"key": key})),
        SettingsCommand::Set { key, value } => {
            let value: Value = serde_json::from_str(&value)
                .map_err(|error| format!("VALUE must be valid JSON: {error}"))?;
            ("settings.set", json!({"key": key, "value": value}))
        }
        SettingsCommand::Delete { key } => ("settings.delete", json!({"key": key})),
    };
    Ok(json!({"jsonrpc":"2.0","id":REQUEST_ID,"method":method,"params":params}))
}

fn make_ollama_request(command: OllamaCommand) -> Value {
    let (method, params) = match command {
        OllamaCommand::Check | OllamaCommand::Models => ("ollama.models", json!({})),
        OllamaCommand::Select { model } => ("ollama.select_model", json!({"model": model})),
        OllamaCommand::Chat { message } => (
            "ollama.chat",
            json!({"messages":[{"role":"user","content":message}]}),
        ),
    };
    json!({"jsonrpc":"2.0","id":REQUEST_ID,"method":method,"params":params})
}

fn make_limits_get_request() -> Value {
    json!({"jsonrpc":"2.0","id":REQUEST_ID,"method":"limits.get","params":{}})
}

fn make_limits_profile_request(profile: LimitProfile) -> Value {
    json!({
        "jsonrpc":"2.0",
        "id":REQUEST_ID,
        "method":"limits.set",
        "params":{"profile":profile.as_str()}
    })
}

fn make_limits_custom_request(limits: ResourceLimits) -> Value {
    json!({
        "jsonrpc":"2.0",
        "id":REQUEST_ID,
        "method":"limits.set",
        "params":{"profile":"custom","custom":limits}
    })
}

fn make_agent_run_request(workspace_id: &str, prompt: &str, session_id: Option<&str>) -> Value {
    let mut params = json!({"workspace_id": workspace_id, "prompt": prompt});
    if let Some(session_id) = session_id {
        params["session_id"] = json!(session_id);
    }
    json!({
        "jsonrpc":"2.0",
        "id":REQUEST_ID,
        "method":manacode_ipc::AGENT_RUN_METHOD,
        "params":params
    })
}

fn make_approval_respond_request(id: Value, approval: &ApprovalPrompt, decision: &str) -> Value {
    json!({
        "jsonrpc":"2.0",
        "id":id,
        "method":manacode_ipc::APPROVAL_RESPOND_METHOD,
        "params":{
            "approval_id":approval.approval_id,
            "request_hash":approval.request_hash,
            "decision":decision
        }
    })
}

fn make_permissions_get_request() -> Value {
    json!({
        "jsonrpc":"2.0",
        "id":REQUEST_ID,
        "method":manacode_ipc::PERMISSIONS_GET_METHOD,
        "params":{}
    })
}

fn make_permissions_set_request(file_write: ApprovalPolicy, command: ApprovalPolicy) -> Value {
    json!({
        "jsonrpc":"2.0",
        "id":REQUEST_ID,
        "method":manacode_ipc::PERMISSIONS_SET_METHOD,
        "params":{"file_write":file_write.as_str(),"command":command.as_str()}
    })
}

fn make_audit_list_request(
    session_id: Option<&str>,
    after_id: Option<i64>,
    limit: Option<usize>,
) -> Value {
    let mut params = serde_json::Map::new();
    if let Some(session_id) = session_id {
        params.insert("session_id".into(), json!(session_id));
    }
    if let Some(after_id) = after_id {
        params.insert("after_id".into(), json!(after_id));
    }
    if let Some(limit) = limit {
        params.insert("limit".into(), json!(limit));
    }
    json!({
        "jsonrpc":"2.0",
        "id":REQUEST_ID,
        "method":manacode_ipc::AUDIT_LIST_METHOD,
        "params":Value::Object(params)
    })
}

fn parse_approval_policy(value: &str) -> Result<ApprovalPolicy, String> {
    ApprovalPolicy::parse(value).ok_or_else(|| {
        format!("invalid permission policy '{value}': expected deny, ask, allow_session, or allow")
    })
}

fn parse_limits_status_limits(value: &Value) -> Result<ResourceLimits, String> {
    let limits = value
        .get("limits")
        .ok_or_else(|| "daemon returned a limits response without effective limits".to_owned())?;
    serde_json::from_value(limits.clone())
        .map_err(|error| format!("daemon returned invalid effective limits: {error}"))
}

/// Parses `key=value` overrides over a full base limits snapshot and validates
/// the resulting configuration against the same hard caps as the daemon.
fn parse_limit_overrides(base: ResourceLimits, overrides: &str) -> Result<ResourceLimits, String> {
    let mut value =
        serde_json::to_value(base).map_err(|error| format!("invalid base limits: {error}"))?;
    let object = value
        .as_object_mut()
        .ok_or_else(|| "invalid base limits".to_owned())?;
    let mut count = 0;
    for token in overrides.split(|character: char| character.is_whitespace() || character == ',') {
        if token.is_empty() {
            continue;
        }
        count += 1;
        let (key, raw) = token
            .split_once('=')
            .ok_or_else(|| format!("invalid override '{token}': expected KEY=VALUE"))?;
        if key.is_empty() || raw.is_empty() {
            return Err(format!("invalid override '{token}': expected KEY=VALUE"));
        }
        let parsed = raw
            .parse::<u64>()
            .map_err(|_| format!("invalid value for {key}: {raw}"))?;
        let slot = object
            .get_mut(key)
            .ok_or_else(|| format!("unknown limit '{key}'"))?;
        *slot = json!(parsed);
    }
    if count == 0 {
        return Err("provide at least one KEY=VALUE override".to_owned());
    }
    let limits: ResourceLimits =
        serde_json::from_value(value).map_err(|error| format!("invalid limits value: {error}"))?;
    limits
        .validate()
        .map_err(|error| format!("invalid limits: {error}"))
}

fn format_limits_status(value: &Value) -> String {
    let profile = value
        .get("profile")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let mut lines = vec![format!("Limits profile: {profile}")];
    if let Some(limits) = value.get("limits").and_then(Value::as_object) {
        for (key, setting) in limits {
            lines.push(format!("  {key}: {setting}"));
        }
    }
    lines.join("\n")
}

#[derive(Debug, PartialEq, Eq)]
enum LimitsInput {
    Show,
    Profile(LimitProfile),
    Reset,
    Custom(String),
}

fn parse_limits_input(rest: &str) -> Option<LimitsInput> {
    let rest = rest.trim();
    match rest {
        "" => Some(LimitsInput::Show),
        "low" => Some(LimitsInput::Profile(LimitProfile::Low)),
        "balanced" => Some(LimitsInput::Profile(LimitProfile::Balanced)),
        "high" => Some(LimitsInput::Profile(LimitProfile::High)),
        "reset" => Some(LimitsInput::Reset),
        "custom" => Some(LimitsInput::Custom(String::new())),
        _ => rest.strip_prefix("custom").and_then(|overrides| {
            overrides
                .strip_prefix(char::is_whitespace)
                .map(|overrides| LimitsInput::Custom(overrides.trim().to_owned()))
        }),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ChatCommand {
    Help,
    Model(Option<String>),
    Models,
    Limits(LimitsInput),
    Workspace(Option<String>),
    Permissions(Option<Vec<String>>),
    Agent(String),
    Clear,
    Exit,
    Message(String),
    Unknown(String),
}

#[derive(Debug, Default)]
struct Conversation {
    model: Option<String>,
    history: Vec<Value>,
}

impl Conversation {
    fn pending_turn(&self, user_message: &str) -> Vec<Value> {
        let mut messages = self.history.clone();
        messages.push(json!({"role":"user","content":user_message}));
        messages
    }

    fn accept_response(&mut self, pending: Vec<Value>, assistant_message: &str) {
        self.history = pending;
        self.history
            .push(json!({"role":"assistant","content":assistant_message}));
    }
}

fn command_rest<'a>(input: &'a str, command: &str) -> Option<&'a str> {
    let rest = input.strip_prefix(command)?;
    if rest.is_empty() {
        Some("")
    } else if rest.starts_with(char::is_whitespace) {
        Some(rest.trim())
    } else {
        None
    }
}

fn parse_chat_input(input: &str) -> ChatCommand {
    let input = input.trim();
    if !input.starts_with('/') {
        return ChatCommand::Message(input.to_owned());
    }
    if let Some(rest) = command_rest(input, "/workspace") {
        return ChatCommand::Workspace((!rest.is_empty()).then(|| rest.to_owned()));
    }
    if let Some(rest) = command_rest(input, "/permissions") {
        let args = rest
            .split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        return ChatCommand::Permissions((!args.is_empty()).then_some(args));
    }
    if let Some(rest) = command_rest(input, "/agent") {
        return ChatCommand::Agent(rest.to_owned());
    }
    let mut words = input.split_whitespace();
    match words.next().unwrap_or_default() {
        "/help" if words.next().is_none() => ChatCommand::Help,
        "/model" => ChatCommand::Model(words.next().map(str::to_owned)),
        "/models" if words.next().is_none() => ChatCommand::Models,
        "/limits" => parse_limits_input(input.strip_prefix("/limits").unwrap_or_default())
            .map(ChatCommand::Limits)
            .unwrap_or_else(|| ChatCommand::Unknown(input.to_owned())),
        "/clear" if words.next().is_none() => ChatCommand::Clear,
        "/exit" if words.next().is_none() => ChatCommand::Exit,
        _ if input.starts_with('/') => ChatCommand::Unknown(input.to_owned()),
        _ => ChatCommand::Message(input.to_owned()),
    }
}

fn make_chat_stream_request(messages: &[Value]) -> Value {
    json!({
        "jsonrpc":"2.0",
        "id":REQUEST_ID,
        "method":manacode_ipc::CHAT_STREAM_METHOD,
        "params":{"messages":messages}
    })
}

#[derive(Debug, PartialEq, Eq)]
struct ChatStreamResult {
    content: String,
}

/// Cooperative cancellation handle for one in-flight streaming chat request.
///
/// The handle records the cancellation flag and holds a clone of the active
/// stream socket so another thread can shut it down and wake a blocked read.
#[derive(Debug, Clone, Default)]
struct ChatCancellation {
    cancelled: Arc<AtomicBool>,
    stream: Arc<Mutex<Option<UnixStream>>>,
}

impl ChatCancellation {
    fn new() -> Self {
        Self::default()
    }

    fn cancel(&self) {
        self.cancelled.store(true, AtomicOrdering::SeqCst);
        let guard = self
            .stream
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(stream) = guard.as_ref() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(AtomicOrdering::SeqCst)
    }

    fn attach(&self, stream: &UnixStream) -> Result<(), String> {
        let cloned = stream
            .try_clone()
            .map_err(|error| format!("could not prepare chat cancellation: {error}"))?;
        if self.is_cancelled() {
            let _ = cloned.shutdown(Shutdown::Both);
            return Err("chat cancelled".to_owned());
        }
        let mut guard = self
            .stream
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(cloned);
        if self.is_cancelled() {
            if let Some(stream) = guard.take() {
                let _ = stream.shutdown(Shutdown::Both);
            }
            return Err("chat cancelled".to_owned());
        }
        Ok(())
    }

    fn detach(&self) {
        let mut guard = self
            .stream
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = None;
    }
}

fn stream_chat_rpc<F>(
    path: PathBuf,
    request: Value,
    timeout: Duration,
    cancellation: &ChatCancellation,
    on_notification: F,
) -> Result<ChatStreamResult, String>
where
    F: FnMut(&ChatStreamNotification),
{
    if cancellation.is_cancelled() {
        return Err("chat cancelled".to_owned());
    }
    let mut stream = connect(path)?;
    if cancellation.is_cancelled() {
        return Err("chat cancelled".to_owned());
    }
    cancellation.attach(&stream)?;
    let request_id = request.get("id").cloned().unwrap_or(Value::Null);
    let write_result = stream
        .set_write_timeout(Some(RESPONSE_TIMEOUT))
        .map_err(|error| format!("could not set daemon write timeout: {error}"))
        .and_then(|()| {
            serde_json::to_writer(&mut stream, &request).map_err(|error| error.to_string())?;
            stream.write_all(b"\n").map_err(|error| error.to_string())
        });
    let result = match write_result {
        Ok(()) => read_chat_stream(&mut stream, &request_id, timeout, on_notification),
        Err(error) => Err(error),
    };
    cancellation.detach();
    match result {
        Err(_) if cancellation.is_cancelled() => Err("chat cancelled".to_owned()),
        other => other,
    }
}

fn read_chat_stream<F>(
    stream: &mut UnixStream,
    expected_request_id: &Value,
    timeout: Duration,
    mut on_notification: F,
) -> Result<ChatStreamResult, String>
where
    F: FnMut(&ChatStreamNotification),
{
    let deadline = Instant::now() + timeout;
    let mut buffer: Vec<u8> = Vec::new();
    let mut read_chunk = [0_u8; 8192];
    let mut total_bytes: u64 = 0;
    let mut content = String::new();

    loop {
        while let Some(newline) = buffer.iter().position(|byte| *byte == b'\n') {
            let mut line: Vec<u8> = buffer.drain(..=newline).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            if line.is_empty() {
                return Err("daemon returned an empty response".to_owned());
            }
            let frame: Value = serde_json::from_slice(&line)
                .map_err(|error| format!("malformed daemon response: {error}"))?;
            if let Some(notification) =
                manacode_ipc::parse_chat_stream_notification(&frame, expected_request_id)?
            {
                if let ChatStreamNotification::Delta(delta) = &notification {
                    content
                        .try_reserve(delta.len())
                        .map_err(|_| "daemon response exceeds the size limit".to_owned())?;
                    content.push_str(delta);
                }
                on_notification(&notification);
                continue;
            }
            let result = parse_response_for_id(&line, expected_request_id)?;
            let done = result.as_object().is_some_and(|object| {
                object.len() == 1 && object.get("done") == Some(&json!(true))
            });
            if !done {
                return Err("daemon returned an invalid chat stream terminator".to_owned());
            }
            if buffer.iter().any(|byte| !byte.is_ascii_whitespace()) {
                return Err("daemon sent data after the chat stream completed".to_owned());
            }
            return Ok(ChatStreamResult { content });
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("timed out waiting for daemon response".to_owned());
        }
        stream
            .set_read_timeout(Some(remaining))
            .map_err(|error| format!("could not set daemon response timeout: {error}"))?;
        let read = match stream.read(&mut read_chunk) {
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return Err("timed out waiting for daemon response".to_owned());
            }
            Err(error) => return Err(error.to_string()),
        };
        if read == 0 {
            if buffer.iter().any(|byte| !byte.is_ascii_whitespace()) {
                return Err(
                    "daemon closed the connection before a stream frame completed".to_owned(),
                );
            }
            return Err(
                "daemon closed the connection before the chat response completed".to_owned(),
            );
        }
        total_bytes = total_bytes
            .checked_add(read as u64)
            .ok_or_else(|| "daemon response exceeds the size limit".to_owned())?;
        if total_bytes > MAX_RESPONSE_BYTES {
            return Err("daemon response exceeds the size limit".to_owned());
        }
        buffer.extend_from_slice(&read_chunk[..read]);
    }
}

#[derive(Debug, PartialEq, Eq)]
struct AgentStreamResult {
    session_id: String,
    steps: u64,
    state: String,
    content: String,
}

struct AgentStreamFramer {
    buffer: Vec<u8>,
    total_bytes: u64,
    deadline: Instant,
}

impl AgentStreamFramer {
    fn new(timeout: Duration) -> Self {
        Self {
            buffer: Vec::new(),
            total_bytes: 0,
            deadline: Instant::now() + timeout,
        }
    }

    fn next_frame(&mut self, stream: &mut UnixStream) -> Result<Value, String> {
        loop {
            if let Some(newline) = self.buffer.iter().position(|byte| *byte == b'\n') {
                let mut line: Vec<u8> = self.buffer.drain(..=newline).collect();
                line.pop();
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                if line.is_empty() {
                    return Err("daemon returned an empty response".to_owned());
                }
                return serde_json::from_slice(&line)
                    .map_err(|error| format!("malformed daemon response: {error}"));
            }
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("timed out waiting for daemon response".to_owned());
            }
            stream
                .set_read_timeout(Some(remaining))
                .map_err(|error| format!("could not set daemon response timeout: {error}"))?;
            let mut chunk = [0_u8; 8192];
            let read = match stream.read(&mut chunk) {
                Ok(0) => {
                    if self.buffer.iter().any(|byte| !byte.is_ascii_whitespace()) {
                        return Err(
                            "daemon closed the connection before a stream frame completed"
                                .to_owned(),
                        );
                    }
                    return Err(
                        "daemon closed the connection before the agent response completed"
                            .to_owned(),
                    );
                }
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) =>
                {
                    return Err("timed out waiting for daemon response".to_owned());
                }
                Err(error) => return Err(error.to_string()),
            };
            self.total_bytes = self
                .total_bytes
                .checked_add(read as u64)
                .ok_or_else(|| "daemon response exceeds the size limit".to_owned())?;
            if self.total_bytes > MAX_RESPONSE_BYTES {
                return Err("daemon response exceeds the size limit".to_owned());
            }
            self.buffer.extend_from_slice(&chunk[..read]);
        }
    }
}

struct PendingApprovalResponse {
    id: Value,
    approval_id: String,
    decision: String,
}

fn stream_agent_rpc<D, F>(
    path: PathBuf,
    request: Value,
    timeout: Duration,
    cancellation: &ChatCancellation,
    mut decide_approval: D,
    mut on_event: F,
) -> Result<AgentStreamResult, String>
where
    D: FnMut(&ApprovalPrompt) -> Result<Option<bool>, String>,
    F: FnMut(&AgentEvent),
{
    if cancellation.is_cancelled() {
        return Err("agent cancelled".to_owned());
    }
    let mut stream = connect(path)?;
    if cancellation.is_cancelled() {
        return Err("agent cancelled".to_owned());
    }
    cancellation.attach(&stream)?;
    let result = (|| {
        stream
            .set_write_timeout(Some(RESPONSE_TIMEOUT))
            .map_err(|error| error.to_string())?;
        let request_id = request.get("id").cloned().unwrap_or(Value::Null);
        serde_json::to_writer(&mut stream, &request).map_err(|error| error.to_string())?;
        stream.write_all(b"\n").map_err(|error| error.to_string())?;
        stream.flush().map_err(|error| error.to_string())?;
        let mut framer = AgentStreamFramer::new(timeout);
        let mut next_request_id = request_id
            .as_u64()
            .and_then(|id| id.checked_add(1))
            .unwrap_or(2);
        let mut pending_responses: VecDeque<PendingApprovalResponse> = VecDeque::new();
        let mut content = String::new();
        loop {
            if cancellation.is_cancelled() {
                return Err("agent cancelled".to_owned());
            }
            let frame = framer.next_frame(&mut stream).map_err(|error| {
                if cancellation.is_cancelled() {
                    "agent cancelled".to_owned()
                } else {
                    error
                }
            })?;
            let Some(event) = manacode_ipc::parse_agent_event_notification(&frame, &request_id)?
            else {
                let frame_id = frame.get("id").cloned();
                if let Some(index) = pending_responses
                    .iter()
                    .position(|pending| Some(&pending.id) == frame_id.as_ref())
                {
                    let pending = pending_responses
                        .remove(index)
                        .ok_or_else(|| "pending approval response disappeared".to_owned())?;
                    if let Some(code) = tolerable_approval_error(&frame, &pending.id)? {
                        if matches!(code, -32060 | -32061 | -32062 | -32065) {
                            // The approval already expired or resolved (for
                            // example, at the daemon timeout boundary).
                            continue;
                        }
                    }
                    let resolved = parse_response_value_for_id(&frame, &pending.id)?;
                    if resolved.get("approval_id").and_then(Value::as_str)
                        != Some(pending.approval_id.as_str())
                        || resolved.get("decision").and_then(Value::as_str)
                            != Some(pending.decision.as_str())
                    {
                        return Err("daemon returned an unexpected approval response".to_owned());
                    }
                    continue;
                }
                if frame_id.as_ref() != Some(&request_id) {
                    return Err("daemon response id does not match the request".to_owned());
                }
                if !pending_responses.is_empty() {
                    return Err(
                        "daemon ended the agent stream before approval responses completed"
                            .to_owned(),
                    );
                }
                let result = parse_response_value_for_id(&frame, &request_id)?;
                let done = result.get("done") == Some(&json!(true));
                let session_id = result.get("session_id").and_then(Value::as_str);
                let steps = result.get("steps").and_then(Value::as_u64);
                let state = result.get("state").and_then(Value::as_str);
                if !done || session_id.is_none() || steps.is_none() || state.is_none() {
                    return Err("daemon returned an invalid agent stream terminator".to_owned());
                }
                if framer.buffer.iter().any(|byte| !byte.is_ascii_whitespace()) {
                    return Err("daemon sent data after the agent stream completed".to_owned());
                }
                return Ok(AgentStreamResult {
                    session_id: session_id.unwrap_or_default().to_owned(),
                    steps: steps.unwrap_or(0),
                    state: state.unwrap_or_default().to_owned(),
                    content,
                });
            };
            match &event {
                AgentEvent::TextDelta { content: delta } => {
                    content
                        .try_reserve(delta.len())
                        .map_err(|_| "daemon response exceeds the size limit".to_owned())?;
                    content.push_str(delta);
                    on_event(&event);
                }
                AgentEvent::ApprovalRequired { approval } => {
                    on_event(&event);
                    let Some(approved) = decide_approval(approval)? else {
                        // The local decision source timed out; keep consuming
                        // the stream so the runtime's expiration events are
                        // observed.
                        continue;
                    };
                    if cancellation.is_cancelled() {
                        return Err("agent cancelled".to_owned());
                    }
                    let decision = if approved { "approve" } else { "deny" };
                    let respond_id = json!(next_request_id);
                    next_request_id = next_request_id.saturating_add(1);
                    let response =
                        make_approval_respond_request(respond_id.clone(), approval, decision);
                    serde_json::to_writer(&mut stream, &response)
                        .map_err(|error| error.to_string())?;
                    stream.write_all(b"\n").map_err(|error| error.to_string())?;
                    stream.flush().map_err(|error| error.to_string())?;
                    pending_responses.push_back(PendingApprovalResponse {
                        id: respond_id,
                        approval_id: approval.approval_id.clone(),
                        decision: decision.to_owned(),
                    });
                }
                _ => on_event(&event),
            }
        }
    })();
    cancellation.detach();
    result
}

fn tolerable_approval_error(frame: &Value, expected_id: &Value) -> Result<Option<i64>, String> {
    let object = frame
        .as_object()
        .ok_or("daemon response must be a JSON object")?;
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err("daemon response has an unexpected jsonrpc version".to_owned());
    }
    if object.get("id") != Some(expected_id) {
        return Err("daemon response id does not match the request".to_owned());
    }
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "jsonrpc" | "id" | "result" | "error"))
    {
        return Err("daemon response contains unexpected fields".to_owned());
    }
    let Some(error) = object.get("error") else {
        return Ok(None);
    };
    if object.contains_key("result") {
        return Err("daemon response must contain exactly one of result or error".to_owned());
    }
    let error = error
        .as_object()
        .ok_or("daemon error response must be an object")?;
    if error
        .keys()
        .any(|key| !matches!(key.as_str(), "code" | "message" | "data"))
    {
        return Err("daemon error object contains unexpected fields".to_owned());
    }
    let code = error
        .get("code")
        .and_then(Value::as_i64)
        .ok_or("daemon error code must be an integer")?;
    if !error.get("message").is_some_and(Value::is_string) {
        return Err("daemon error message must be a string".to_owned());
    }
    Ok(Some(code))
}

#[derive(Default)]
struct CliAgentPrinter {
    line_open: bool,
}

impl CliAgentPrinter {
    fn event(&mut self, event: &AgentEvent) {
        let mut stdout = io::stdout();
        match event {
            AgentEvent::TextDelta { content } => {
                let _ = write!(stdout, "{content}");
                let _ = stdout.flush();
                self.line_open = !content.ends_with('\n');
            }
            _ => {
                if self.line_open {
                    let _ = writeln!(stdout);
                    self.line_open = false;
                }
                match event {
                    AgentEvent::SessionStarted {
                        session_id,
                        workspace_id,
                    } => {
                        let _ = writeln!(
                            stdout,
                            "Session {session_id} started in workspace {workspace_id}"
                        );
                    }
                    AgentEvent::StepStarted { step } => {
                        let _ = writeln!(stdout, "Step {step}");
                    }
                    AgentEvent::ApprovalRequired { approval } => {
                        let _ = writeln!(stdout, "Approval required: {}", approval.summary);
                        let _ =
                            writeln!(stdout, "  tool: {} ({})", approval.tool, approval.category);
                        let _ = writeln!(stdout, "  workspace: {}", approval.workspace_id);
                        let _ = writeln!(
                            stdout,
                            "  call: {}  session: {}",
                            approval.call_id, approval.session_id
                        );
                        if approval.unsandboxed_command {
                            let _ = writeln!(stdout, "  WARNING: command execution is unsandboxed");
                        }
                        if !approval.details.is_null() {
                            let _ = writeln!(stdout, "  details: {}", approval.details);
                        }
                        let _ = writeln!(stdout, "  timeout: {} ms", approval.timeout_ms);
                    }
                    AgentEvent::ApprovalResolved {
                        approval_id,
                        decision,
                    } => {
                        let _ = writeln!(stdout, "Approval {approval_id} resolved: {decision}");
                    }
                    AgentEvent::ToolStarted { tool, category, .. } => {
                        let _ = writeln!(stdout, "Tool {tool} started ({category})");
                    }
                    AgentEvent::ToolDenied { tool, reason, .. } => {
                        let _ = writeln!(stdout, "Tool {tool} denied: {reason}");
                    }
                    AgentEvent::ToolCompleted {
                        tool,
                        outcome,
                        duration_ms,
                        ..
                    } => {
                        let _ =
                            writeln!(stdout, "Tool {tool} finished: {outcome} ({duration_ms} ms)");
                    }
                    AgentEvent::Completed { session_id, steps } => {
                        let _ =
                            writeln!(stdout, "Session {session_id} completed in {steps} step(s)");
                    }
                    AgentEvent::Failed {
                        session_id,
                        code,
                        message,
                    } => {
                        let _ = writeln!(stdout, "Session {session_id} failed ({code}): {message}");
                    }
                    AgentEvent::Cancelled { session_id } => {
                        let _ = writeln!(stdout, "Session {session_id} cancelled");
                    }
                    AgentEvent::TextDelta { .. } => {}
                }
            }
        }
    }
}

fn prompt_for_approval(timeout_ms: u64, preset: Option<bool>) -> Result<Option<bool>, String> {
    if let Some(approved) = preset {
        return Ok(Some(approved));
    }
    print!("Approve this tool call? [y/N]: ");
    io::stdout().flush().map_err(|error| error.to_string())?;
    let stdin = io::stdin();
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            println!();
            return Ok(None);
        }
        let timeout = PollTimeout::try_from(remaining)
            .map_err(|error| format!("invalid approval timeout: {error}"))?;
        let mut descriptors = [PollFd::new(stdin.as_fd(), PollFlags::POLLIN)];
        match poll(&mut descriptors, timeout) {
            Ok(0) => {
                println!();
                return Ok(None);
            }
            Ok(_) => break,
            Err(Errno::EINTR) => continue,
            Err(error) => {
                return Err(format!("could not wait for approval input: {error}"));
            }
        }
    }
    let mut line = String::new();
    let read = stdin
        .read_line(&mut line)
        .map_err(|error| format!("could not read approval decision: {error}"))?;
    if read == 0 {
        println!();
        return Ok(Some(false));
    }
    Ok(Some(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes" | "approve"
    )))
}

fn execute_agent_run(
    path: PathBuf,
    workspace_id: String,
    prompt: String,
    session_id: Option<String>,
    approval: Option<String>,
) -> Result<(), String> {
    let preset = match approval.as_deref() {
        None => None,
        Some("approve") => Some(true),
        Some("deny") => Some(false),
        Some(other) => return Err(format!("invalid approval decision: {other}")),
    };
    let request = make_agent_run_request(&workspace_id, &prompt, session_id.as_deref());
    let mut printer = CliAgentPrinter::default();
    let cancellation = ChatCancellation::new();
    let result = stream_agent_rpc(
        path,
        request,
        AGENT_RESPONSE_TIMEOUT,
        &cancellation,
        move |approval| prompt_for_approval(approval.timeout_ms, preset),
        move |event| printer.event(event),
    )?;
    if !result.content.is_empty() && !result.content.ends_with('\n') {
        println!();
    }
    println!(
        "Agent {} {} ({} step(s))",
        result.session_id, result.state, result.steps
    );
    Ok(())
}

fn rpc(path: PathBuf, request: Value, timeout: Duration) -> Result<Value, String> {
    let mut stream = connect(path)?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|error| error.to_string())?;
    stream
        .set_write_timeout(Some(RESPONSE_TIMEOUT))
        .map_err(|error| error.to_string())?;
    serde_json::to_writer(&mut stream, &request).map_err(|error| error.to_string())?;
    stream.write_all(b"\n").map_err(|error| error.to_string())?;
    read_response(&mut stream, timeout)
}

fn chat_session(path: PathBuf) -> Result<(), String> {
    tui::run(path, Conversation::default())
}

fn connect(path: PathBuf) -> Result<UnixStream, String> {
    let address = UnixAddr::new(path.as_path())
        .map_err(|error| format!("invalid daemon socket path: {error}"))?;
    let fd = socket(
        AddressFamily::Unix,
        SockType::Stream,
        SockFlag::SOCK_NONBLOCK,
        None,
    )
    .map_err(|error| format!("could not create daemon socket: {error}"))?;

    match unix_connect(fd.as_raw_fd(), &address) {
        Ok(()) => {}
        Err(Errno::EINPROGRESS) => wait_for_connect(&fd)?,
        Err(error) => {
            return Err(format!("could not connect to MANACODE daemon: {error}"));
        }
    }

    let socket_error = getsockopt(&fd, SocketError)
        .map_err(|error| format!("could not inspect daemon connection: {error}"))?;
    if socket_error != 0 {
        return Err(format!(
            "could not connect to MANACODE daemon: {}",
            io::Error::from_raw_os_error(socket_error)
        ));
    }

    let stream = UnixStream::from(fd);
    stream
        .set_nonblocking(false)
        .map_err(|error| format!("could not configure daemon connection: {error}"))?;
    Ok(stream)
}

fn wait_for_connect(fd: &OwnedFd) -> Result<(), String> {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("timed out connecting to MANACODE daemon".to_owned());
        }
        let timeout = PollTimeout::try_from(remaining)
            .map_err(|error| format!("invalid connection timeout: {error}"))?;
        let mut descriptors = [PollFd::new(fd.as_fd(), PollFlags::POLLOUT)];
        match poll(&mut descriptors, timeout) {
            Ok(0) => return Err("timed out connecting to MANACODE daemon".to_owned()),
            Ok(_) => return Ok(()),
            Err(Errno::EINTR) => continue,
            Err(error) => {
                return Err(format!("could not wait for daemon connection: {error}"));
            }
        }
    }
}

fn parse_response(line: &[u8]) -> Result<Value, String> {
    parse_response_for_id(line, &json!(REQUEST_ID))
}

fn parse_response_for_id(line: &[u8], expected_id: &Value) -> Result<Value, String> {
    if line.is_empty() {
        return Err("daemon closed the connection without a response".to_owned());
    }
    let response: Value = serde_json::from_slice(line)
        .map_err(|error| format!("malformed daemon response: {error}"))?;
    parse_response_value_for_id(&response, expected_id)
}

fn parse_response_value_for_id(response: &Value, expected_id: &Value) -> Result<Value, String> {
    let object = response
        .as_object()
        .ok_or("daemon response must be a JSON object")?;
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err("daemon response has an unexpected jsonrpc version".to_owned());
    }
    if object.get("id") != Some(expected_id) {
        return Err("daemon response id does not match the request".to_owned());
    }
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "jsonrpc" | "id" | "result" | "error"))
    {
        return Err("daemon response contains unexpected fields".to_owned());
    }

    match (object.get("result"), object.get("error")) {
        (Some(result), None) => Ok(result.clone()),
        (None, Some(error)) => {
            let error = error
                .as_object()
                .ok_or("daemon error response must be an object")?;
            if error
                .keys()
                .any(|key| !matches!(key.as_str(), "code" | "message" | "data"))
            {
                return Err("daemon error object contains unexpected fields".to_owned());
            }
            let code = error
                .get("code")
                .and_then(Value::as_i64)
                .ok_or("daemon error code must be an integer")?;
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .ok_or("daemon error message must be a string")?;
            Err(format!("daemon error {code}: {message}"))
        }
        _ => Err("daemon response must contain exactly one of result or error".to_owned()),
    }
}

fn read_response(stream: &mut UnixStream, response_timeout: Duration) -> Result<Value, String> {
    let deadline = Instant::now() + response_timeout;
    let mut response = Vec::new();
    let mut buffer = [0_u8; 8192];

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("timed out waiting for daemon response".to_owned());
        }
        stream
            .set_read_timeout(Some(remaining))
            .map_err(|error| format!("could not set daemon response timeout: {error}"))?;
        let read = match stream.read(&mut buffer) {
            Ok(0) if response.is_empty() => {
                return Err("daemon closed the connection without a response".to_owned());
            }
            Ok(0) => return Err("daemon response was not newline-terminated".to_owned()),
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return Err("timed out waiting for daemon response".to_owned());
            }
            Err(error) => return Err(error.to_string()),
        };
        if let Some(line) = accept_chunk(&mut response, &buffer[..read])? {
            return parse_response(&line);
        }
    }
}

/// Appends a read chunk and returns the framed response line once a newline is
/// present. Bounds the total response size and rejects empty frames.
fn accept_chunk(response: &mut Vec<u8>, chunk: &[u8]) -> Result<Option<Vec<u8>>, String> {
    response.extend_from_slice(chunk);
    if response.len() as u64 > MAX_RESPONSE_BYTES {
        return Err("daemon response exceeds the size limit".to_owned());
    }
    let Some(newline) = response.iter().position(|byte| *byte == b'\n') else {
        return Ok(None);
    };
    let mut line = response[..newline].to_vec();
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    if line.is_empty() {
        return Err("daemon returned an empty response".to_owned());
    }
    Ok(Some(line))
}

fn print_result(result: &Value) -> Result<(), String> {
    println!(
        "{}",
        serde_json::to_string_pretty(result).map_err(|error| error.to_string())?
    );
    Ok(())
}

fn execute_limits(path: PathBuf, command: Option<LimitsCommand>) -> Result<(), String> {
    match command.unwrap_or(LimitsCommand::Show) {
        LimitsCommand::Show => {
            let result = rpc(path, make_limits_get_request(), RESPONSE_TIMEOUT)?;
            print_result(&result)
        }
        LimitsCommand::Low => {
            let result = rpc(
                path,
                make_limits_profile_request(LimitProfile::Low),
                RESPONSE_TIMEOUT,
            )?;
            print_result(&result)
        }
        LimitsCommand::Balanced | LimitsCommand::Reset => {
            let result = rpc(
                path,
                make_limits_profile_request(LimitProfile::Balanced),
                RESPONSE_TIMEOUT,
            )?;
            print_result(&result)
        }
        LimitsCommand::High => {
            let result = rpc(
                path,
                make_limits_profile_request(LimitProfile::High),
                RESPONSE_TIMEOUT,
            )?;
            print_result(&result)
        }
        LimitsCommand::Custom { overrides } => {
            let overrides = overrides.join(" ");
            let status = rpc(path.clone(), make_limits_get_request(), RESPONSE_TIMEOUT)?;
            let base = parse_limits_status_limits(&status)?;
            let custom = parse_limit_overrides(base, &overrides)?;
            let result = rpc(path, make_limits_custom_request(custom), RESPONSE_TIMEOUT)?;
            print_result(&result)
        }
    }
}

fn execute(cli: Cli) -> Result<(), String> {
    let path = socket_path(cli.socket)?;
    if matches!(&cli.command, Command::Chat) {
        return chat_session(path);
    }
    match cli.command {
        Command::Limits { command } => execute_limits(path, command),
        Command::Settings { command } => {
            let request = make_request(command)?;
            let result = rpc(path, request, RESPONSE_TIMEOUT)?;
            print_result(&result)
        }
        Command::Ollama { command } => {
            let request = make_ollama_request(command);
            let response_timeout = if request["method"] == "ollama.chat" {
                CHAT_RESPONSE_TIMEOUT
            } else {
                RESPONSE_TIMEOUT
            };
            let result = rpc(path, request, response_timeout)?;
            print_result(&result)
        }
        Command::Agent { command } => match command {
            AgentCommand::Run {
                workspace_id,
                prompt,
                session_id,
                approval,
            } => execute_agent_run(path, workspace_id, prompt, session_id, approval),
        },
        Command::Permissions { command } => {
            let request = match command {
                PermissionsCommand::Show => make_permissions_get_request(),
                PermissionsCommand::Set {
                    file_write,
                    command,
                } => {
                    let file_write = parse_approval_policy(&file_write)?;
                    let command = parse_approval_policy(&command)?;
                    make_permissions_set_request(file_write, command)
                }
            };
            let result = rpc(path, request, RESPONSE_TIMEOUT)?;
            print_result(&result)
        }
        Command::Audit { command } => {
            let request = match command {
                AuditCommand::List {
                    session_id,
                    after_id,
                    limit,
                } => make_audit_list_request(session_id.as_deref(), after_id, limit),
            };
            let result = rpc(path, request, RESPONSE_TIMEOUT)?;
            print_result(&result)
        }
        Command::Chat => unreachable!("chat command returned before request construction"),
    }
}

fn main() -> ExitCode {
    match execute(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("manacode-cli: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        accept_chunk, format_limits_status, make_agent_run_request, make_approval_respond_request,
        make_audit_list_request, make_chat_stream_request, make_limits_custom_request,
        make_limits_get_request, make_limits_profile_request, make_ollama_request,
        make_permissions_get_request, make_permissions_set_request, make_request,
        parse_approval_policy, parse_chat_input, parse_limit_overrides, parse_limits_input,
        parse_limits_status_limits, parse_response, read_chat_stream, stream_agent_rpc,
        stream_chat_rpc, AgentStreamFramer, AgentStreamResult, ChatCancellation, ChatCommand,
        ChatStreamResult, Conversation, LimitProfile, LimitsInput, OllamaCommand, SettingsCommand,
        MAX_RESPONSE_BYTES,
    };
    use manacode_core::{ApprovalPolicy, ResourceLimits};
    use manacode_ipc::{AgentEvent, ApprovalPrompt, ChatStreamNotification, ToolCategory};
    use serde_json::{json, Value};
    use std::{
        io::{BufRead, BufReader, Read, Write},
        os::unix::net::{UnixListener, UnixStream},
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };

    fn write_stream_frame(stream: &mut UnixStream, frame: &Value) {
        serde_json::to_writer(&mut *stream, frame).unwrap();
        stream.write_all(b"\n").unwrap();
        stream.flush().unwrap();
    }

    fn delta_frame(id: &Value, content: &str) -> Value {
        json!({
            "jsonrpc":"2.0",
            "method":manacode_ipc::CHAT_STREAM_DELTA_METHOD,
            "params":{"request_id":id,"content":content}
        })
    }

    fn done_frame(id: &Value) -> Value {
        json!({"jsonrpc":"2.0","id":id,"result":{"done":true}})
    }

    #[test]
    fn framing_returns_a_complete_line_only_after_newline() {
        let mut response = Vec::new();
        assert_eq!(
            accept_chunk(&mut response, br#"{"jsonrpc":"2.0","id":1}"#).unwrap(),
            None
        );
        assert_eq!(
            accept_chunk(&mut response, b"\n").unwrap(),
            Some(br#"{"jsonrpc":"2.0","id":1}"#.to_vec())
        );
    }

    #[test]
    fn framing_strips_optional_carriage_return() {
        let mut response = Vec::new();
        assert_eq!(
            accept_chunk(&mut response, b"ok\r\n").unwrap(),
            Some(b"ok".to_vec())
        );
    }

    #[test]
    fn framing_rejects_empty_frames() {
        let mut response = Vec::new();
        assert!(accept_chunk(&mut response, b"\n")
            .unwrap_err()
            .contains("empty response"));
    }

    #[test]
    fn framing_accepts_the_maximum_size_and_rejects_larger() {
        let limit = MAX_RESPONSE_BYTES as usize;

        let mut response = Vec::new();
        let mut maximum = vec![b'x'; limit - 1];
        maximum.push(b'\n');
        assert_eq!(
            accept_chunk(&mut response, &maximum).unwrap(),
            Some(vec![b'x'; limit - 1])
        );

        let mut response = Vec::new();
        let oversized = vec![b'x'; limit + 1];
        assert!(accept_chunk(&mut response, &oversized)
            .unwrap_err()
            .contains("size limit"));
    }

    #[test]
    fn all_settings_commands_build_expected_requests() {
        assert_eq!(
            make_request(SettingsCommand::List).unwrap()["method"],
            "settings.list"
        );
        assert_eq!(
            make_request(SettingsCommand::Get {
                key: "theme".into()
            })
            .unwrap()["method"],
            "settings.get"
        );
        let set = make_request(SettingsCommand::Set {
            key: "theme".into(),
            value: "{\"dark\":true}".into(),
        })
        .unwrap();
        assert_eq!(set["method"], "settings.set");
        assert_eq!(set["params"]["value"], json!({"dark":true}));
        assert_eq!(
            make_request(SettingsCommand::Delete {
                key: "theme".into()
            })
            .unwrap()["method"],
            "settings.delete"
        );
        assert!(make_request(SettingsCommand::Set {
            key: "theme".into(),
            value: "not-json".into()
        })
        .is_err());
    }

    #[test]
    fn ollama_commands_build_expected_provider_requests() {
        assert_eq!(
            make_ollama_request(OllamaCommand::Check)["method"],
            "ollama.models"
        );
        assert_eq!(
            make_ollama_request(OllamaCommand::Models)["method"],
            "ollama.models"
        );
        let select = make_ollama_request(OllamaCommand::Select {
            model: "qwen:latest".into(),
        });
        assert_eq!(select["method"], "ollama.select_model");
        assert_eq!(select["params"]["model"], "qwen:latest");
        let chat = make_ollama_request(OllamaCommand::Chat {
            message: "hello".into(),
        });
        assert_eq!(chat["method"], "ollama.chat");
        assert_eq!(chat["params"]["messages"][0]["content"], "hello");
    }

    #[test]
    fn interactive_commands_are_distinguished_from_chat_text() {
        assert_eq!(
            parse_chat_input("hello"),
            ChatCommand::Message("hello".into())
        );
        assert_eq!(parse_chat_input("/help"), ChatCommand::Help);
        assert_eq!(parse_chat_input("/model"), ChatCommand::Model(None));
        assert_eq!(
            parse_chat_input("/model qwen2.5"),
            ChatCommand::Model(Some("qwen2.5".into()))
        );
        assert_eq!(parse_chat_input("/models"), ChatCommand::Models);
        assert_eq!(parse_chat_input("/clear"), ChatCommand::Clear);
        assert_eq!(parse_chat_input("/exit"), ChatCommand::Exit);
        assert_eq!(
            parse_chat_input("/limits"),
            ChatCommand::Limits(LimitsInput::Show)
        );
        assert_eq!(
            parse_chat_input("/limits low"),
            ChatCommand::Limits(LimitsInput::Profile(LimitProfile::Low))
        );
        assert_eq!(
            parse_chat_input("/limits balanced"),
            ChatCommand::Limits(LimitsInput::Profile(LimitProfile::Balanced))
        );
        assert_eq!(
            parse_chat_input("/limits high"),
            ChatCommand::Limits(LimitsInput::Profile(LimitProfile::High))
        );
        assert_eq!(
            parse_chat_input("/limits reset"),
            ChatCommand::Limits(LimitsInput::Reset)
        );
        assert_eq!(
            parse_chat_input("/limits custom"),
            ChatCommand::Limits(LimitsInput::Custom(String::new()))
        );
        assert_eq!(
            parse_chat_input("/limits custom max_connections=8"),
            ChatCommand::Limits(LimitsInput::Custom("max_connections=8".into()))
        );
        assert_eq!(
            parse_chat_input("/limits custom a=1, b=2"),
            ChatCommand::Limits(LimitsInput::Custom("a=1, b=2".into()))
        );
        assert_eq!(parse_limits_input("bogus"), None);
        assert_eq!(
            parse_chat_input("/limits bogus"),
            ChatCommand::Unknown("/limits bogus".into())
        );
        assert_eq!(
            parse_chat_input("/unknown"),
            ChatCommand::Unknown("/unknown".into())
        );
    }

    #[test]
    fn limits_commands_build_expected_requests() {
        assert_eq!(make_limits_get_request()["method"], "limits.get");
        assert_eq!(make_limits_get_request()["params"], json!({}));
        let low = make_limits_profile_request(LimitProfile::Low);
        assert_eq!(low["method"], "limits.set");
        assert_eq!(low["params"]["profile"], "low");
        assert_eq!(low["params"].as_object().unwrap().len(), 1);
        let custom = ResourceLimits {
            max_connections: 7,
            ..ResourceLimits::default()
        };
        let request = make_limits_custom_request(custom);
        assert_eq!(request["params"]["profile"], "custom");
        assert_eq!(request["params"]["custom"]["max_connections"], 7);
        assert_eq!(
            request["params"]["custom"]["max_file_bytes"],
            custom.max_file_bytes
        );
    }

    #[test]
    fn custom_limit_overrides_merge_and_validate_against_hard_caps() {
        let base = ResourceLimits::low();
        let custom = parse_limit_overrides(
            base,
            "max_connections=7, max_file_bytes=8192, agent_max_steps=200, command_output_bytes=1048576",
        )
        .unwrap();
        assert_eq!(custom.max_connections, 7);
        assert_eq!(custom.max_file_bytes, 8192);
        assert_eq!(custom.agent_max_steps, 200);
        assert_eq!(custom.command_output_bytes, 1_048_576);
        assert_eq!(custom.ordinary_workers, base.ordinary_workers);
        assert_eq!(custom.max_response_bytes, base.max_response_bytes);

        for (input, message) in [
            ("", "at least one"),
            ("max_connections", "KEY=VALUE"),
            ("=5", "KEY=VALUE"),
            ("max_connections=", "KEY=VALUE"),
            ("unknown_limit=5", "unknown limit"),
            ("max_connections=abc", "invalid value"),
            ("max_connections=0", "1..=64"),
            ("max_connections=65", "1..=64"),
            ("max_connections=70000", "invalid limits value"),
            ("max_file_bytes=4095", "4096..=4194304"),
            ("agent_max_steps=513", "1..=512"),
            ("command_workers=0", "1..=16"),
        ] {
            let error = parse_limit_overrides(base, input).unwrap_err();
            assert!(
                error.contains(message),
                "input {input:?}: unexpected error {error:?}"
            );
        }
    }

    #[test]
    fn limits_status_parsing_and_formatting_cover_profile_and_fields() {
        let status = json!({
            "profile": "balanced",
            "limits": ResourceLimits::default(),
            "custom": null
        });
        assert_eq!(
            parse_limits_status_limits(&status).unwrap(),
            ResourceLimits::default()
        );
        assert!(parse_limits_status_limits(&json!({"profile":"balanced"}))
            .unwrap_err()
            .contains("effective limits"));
        let summary = format_limits_status(&status);
        assert!(summary.contains("Limits profile: balanced"));
        assert!(summary.contains("max_connections: 16"));
        assert!(summary.contains("filesystem_workers: 4"));
        assert!(summary.contains("agent_max_steps: 128"));
        assert!(summary.contains("command_output_bytes: 2097152"));
    }

    #[test]
    fn chat_request_preserves_message_roles_and_history() {
        let messages = vec![
            serde_json::json!({"role":"user","content":"hello"}),
            serde_json::json!({"role":"assistant","content":"hi"}),
            serde_json::json!({"role":"user","content":"again"}),
        ];
        let request = make_chat_stream_request(&messages);
        assert_eq!(request["method"], "ollama.chat.stream");
        assert_eq!(request["params"]["messages"], serde_json::json!(messages));
        let legacy = make_ollama_request(OllamaCommand::Chat {
            message: "hello".into(),
        });
        assert_eq!(legacy["method"], "ollama.chat");
    }

    #[test]
    fn model_switch_keeps_history_and_failed_turns_are_not_committed() {
        let mut conversation = Conversation {
            model: Some("first".into()),
            history: vec![serde_json::json!({"role":"user","content":"prior"})],
        };
        let failed_turn = conversation.pending_turn("retry me");
        assert_eq!(failed_turn.len(), 2);
        assert_eq!(conversation.history.len(), 1);
        conversation.model = Some("second".into());
        assert_eq!(conversation.model.as_deref(), Some("second"));
        assert_eq!(conversation.history.len(), 1);

        let successful_turn = conversation.pending_turn("retry me");
        conversation.accept_response(successful_turn, "done");
        assert_eq!(conversation.history.len(), 3);
        assert_eq!(conversation.history[1]["role"], "user");
        assert_eq!(conversation.history[2]["role"], "assistant");
    }

    #[test]
    fn rejects_empty_malformed_and_unexpected_responses() {
        assert!(parse_response(b"").unwrap_err().contains("closed"));
        assert!(parse_response(b"{").unwrap_err().contains("malformed"));
        assert!(parse_response(br#"{"jsonrpc":"2.0","id":2,"result":null}"#)
            .unwrap_err()
            .contains("id"));
        assert!(parse_response(br#"{"jsonrpc":"1.0","id":1,"result":null}"#)
            .unwrap_err()
            .contains("jsonrpc"));
        assert!(
            parse_response(br#"{"jsonrpc":"2.0","id":1,"result":null,"extra":true}"#)
                .unwrap_err()
                .contains("unexpected fields")
        );
        assert!(parse_response(br#"{"jsonrpc":"2.0","id":1}"#)
            .unwrap_err()
            .contains("exactly one"));
        assert_eq!(
            parse_response(br#"{"jsonrpc":"2.0","id":1,"result":true}"#).unwrap(),
            json!(true)
        );
        assert!(parse_response(
            br#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"missing"}}"#
        )
        .unwrap_err()
        .contains("daemon error -32601: missing"));
        assert!(parse_response(
            br#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"missing","data":null}}"#
        )
        .unwrap_err()
        .contains("daemon error -32601: missing"));
        assert!(parse_response(
            br#"{"jsonrpc":"2.0","id":1,"error":{"code":"bad","message":"missing"}}"#
        )
        .unwrap_err()
        .contains("integer"));
        assert!(
            parse_response(br#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":3}}"#)
                .unwrap_err()
                .contains("string")
        );
        assert!(parse_response(
            br#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"missing","extra":true}}"#
        )
        .unwrap_err()
        .contains("unexpected fields"));
    }

    #[test]
    fn streaming_chat_calls_back_with_delta_before_final_frame_is_sent() {
        let (mut server, mut client) = UnixStream::pair().unwrap();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let server_thread = thread::spawn(move || {
            write_stream_frame(&mut server, &delta_frame(&json!(1), "Hel"));
            let released = release_rx.recv_timeout(Duration::from_secs(2)).is_ok();
            write_stream_frame(&mut server, &delta_frame(&json!(1), "lo"));
            write_stream_frame(&mut server, &done_frame(&json!(1)));
            released
        });
        let mut notifications = Vec::new();
        let result = read_chat_stream(
            &mut client,
            &json!(1),
            Duration::from_secs(5),
            |notification| {
                notifications.push(notification.clone());
                if notification == &ChatStreamNotification::Delta("Hel".into()) {
                    release_tx.send(()).unwrap();
                }
            },
        )
        .unwrap();
        assert!(
            server_thread.join().unwrap(),
            "first delta callback did not arrive before the server sent the final frame"
        );
        assert_eq!(
            result,
            ChatStreamResult {
                content: "Hello".into()
            }
        );
        assert_eq!(
            notifications,
            vec![
                ChatStreamNotification::Delta("Hel".into()),
                ChatStreamNotification::Delta("lo".into())
            ]
        );
    }

    #[test]
    fn streaming_chat_handles_split_frames_multiple_chunks_and_tool_calls() {
        let (mut server, mut client) = UnixStream::pair().unwrap();
        let server_thread = thread::spawn(move || {
            serde_json::to_writer(&mut server, &delta_frame(&json!(1), "Hel")).unwrap();
            server.flush().unwrap();
            thread::sleep(Duration::from_millis(20));
            let mut payload = Vec::new();
            payload.push(b'\n');
            for frame in [
                delta_frame(&json!(1), "lo "),
                json!({
                    "jsonrpc":"2.0",
                    "method":manacode_ipc::CHAT_STREAM_TOOL_CALLS_METHOD,
                    "params":{
                        "request_id":1,
                        "tool_calls":[{
                            "id":"call_1",
                            "name":"filesystem.read",
                            "arguments":{"path":"src/lib.rs"}
                        }]
                    }
                }),
                delta_frame(&json!(1), "world"),
                done_frame(&json!(1)),
            ] {
                serde_json::to_writer(&mut payload, &frame).unwrap();
                payload.push(b'\n');
            }
            server.write_all(&payload).unwrap();
            server.flush().unwrap();
        });
        let mut notifications = Vec::new();
        let result = read_chat_stream(
            &mut client,
            &json!(1),
            Duration::from_secs(5),
            |notification| notifications.push(notification.clone()),
        )
        .unwrap();
        server_thread.join().unwrap();
        assert_eq!(
            result,
            ChatStreamResult {
                content: "Hello world".into()
            }
        );
        assert_eq!(notifications.len(), 4);
        assert_eq!(
            notifications[0],
            ChatStreamNotification::Delta("Hel".into())
        );
        assert_eq!(
            notifications[1],
            ChatStreamNotification::Delta("lo ".into())
        );
        match &notifications[2] {
            ChatStreamNotification::ToolCalls(calls) => {
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].id.as_deref(), Some("call_1"));
                assert_eq!(calls[0].name, "filesystem.read");
                assert_eq!(calls[0].arguments, json!({"path":"src/lib.rs"}));
            }
            other => panic!("expected tool calls, got {other:?}"),
        }
        assert_eq!(
            notifications[3],
            ChatStreamNotification::Delta("world".into())
        );
    }

    #[test]
    fn streaming_chat_preserves_partial_output_when_provider_reports_an_error() {
        let (mut server, mut client) = UnixStream::pair().unwrap();
        let server_thread = thread::spawn(move || {
            write_stream_frame(&mut server, &delta_frame(&json!(1), "partial"));
            write_stream_frame(
                &mut server,
                &json!({
                    "jsonrpc":"2.0","id":1,
                    "error":{"code":-32004,"message":"Ollama returned invalid data"}
                }),
            );
        });
        let mut notifications = Vec::new();
        let error = read_chat_stream(
            &mut client,
            &json!(1),
            Duration::from_secs(5),
            |notification| notifications.push(notification.clone()),
        )
        .unwrap_err();
        server_thread.join().unwrap();
        assert_eq!(error, "daemon error -32004: Ollama returned invalid data");
        assert_eq!(
            notifications,
            vec![ChatStreamNotification::Delta("partial".into())]
        );
    }

    #[test]
    fn streaming_chat_rejects_incomplete_malformed_and_mismatched_streams() {
        for (payload, expected) in [
            (
                format!("{}\n", delta_frame(&json!(1), "partial")),
                "before the chat response completed",
            ),
            (
                format!("{}\n{{\"jsonrpc\"", delta_frame(&json!(1), "partial")),
                "before a stream frame completed",
            ),
            (
                format!(
                    "{}\n{}\n",
                    delta_frame(&json!(2), "wrong"),
                    done_frame(&json!(1))
                ),
                "does not match the request",
            ),
            (
                format!(
                    "{}\n{}\n",
                    delta_frame(&json!(1), "partial"),
                    json!({"jsonrpc":"2.0","id":1,"result":{"done":false}})
                ),
                "invalid chat stream terminator",
            ),
            (
                format!(
                    "{}\n{}\n",
                    delta_frame(&json!(1), "partial"),
                    json!({"jsonrpc":"2.0","id":1,"result":{"done":true},"extra":true})
                ),
                "unexpected fields",
            ),
            (
                format!(
                    "{}\n{}\n",
                    delta_frame(&json!(1), "partial"),
                    json!({"jsonrpc":"2.0","id":2,"result":{"done":true}})
                ),
                "id does not match",
            ),
        ] {
            let (mut server, mut client) = UnixStream::pair().unwrap();
            let payload_for_server = payload.clone();
            let server_thread = thread::spawn(move || {
                let _ = server.write_all(payload_for_server.as_bytes());
                let _ = server.flush();
            });
            let error = read_chat_stream(&mut client, &json!(1), Duration::from_secs(5), |_| {})
                .unwrap_err();
            server_thread.join().unwrap();
            assert!(
                error.contains(expected),
                "payload {payload:?}: unexpected error {error:?}"
            );
        }
    }

    #[test]
    fn streaming_chat_enforces_cumulative_response_size_limit() {
        let first = format!("{}\n", delta_frame(&json!(1), &"a".repeat(600_000)));
        let second = format!("{}\n", delta_frame(&json!(1), &"b".repeat(600_000)));
        let last = format!("{}\n", done_frame(&json!(1)));
        let (mut server, mut client) = UnixStream::pair().unwrap();
        let server_thread = thread::spawn(move || {
            for frame in [first, second, last] {
                if server.write_all(frame.as_bytes()).is_err() {
                    break;
                }
                let _ = server.flush();
            }
        });
        let mut seen = 0;
        let error = read_chat_stream(
            &mut client,
            &json!(1),
            Duration::from_secs(5),
            |notification| {
                if matches!(notification, ChatStreamNotification::Delta(_)) {
                    seen += 1;
                }
            },
        )
        .unwrap_err();
        drop(client);
        server_thread.join().unwrap();
        assert!(error.contains("size limit"), "{error}");
        assert_eq!(seen, 1, "the stream should stop at the cumulative size cap");
    }

    #[test]
    fn streaming_chat_times_out_and_cancellation_closes_the_connection() {
        let (server, mut client) = UnixStream::pair().unwrap();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let server_thread = thread::spawn(move || {
            let _ = release_rx.recv_timeout(Duration::from_secs(2));
            drop(server);
        });
        let started = Instant::now();
        let error = read_chat_stream(&mut client, &json!(1), Duration::from_millis(80), |_| {})
            .unwrap_err();
        assert!(error.contains("timed out"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(1));
        release_tx.send(()).unwrap();
        server_thread.join().unwrap();

        let path = std::env::temp_dir().join(format!(
            "manacode-cli-chat-cancel-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        let server_path = path.clone();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request_line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut request_line)
                .unwrap();
            let request: Value = serde_json::from_str(request_line.trim_end()).unwrap();
            assert_eq!(request["method"], "ollama.chat.stream");
            let id = request["id"].clone();
            write_stream_frame(&mut stream, &delta_frame(&id, "Hel"));
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let started = Instant::now();
            let mut buffer = [0_u8; 64];
            match stream.read(&mut buffer) {
                Ok(0) => true,
                Ok(_) => false,
                Err(error) => {
                    !matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) && started.elapsed() < Duration::from_secs(2)
                }
            }
        });
        let cancellation = ChatCancellation::new();
        let worker_cancellation = cancellation.clone();
        let (seen_tx, seen_rx) = mpsc::channel();
        let worker_path = path.clone();
        let worker = thread::spawn(move || {
            stream_chat_rpc(
                worker_path,
                make_chat_stream_request(&[json!({"role":"user","content":"hi"})]),
                Duration::from_secs(5),
                &worker_cancellation,
                |notification| {
                    let _ = seen_tx.send(notification.clone());
                },
            )
        });
        assert_eq!(
            seen_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            ChatStreamNotification::Delta("Hel".into())
        );
        cancellation.cancel();
        let result = worker.join().unwrap();
        assert!(result.unwrap_err().contains("chat cancelled"));
        assert!(
            server.join().unwrap(),
            "daemon did not observe the cancelled stream disconnect"
        );
        let _ = std::fs::remove_file(&server_path);
    }

    fn test_approval_prompt() -> ApprovalPrompt {
        ApprovalPrompt {
            approval_id: "approval-1".into(),
            session_id: "session-1".into(),
            call_id: "call-1".into(),
            tool: "filesystem.write".into(),
            category: ToolCategory::FileWrite,
            workspace_id: "workspace-1".into(),
            request_hash: "hash-1".into(),
            summary: "Write a workspace file".into(),
            details: json!({"path":"new.txt","content_bytes":4}),
            unsandboxed_command: false,
            timeout_ms: 5000,
        }
    }

    #[test]
    fn agent_control_request_builders_and_policy_validation() {
        let run = make_agent_run_request("workspace-1", "inspect", Some("session-1"));
        assert_eq!(run["id"], 1);
        assert_eq!(run["method"], manacode_ipc::AGENT_RUN_METHOD);
        assert_eq!(
            run["params"],
            json!({"workspace_id":"workspace-1","prompt":"inspect","session_id":"session-1"})
        );
        assert_eq!(
            make_agent_run_request("workspace-1", "inspect", None)["params"],
            json!({"workspace_id":"workspace-1","prompt":"inspect"})
        );

        let prompt = test_approval_prompt();
        let respond = make_approval_respond_request(json!(2), &prompt, "approve");
        assert_eq!(respond["id"], 2);
        assert_eq!(respond["method"], manacode_ipc::APPROVAL_RESPOND_METHOD);
        assert_eq!(
            respond["params"],
            json!({
                "approval_id":"approval-1",
                "request_hash":"hash-1",
                "decision":"approve"
            })
        );

        let get = make_permissions_get_request();
        assert_eq!(get["method"], manacode_ipc::PERMISSIONS_GET_METHOD);
        assert_eq!(get["params"], json!({}));
        let set = make_permissions_set_request(ApprovalPolicy::Deny, ApprovalPolicy::AllowSession);
        assert_eq!(set["method"], manacode_ipc::PERMISSIONS_SET_METHOD);
        assert_eq!(
            set["params"],
            json!({"file_write":"deny","command":"allow_session"})
        );
        assert_eq!(
            parse_approval_policy("allow").unwrap(),
            ApprovalPolicy::Allow
        );
        assert!(parse_approval_policy("always")
            .unwrap_err()
            .contains("invalid permission policy"));

        let audit = make_audit_list_request(Some("session-1"), Some(4), Some(25));
        assert_eq!(audit["method"], manacode_ipc::AUDIT_LIST_METHOD);
        assert_eq!(
            audit["params"],
            json!({"session_id":"session-1","after_id":4,"limit":25})
        );
        assert_eq!(
            make_audit_list_request(None, None, None)["params"],
            json!({})
        );
    }

    #[test]
    fn agent_workspace_permissions_and_agent_chat_commands_parse() {
        assert_eq!(parse_chat_input("/workspace"), ChatCommand::Workspace(None));
        assert_eq!(
            parse_chat_input("/workspace /tmp/project dir"),
            ChatCommand::Workspace(Some("/tmp/project dir".into()))
        );
        assert_eq!(
            parse_chat_input("/workspacex"),
            ChatCommand::Unknown("/workspacex".into())
        );
        assert_eq!(
            parse_chat_input("/permissions"),
            ChatCommand::Permissions(None)
        );
        assert_eq!(
            parse_chat_input("/permissions allow deny"),
            ChatCommand::Permissions(Some(vec!["allow".into(), "deny".into()]))
        );
        assert_eq!(
            parse_chat_input("/agent"),
            ChatCommand::Agent(String::new())
        );
        assert_eq!(
            parse_chat_input("/agent read hello.txt"),
            ChatCommand::Agent("read hello.txt".into())
        );
        assert_eq!(
            parse_chat_input("/agentx"),
            ChatCommand::Unknown("/agentx".into())
        );
    }

    #[test]
    fn agent_stream_framer_decodes_split_frames_and_enforces_size_limit() {
        let (mut server, mut client) = UnixStream::pair().unwrap();
        let writer = thread::spawn(move || {
            let payload = format!("{}\n{}\n", json!({"frame":1}), json!({"frame":2}));
            let split = 8;
            server.write_all(&payload.as_bytes()[..split]).unwrap();
            server.flush().unwrap();
            thread::sleep(Duration::from_millis(20));
            server.write_all(&payload.as_bytes()[split..]).unwrap();
            server.flush().unwrap();
        });
        let mut framer = AgentStreamFramer::new(Duration::from_secs(5));
        assert_eq!(framer.next_frame(&mut client).unwrap(), json!({"frame":1}));
        assert_eq!(framer.next_frame(&mut client).unwrap(), json!({"frame":2}));
        writer.join().unwrap();

        let (mut server, mut client) = UnixStream::pair().unwrap();
        let writer = thread::spawn(move || {
            let _ = server.write_all(&vec![b'x'; MAX_RESPONSE_BYTES as usize + 1]);
            let _ = server.flush();
        });
        let mut framer = AgentStreamFramer::new(Duration::from_secs(5));
        let error = framer.next_frame(&mut client).unwrap_err();
        assert!(error.contains("size limit"), "{error}");
        drop(client);
        writer.join().unwrap();
    }

    #[test]
    fn agent_stream_handles_local_approval_on_the_same_connection() {
        let path = std::env::temp_dir().join(format!(
            "manacode-cli-agent-approval-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        let prompt = test_approval_prompt();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let request: Value = serde_json::from_str(line.trim_end()).unwrap();
            assert_eq!(request["id"], 1);
            assert_eq!(request["method"], manacode_ipc::AGENT_RUN_METHOD);
            assert_eq!(request["params"]["workspace_id"], "workspace-1");
            write_stream_frame(
                &mut stream,
                &manacode_ipc::agent_event_notification(
                    &json!(1),
                    &AgentEvent::SessionStarted {
                        session_id: "session-1".into(),
                        workspace_id: "workspace-1".into(),
                    },
                ),
            );
            write_stream_frame(
                &mut stream,
                &manacode_ipc::agent_event_notification(
                    &json!(1),
                    &AgentEvent::ApprovalRequired {
                        approval: prompt.clone(),
                    },
                ),
            );
            let mut response_line = String::new();
            reader.read_line(&mut response_line).unwrap();
            let response: Value = serde_json::from_str(response_line.trim_end()).unwrap();
            assert_eq!(response["id"], 2);
            assert_eq!(response["method"], manacode_ipc::APPROVAL_RESPOND_METHOD);
            assert_eq!(
                response["params"],
                json!({
                    "approval_id":"approval-1",
                    "request_hash":"hash-1",
                    "decision":"approve"
                })
            );
            write_stream_frame(
                &mut stream,
                &json!({
                    "jsonrpc":"2.0","id":2,
                    "result":{"approval_id":"approval-1","decision":"approve"}
                }),
            );
            write_stream_frame(
                &mut stream,
                &manacode_ipc::agent_event_notification(
                    &json!(1),
                    &AgentEvent::TextDelta {
                        content: "done".into(),
                    },
                ),
            );
            write_stream_frame(
                &mut stream,
                &json!({
                    "jsonrpc":"2.0","id":1,
                    "result":{"done":true,"session_id":"session-1","steps":2,"state":"completed"}
                }),
            );
        });
        let mut events = Vec::new();
        let mut asked = Vec::new();
        let cancellation = ChatCancellation::new();
        let result = stream_agent_rpc(
            path.clone(),
            make_agent_run_request("workspace-1", "write", Some("session-1")),
            Duration::from_secs(5),
            &cancellation,
            |approval| {
                asked.push(approval.approval_id.clone());
                Ok(Some(true))
            },
            |event| events.push(event.clone()),
        )
        .unwrap();
        server.join().unwrap();
        assert_eq!(
            result,
            AgentStreamResult {
                session_id: "session-1".into(),
                steps: 2,
                state: "completed".into(),
                content: "done".into(),
            }
        );
        assert_eq!(asked, vec!["approval-1"]);
        assert!(matches!(
            events.first(),
            Some(AgentEvent::SessionStarted { .. })
        ));
        assert!(events
            .iter()
            .any(|event| matches!(event, AgentEvent::TextDelta { content } if content == "done")));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn agent_stream_tolerates_expired_approval_resolution_race() {
        let path = std::env::temp_dir().join(format!(
            "manacode-cli-agent-expired-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        let prompt = test_approval_prompt();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            write_stream_frame(
                &mut stream,
                &manacode_ipc::agent_event_notification(
                    &json!(1),
                    &AgentEvent::ApprovalRequired { approval: prompt },
                ),
            );
            let mut response_line = String::new();
            reader.read_line(&mut response_line).unwrap();
            write_stream_frame(
                &mut stream,
                &json!({
                    "jsonrpc":"2.0","id":2,
                    "error":{"code":-32061,"message":"approval already resolved","data":{"kind":"approval_duplicate"}}
                }),
            );
            write_stream_frame(
                &mut stream,
                &manacode_ipc::agent_event_notification(
                    &json!(1),
                    &AgentEvent::ApprovalResolved {
                        approval_id: "approval-1".into(),
                        decision: "expired".into(),
                    },
                ),
            );
            write_stream_frame(
                &mut stream,
                &json!({
                    "jsonrpc":"2.0","id":1,
                    "result":{"done":true,"session_id":"session-1","steps":1,"state":"completed"}
                }),
            );
        });
        let cancellation = ChatCancellation::new();
        let result = stream_agent_rpc(
            path.clone(),
            make_agent_run_request("workspace-1", "write", Some("session-1")),
            Duration::from_secs(5),
            &cancellation,
            |_| Ok(Some(true)),
            |_| {},
        )
        .unwrap();
        server.join().unwrap();
        assert_eq!(result.state, "completed");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn agent_stream_timeout_without_local_decision_keeps_consuming_events() {
        let path = std::env::temp_dir().join(format!(
            "manacode-cli-agent-local-timeout-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        let prompt = test_approval_prompt();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            write_stream_frame(
                &mut stream,
                &manacode_ipc::agent_event_notification(
                    &json!(1),
                    &AgentEvent::ApprovalRequired { approval: prompt },
                ),
            );
            write_stream_frame(
                &mut stream,
                &manacode_ipc::agent_event_notification(
                    &json!(1),
                    &AgentEvent::ApprovalResolved {
                        approval_id: "approval-1".into(),
                        decision: "expired".into(),
                    },
                ),
            );
            write_stream_frame(
                &mut stream,
                &manacode_ipc::agent_event_notification(
                    &json!(1),
                    &AgentEvent::TextDelta {
                        content: "continued".into(),
                    },
                ),
            );
            write_stream_frame(
                &mut stream,
                &json!({
                    "jsonrpc":"2.0","id":1,
                    "result":{"done":true,"session_id":"session-1","steps":2,"state":"completed"}
                }),
            );
        });
        let mut events = Vec::new();
        let cancellation = ChatCancellation::new();
        let result = stream_agent_rpc(
            path.clone(),
            make_agent_run_request("workspace-1", "write", Some("session-1")),
            Duration::from_secs(5),
            &cancellation,
            |_| Ok(None),
            |event| events.push(event.clone()),
        )
        .unwrap();
        server.join().unwrap();
        assert_eq!(result.content, "continued");
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ApprovalResolved { decision, .. } if decision == "expired"
        )));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn agent_stream_cancellation_shuts_down_the_connection() {
        let path = std::env::temp_dir().join(format!(
            "manacode-cli-agent-cancel-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        let (accepted_tx, accepted_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            write_stream_frame(
                &mut stream,
                &manacode_ipc::agent_event_notification(
                    &json!(1),
                    &AgentEvent::SessionStarted {
                        session_id: "session-1".into(),
                        workspace_id: "workspace-1".into(),
                    },
                ),
            );
            accepted_tx.send(()).unwrap();
            let mut after = Vec::new();
            reader.read_to_end(&mut after).unwrap();
            assert!(after.is_empty());
        });
        let cancellation = ChatCancellation::new();
        let worker_cancel = cancellation.clone();
        let worker_path = path.clone();
        let worker = thread::spawn(move || {
            stream_agent_rpc(
                worker_path,
                make_agent_run_request("workspace-1", "inspect", Some("session-1")),
                Duration::from_secs(5),
                &worker_cancel,
                |_| Ok(Some(true)),
                |_| {},
            )
        });
        accepted_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        thread::sleep(Duration::from_millis(50));
        cancellation.cancel();
        let error = worker.join().unwrap().unwrap_err();
        server.join().unwrap();
        assert_eq!(error, "agent cancelled");
        let _ = std::fs::remove_file(&path);
    }
}
