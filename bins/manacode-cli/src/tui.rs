//! Terminal interface for the daemon-backed interactive chat.

use super::{
    format_limits_status, make_agent_run_request, make_chat_stream_request,
    make_limits_custom_request, make_limits_get_request, make_limits_profile_request,
    make_ollama_request, make_permissions_get_request, make_permissions_set_request,
    parse_approval_policy, parse_limit_overrides, parse_limits_status_limits, rpc,
    stream_agent_rpc, stream_chat_rpc, AgentEvent, ApprovalPrompt, ChatCancellation, ChatCommand,
    Conversation, LimitProfile, LimitsInput, OllamaCommand, AGENT_RESPONSE_TIMEOUT,
    CHAT_RESPONSE_TIMEOUT, RESPONSE_TIMEOUT,
};
use crossterm::{
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyModifiers,
        MouseButton, MouseEvent, MouseEventKind,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use manacode_ipc::ChatStreamNotification;
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Paragraph, Wrap},
    Terminal,
};
use serde_json::{json, Value};
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::Duration,
};

const MOUSE_SCROLL_LINES: usize = 3;

#[derive(Debug)]
struct Message {
    role: &'static str,
    content: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct DocPos {
    row: usize,
    col: usize,
}

#[derive(Debug, Clone, Copy)]
struct Selection {
    anchor: DocPos,
    focus: DocPos,
}

impl Selection {
    fn new(pos: DocPos) -> Self {
        Self {
            anchor: pos,
            focus: pos,
        }
    }

    fn normalized(self) -> (DocPos, DocPos) {
        if self.anchor <= self.focus {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        }
    }

    fn is_empty(self) -> bool {
        self.anchor == self.focus
    }
}

#[derive(Debug, Clone)]
struct DisplayRow {
    text: String,
    style: Style,
    source_line: usize,
}

#[derive(Debug)]
struct ScrollState {
    offset: usize,
    follow_tail: bool,
    viewport_width: usize,
    viewport_height: usize,
    total_rows: usize,
}

impl Default for ScrollState {
    fn default() -> Self {
        Self {
            offset: 0,
            follow_tail: true,
            viewport_width: 80,
            viewport_height: 0,
            total_rows: 0,
        }
    }
}

impl ScrollState {
    fn max_offset(&self) -> usize {
        self.total_rows.saturating_sub(self.viewport_height)
    }

    fn update(&mut self, width: usize, height: usize, total_rows: usize) {
        self.viewport_width = width.max(1);
        self.viewport_height = height;
        self.total_rows = total_rows;
        let max = self.max_offset();
        if self.follow_tail {
            self.offset = max;
        } else {
            self.offset = self.offset.min(max);
            self.follow_tail = self.offset >= max;
        }
    }

    fn scroll_up(&mut self, lines: usize) {
        self.offset = self.offset.saturating_sub(lines);
        self.follow_tail = self.offset >= self.max_offset();
    }

    fn scroll_down(&mut self, lines: usize) {
        self.offset = self.offset.saturating_add(lines).min(self.max_offset());
        self.follow_tail = self.offset >= self.max_offset();
    }

    fn page_lines(&self) -> usize {
        self.viewport_height.saturating_sub(1).max(1)
    }

    fn page_up(&mut self) {
        let lines = self.page_lines();
        self.scroll_up(lines);
    }

    fn page_down(&mut self) {
        let lines = self.page_lines();
        self.scroll_down(lines);
    }

    fn reset(&mut self) {
        self.offset = 0;
        self.follow_tail = true;
        self.total_rows = 0;
    }
}

#[derive(Debug, Default)]
struct App {
    conversation: Conversation,
    messages: Vec<Message>,
    input: String,
    models: Vec<String>,
    limits: Option<Value>,
    custom_limits_mode: bool,
    status: String,
    workspace: String,
    workspace_id: Option<String>,
    permissions: Option<Value>,
    pending_approval: Option<ApprovalPrompt>,
    approval_sender: Option<Sender<bool>>,
    agent_session_counter: u64,
    busy: bool,
    scroll: ScrollState,
    selection: Option<Selection>,
    selecting: bool,
    conversation_area: Rect,
    active_chat: Option<ChatCancellation>,
    streaming_message: Option<usize>,
}

enum ResultKind {
    ChatDelta(String),
    ChatToolCalls(usize),
    ChatFinished(Vec<Value>, Result<String, String>),
    AgentEvent(AgentEvent),
    ApprovalExpired,
    AgentFinished(Result<(), String>),
    Models(Result<Value, String>),
    Select(String, Result<Value, String>),
    Limits(Result<Value, String>, bool),
    LimitsChanged(String, Result<Value, String>),
    Workspace(Result<Value, String>),
    Permissions(Result<Value, String>, bool),
    PermissionsChanged(Result<Value, String>),
}

pub(super) fn run(path: PathBuf, conversation: Conversation) -> Result<(), String> {
    let mut app = App {
        conversation,
        status: "Connected to MANACODE daemon".into(),
        workspace: std::env::current_dir()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|_| "unknown".into()),
        ..App::default()
    };
    let (tx, rx) = mpsc::channel();
    request_models(path.clone(), tx.clone());
    request_limits(path.clone(), tx.clone(), false);
    request_permissions(path.clone(), tx.clone(), false);
    app.busy = true;

    enable_raw_mode().map_err(|error| format!("could not enable terminal input: {error}"))?;
    let mut stdout = io::stdout();
    if let Err(error) = execute!(stdout, EnterAlternateScreen) {
        let _ = disable_raw_mode();
        return Err(format!("could not enter terminal screen: {error}"));
    }
    if let Err(error) = execute!(stdout, EnableMouseCapture) {
        let _ = restore_terminal();
        return Err(format!("could not enable mouse support: {error}"));
    }
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = match Terminal::new(backend) {
        Ok(terminal) => terminal,
        Err(error) => {
            let _ = restore_terminal();
            return Err(error.to_string());
        }
    };

    let result = event_loop(&mut terminal, &mut app, &path, &tx, &rx);
    drop(terminal);
    restore_terminal().map_err(|error| error.to_string())?;
    result
}

fn restore_terminal() -> io::Result<()> {
    let screen = execute!(io::stdout(), DisableMouseCapture, LeaveAlternateScreen);
    let raw = disable_raw_mode();
    screen?;
    raw
}

fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    path: &Path,
    tx: &Sender<ResultKind>,
    rx: &Receiver<ResultKind>,
) -> Result<(), String> {
    loop {
        while let Ok(result) = rx.try_recv() {
            apply_result(app, result);
        }
        terminal
            .draw(|frame| draw(frame, app))
            .map_err(|error| error.to_string())?;
        if event::poll(Duration::from_millis(16)).map_err(|error| error.to_string())? {
            match event::read().map_err(|error| error.to_string())? {
                Event::Key(key) if key.kind == event::KeyEventKind::Press => {
                    if handle_key(app, key, path, tx) {
                        return Ok(());
                    }
                }
                Event::Mouse(mouse) => {
                    if let Some(copied) = handle_mouse(app, mouse) {
                        match copy_to_clipboard(&copied) {
                            Ok(()) => {
                                app.status = format!(
                                    "Copied {} character(s) to clipboard",
                                    copied.chars().count()
                                );
                            }
                            Err(error) => app.status = format!("Clipboard copy failed: {error}"),
                        }
                    }
                }
                Event::Resize(_, _) => {}
                _ => {}
            }
        }
    }
}

fn apply_result(app: &mut App, result: ResultKind) {
    if !matches!(
        &result,
        ResultKind::ChatDelta(_)
            | ResultKind::ChatToolCalls(_)
            | ResultKind::AgentEvent(_)
            | ResultKind::ApprovalExpired
    ) {
        app.busy = false;
    }
    match result {
        ResultKind::ChatDelta(content) => {
            if let Some(index) = app.streaming_message {
                if let Some(message) = app.messages.get_mut(index) {
                    message.content.push_str(&content);
                }
            }
            app.status = "MANACODE is responding…".into();
        }
        ResultKind::ChatToolCalls(count) => {
            app.status = format!("Model requested {count} tool call(s)");
        }
        ResultKind::ChatFinished(pending, Ok(content)) => {
            if let Some(index) = app.streaming_message.take() {
                if let Some(message) = app.messages.get_mut(index) {
                    message.content = content.clone();
                } else {
                    app.messages.push(Message {
                        role: "MANACODE",
                        content: content.clone(),
                    });
                }
            } else {
                app.messages.push(Message {
                    role: "MANACODE",
                    content: content.clone(),
                });
            }
            app.conversation.accept_response(pending, &content);
            app.active_chat = None;
            app.status = "Response complete".into();
        }
        ResultKind::ChatFinished(_, Err(error)) => {
            app.active_chat = None;
            if let Some(index) = app.streaming_message.take() {
                if app
                    .messages
                    .get(index)
                    .is_some_and(|message| message.content.is_empty())
                {
                    app.messages.remove(index);
                }
            }
            app.status = if error == "chat cancelled" {
                "Chat cancelled".into()
            } else {
                format!("Chat error: {error}")
            };
        }
        ResultKind::Models(Ok(value)) => {
            app.models = value
                .get("models")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|entry| entry.get("name").and_then(Value::as_str).map(str::to_owned))
                .collect();
            app.conversation.model = value
                .get("selected_model")
                .and_then(Value::as_str)
                .map(str::to_owned);
            app.status = "Connected to MANACODE daemon".into();
        }
        ResultKind::Models(Err(error)) => app.status = format!("Provider unavailable: {error}"),
        ResultKind::Select(name, Ok(_)) => {
            app.conversation.model = Some(name.clone());
            app.status = format!("Model selected: {name}");
        }
        ResultKind::Select(_, Err(error)) => app.status = format!("Model switch failed: {error}"),
        ResultKind::Limits(Ok(value), display) => {
            app.limits = Some(value.clone());
            if display {
                let profile = value
                    .get("profile")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                app.status = format!("Limits profile: {profile}");
                app.messages.push(Message {
                    role: "LIMITS",
                    content: format_limits_status(&value),
                });
            }
        }
        ResultKind::Limits(Err(error), display) => {
            if display {
                app.status = format!("Limits error: {error}");
                app.messages.push(Message {
                    role: "LIMITS",
                    content: format!("Could not load limits: {error}"),
                });
            } else {
                app.status = format!("Limits unavailable: {error}");
            }
        }
        ResultKind::LimitsChanged(label, Ok(value)) => {
            app.limits = Some(value.clone());
            let profile = value
                .get("profile")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            app.status = format!("{label} · profile {profile}");
            app.messages.push(Message {
                role: "LIMITS",
                content: format!("{label}\n{}", format_limits_status(&value)),
            });
        }
        ResultKind::LimitsChanged(_, Err(error)) => {
            app.status = format!("Limits update failed: {error}");
            app.messages.push(Message {
                role: "LIMITS",
                content: format!("Limits update failed: {error}"),
            });
        }
        ResultKind::AgentEvent(event) => apply_agent_event(app, event),
        ResultKind::ApprovalExpired => {
            app.pending_approval = None;
            app.approval_sender = None;
            app.status = "Approval request timed out".into();
        }
        ResultKind::AgentFinished(Ok(())) => {
            app.active_chat = None;
            app.pending_approval = None;
            app.approval_sender = None;
            if let Some(index) = app.streaming_message.take() {
                if app
                    .messages
                    .get(index)
                    .is_some_and(|message| message.content.is_empty())
                {
                    app.messages.remove(index);
                }
            }
            app.status = "Agent run complete".into();
        }
        ResultKind::AgentFinished(Err(error)) => {
            app.active_chat = None;
            app.pending_approval = None;
            app.approval_sender = None;
            if let Some(index) = app.streaming_message.take() {
                if app
                    .messages
                    .get(index)
                    .is_some_and(|message| message.content.is_empty())
                {
                    app.messages.remove(index);
                }
            }
            app.status = if error.to_ascii_lowercase().contains("cancelled") {
                "Agent cancelled".into()
            } else {
                format!("Agent error: {error}")
            };
        }
        ResultKind::Workspace(Ok(value)) => {
            let id = value.get("id").and_then(Value::as_str).map(str::to_owned);
            let name = value
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("workspace")
                .to_owned();
            if let Some(id) = id {
                app.workspace = format!("{name} ({id})");
                app.workspace_id = Some(id);
                app.status = format!("Workspace registered: {name}");
            } else {
                app.status = "Workspace registration returned no identifier".into();
            }
        }
        ResultKind::Workspace(Err(error)) => {
            app.status = format!("Workspace registration failed: {error}");
        }
        ResultKind::Permissions(Ok(value), display) => {
            app.permissions = Some(value.clone());
            if display {
                app.status = "Permissions loaded".into();
                app.messages.push(Message {
                    role: "PERMISSIONS",
                    content: format_permissions(&value),
                });
            }
        }
        ResultKind::Permissions(Err(error), display) => {
            if display {
                app.status = format!("Permissions error: {error}");
                app.messages.push(Message {
                    role: "PERMISSIONS",
                    content: format!("Could not load permissions: {error}"),
                });
            } else {
                app.status = format!("Permissions unavailable: {error}");
            }
        }
        ResultKind::PermissionsChanged(Ok(value)) => {
            app.permissions = Some(value.clone());
            app.status = "Permissions updated".into();
            app.messages.push(Message {
                role: "PERMISSIONS",
                content: format_permissions(&value),
            });
        }
        ResultKind::PermissionsChanged(Err(error)) => {
            app.status = format!("Permissions update failed: {error}");
            app.messages.push(Message {
                role: "PERMISSIONS",
                content: format!("Permissions update failed: {error}"),
            });
        }
    }
}

fn format_permissions(value: &Value) -> String {
    format!(
        "Permission policy\n  file_write: {}\n  command: {}",
        value
            .get("file_write")
            .and_then(Value::as_str)
            .unwrap_or("unknown"),
        value
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
    )
}

fn apply_agent_event(app: &mut App, event: AgentEvent) {
    match event {
        AgentEvent::SessionStarted {
            session_id,
            workspace_id,
        } => {
            app.status = format!("Agent session {session_id} in {workspace_id}");
        }
        AgentEvent::StepStarted { step } => {
            app.status = format!("Agent step {step}");
        }
        AgentEvent::TextDelta { content } => {
            if let Some(index) = app.streaming_message {
                if let Some(message) = app.messages.get_mut(index) {
                    message.content.push_str(&content);
                }
            }
            app.scroll.follow_tail = true;
            app.status = "Agent is responding…".into();
        }
        AgentEvent::ApprovalRequired { approval } => {
            app.status = format!(
                "Approval required: {} ({}) · y approve · n deny",
                approval.tool, approval.summary
            );
            let mut content = format!(
                "Approval required\n  tool: {} ({})\n  summary: {}\n  workspace: {}\n  timeout: {} ms",
                approval.tool,
                approval.category,
                approval.summary,
                approval.workspace_id,
                approval.timeout_ms
            );
            if approval.unsandboxed_command {
                content.push_str(
                    "\n  WARNING: command execution is unsandboxed and runs with the daemon user's full privileges.",
                );
            }
            if !approval.details.is_null() {
                content.push_str(&format!("\n  details: {}", approval.details));
            }
            content.push_str("\n  Press y to approve, n to deny, or Esc to cancel.");
            app.messages.push(Message {
                role: "APPROVAL",
                content,
            });
            app.scroll.follow_tail = true;
            app.pending_approval = Some(approval);
        }
        AgentEvent::ApprovalResolved { decision, .. } => {
            app.pending_approval = None;
            app.approval_sender = None;
            app.status = format!("Approval {decision}");
        }
        AgentEvent::ToolStarted { tool, .. } => {
            app.status = format!("Running {tool}…");
        }
        AgentEvent::ToolDenied { tool, reason, .. } => {
            app.status = format!("Tool {tool} denied: {reason}");
            app.messages.push(Message {
                role: "TOOL",
                content: format!("{tool} denied: {reason}"),
            });
            app.scroll.follow_tail = true;
        }
        AgentEvent::ToolCompleted {
            tool,
            outcome,
            duration_ms,
            ..
        } => {
            app.status = format!("Tool {tool} finished: {outcome}");
            app.messages.push(Message {
                role: "TOOL",
                content: format!("{tool} {outcome} ({duration_ms} ms)"),
            });
            app.scroll.follow_tail = true;
        }
        AgentEvent::Completed { session_id, steps } => {
            app.status = format!("Agent session {session_id} completed in {steps} step(s)");
        }
        AgentEvent::Failed { code, message, .. } => {
            app.status = format!("Agent failed ({code}): {message}");
        }
        AgentEvent::Cancelled { .. } => {
            app.status = "Agent cancelled".into();
        }
    }
}

fn request_cancel(app: &mut App) {
    if let Some(active) = &app.active_chat {
        active.cancel();
        app.status = "Cancelling response…".into();
    }
    app.pending_approval = None;
    app.approval_sender = None;
}

fn handle_key(app: &mut App, key: KeyEvent, path: &Path, tx: &Sender<ResultKind>) -> bool {
    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
        if app.active_chat.is_some() {
            request_cancel(app);
            return false;
        }
        return true;
    }
    if key.code == KeyCode::Char('d')
        && key.modifiers.contains(KeyModifiers::CONTROL)
        && app.input.is_empty()
    {
        return true;
    }
    if app.pending_approval.is_some() {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                if let Some(sender) = app.approval_sender.take() {
                    let _ = sender.send(true);
                }
                app.pending_approval = None;
                app.status = "Approval granted".into();
            }
            KeyCode::Char('n') | KeyCode::Char('N') => {
                if let Some(sender) = app.approval_sender.take() {
                    let _ = sender.send(false);
                }
                app.pending_approval = None;
                app.status = "Approval denied".into();
            }
            KeyCode::Esc => request_cancel(app),
            _ => {}
        }
        return false;
    }
    match key.code {
        KeyCode::Esc if app.custom_limits_mode => {
            app.custom_limits_mode = false;
            app.input.clear();
            app.status = "Custom limits cancelled".into();
        }
        KeyCode::Esc if app.active_chat.is_some() => request_cancel(app),
        KeyCode::Esc => return true,
        KeyCode::PageUp => app.scroll.page_up(),
        KeyCode::PageDown => app.scroll.page_down(),
        KeyCode::Up if app.input.is_empty() => app.scroll.scroll_up(1),
        KeyCode::Down if app.input.is_empty() => app.scroll.scroll_down(1),
        KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => app.input.push('\n'),
        KeyCode::Enter => return submit(app, path, tx),
        KeyCode::Backspace => {
            app.input.pop();
        }
        KeyCode::Char(ch) if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT => {
            app.input.push(ch)
        }
        _ => {}
    }
    false
}

fn submit(app: &mut App, path: &Path, tx: &Sender<ResultKind>) -> bool {
    if app.pending_approval.is_some() {
        return false;
    }
    let input = std::mem::take(&mut app.input);
    let trimmed = input.trim();
    if trimmed.is_empty() || app.busy {
        return false;
    }
    if app.custom_limits_mode {
        if trimmed.eq_ignore_ascii_case("cancel") {
            app.custom_limits_mode = false;
            app.status = "Custom limits cancelled".into();
            return false;
        }
        app.custom_limits_mode = false;
        app.busy = true;
        app.status = "Applying custom limits…".into();
        apply_custom_limits(path.to_path_buf(), trimmed.to_owned(), tx.clone());
        return false;
    }
    if !trimmed.starts_with('/') {
        let pending = app.conversation.pending_turn(trimmed);
        app.messages.push(Message {
            role: "YOU",
            content: trimmed.into(),
        });
        app.streaming_message = Some(app.messages.len());
        app.messages.push(Message {
            role: "MANACODE",
            content: String::new(),
        });
        app.scroll.follow_tail = true;
        app.status = "MANACODE is responding…".into();
        app.busy = true;
        let cancel = ChatCancellation::new();
        app.active_chat = Some(cancel.clone());
        let path = path.to_path_buf();
        let tx = tx.clone();
        let pending_clone = pending.clone();
        thread::spawn(move || {
            let event_tx = tx.clone();
            let result = stream_chat_rpc(
                path,
                make_chat_stream_request(&pending_clone),
                CHAT_RESPONSE_TIMEOUT,
                &cancel,
                move |notification| match notification {
                    ChatStreamNotification::Delta(content) => {
                        let _ = event_tx.send(ResultKind::ChatDelta(content.clone()));
                    }
                    ChatStreamNotification::ToolCalls(tool_calls) => {
                        let _ = event_tx.send(ResultKind::ChatToolCalls(tool_calls.len()));
                    }
                },
            )
            .map(|result| result.content);
            let _ = tx.send(ResultKind::ChatFinished(pending, result));
        });
        return false;
    }
    match super::parse_chat_input(trimmed) {
        ChatCommand::Help => {
            app.status =
                "/help  /model [name]  /models  /limits [profile|custom|reset]  /workspace <path>  /permissions [file_write command]  /agent <prompt>  /clear  /exit  ·  PgUp/PgDn/wheel scroll · drag select copies · Enter send · Shift+Enter newline"
                    .into()
        }
        ChatCommand::Workspace(None) => {
            app.status = format!(
                "Workspace: {} · use /workspace <path> to register a directory",
                app.workspace_id.as_deref().unwrap_or("none registered")
            );
        }
        ChatCommand::Workspace(Some(root)) => {
            app.busy = true;
            app.status = "Registering workspace…".into();
            let root = root.clone();
            let path = path.to_path_buf();
            let tx = tx.clone();
            thread::spawn(move || {
                let result = rpc(
                    path,
                    json!({
                        "jsonrpc":"2.0","id":1,"method":"workspace.register",
                        "params":{"root":root}
                    }),
                    RESPONSE_TIMEOUT,
                );
                let _ = tx.send(ResultKind::Workspace(result));
            });
        }
        ChatCommand::Permissions(None) => {
            app.busy = true;
            app.status = "Loading permissions…".into();
            request_permissions(path.to_path_buf(), tx.clone(), true);
        }
        ChatCommand::Permissions(Some(args)) => {
            if args.len() != 2 {
                app.status = "Usage: /permissions [file_write command]".into();
            } else {
                let file_write = parse_approval_policy(&args[0]);
                let command = parse_approval_policy(&args[1]);
                match (file_write, command) {
                    (Ok(file_write), Ok(command)) => {
                        app.busy = true;
                        app.status = "Updating permissions…".into();
                        let path = path.to_path_buf();
                        let tx = tx.clone();
                        thread::spawn(move || {
                            let result = rpc(
                                path,
                                make_permissions_set_request(file_write, command),
                                RESPONSE_TIMEOUT,
                            );
                            let _ = tx.send(ResultKind::PermissionsChanged(result));
                        });
                    }
                    (Err(error), _) | (_, Err(error)) => app.status = error,
                }
            }
        }
        ChatCommand::Agent(prompt) => {
            if prompt.is_empty() {
                app.status = "Usage: /agent <prompt> (register a workspace with /workspace first)"
                    .into();
            } else if let Some(workspace_id) = app.workspace_id.clone() {
                start_agent_run(app, path, &workspace_id, &prompt, tx);
            } else {
                app.status = "Register a workspace first with /workspace <path>".into();
            }
        }
        ChatCommand::Limits(limits) => match limits {
            LimitsInput::Show => {
                app.busy = true;
                app.status = "Loading limits…".into();
                request_limits(path.to_path_buf(), tx.clone(), true);
            }
            LimitsInput::Profile(profile) => {
                app.busy = true;
                app.status = format!("Applying {profile} limits…");
                apply_limits_profile(
                    path.to_path_buf(),
                    profile,
                    format!("Limits profile set to {profile}"),
                    tx.clone(),
                );
            }
            LimitsInput::Reset => {
                app.busy = true;
                app.status = "Restoring balanced defaults…".into();
                apply_limits_profile(
                    path.to_path_buf(),
                    LimitProfile::Balanced,
                    "Limits reset to balanced defaults".into(),
                    tx.clone(),
                );
            }
            LimitsInput::Custom(overrides) => {
                if overrides.trim().is_empty() {
                    app.custom_limits_mode = true;
                    app.status =
                        "Custom limits: enter KEY=VALUE overrides · Enter apply · Esc cancel"
                            .into();
                } else {
                    app.busy = true;
                    app.status = "Applying custom limits…".into();
                    apply_custom_limits(
                        path.to_path_buf(),
                        overrides.trim().to_owned(),
                        tx.clone(),
                    );
                }
            }
        },
        ChatCommand::Model(None) => {
            app.status = format!(
                "Current model: {}",
                app.conversation.model.as_deref().unwrap_or("none selected")
            )
        }
        ChatCommand::Model(Some(name)) => {
            app.busy = true;
            app.status = format!("Selecting {name}…");
            let path = path.to_path_buf();
            let tx = tx.clone();
            let selected = name.clone();
            thread::spawn(move || {
                let result = rpc(
                    path,
                    serde_json::json!({"jsonrpc":"2.0","id":1,"method":"ollama.select_model","params":{"model":selected}}),
                    RESPONSE_TIMEOUT,
                );
                let _ = tx.send(ResultKind::Select(name, result));
            });
        }
        ChatCommand::Models => {
            app.busy = true;
            request_models(path.to_path_buf(), tx.clone());
            app.status = "Refreshing models…".into();
        }
        ChatCommand::Clear => {
            app.messages.clear();
            app.conversation.history.clear();
            app.scroll.reset();
            app.selection = None;
            app.selecting = false;
            app.status = "Conversation cleared".into();
        }
        ChatCommand::Exit => return true,
        ChatCommand::Unknown(command) => {
            app.status = format!("Unknown command: {command} · use /help")
        }
        ChatCommand::Message(_) => {}
    }
    false
}

fn start_agent_run(
    app: &mut App,
    path: &Path,
    workspace_id: &str,
    prompt: &str,
    tx: &Sender<ResultKind>,
) {
    app.agent_session_counter = app.agent_session_counter.saturating_add(1);
    let session_id = format!("tui-{}-{}", std::process::id(), app.agent_session_counter);
    app.messages.push(Message {
        role: "YOU",
        content: prompt.to_owned(),
    });
    app.streaming_message = Some(app.messages.len());
    app.messages.push(Message {
        role: "MANACODE",
        content: String::new(),
    });
    app.scroll.follow_tail = true;
    app.status = "Starting agent session…".into();
    app.busy = true;
    let cancel = ChatCancellation::new();
    app.active_chat = Some(cancel.clone());
    let (approval_tx, approval_rx) = mpsc::channel::<bool>();
    app.approval_sender = Some(approval_tx);
    let path = path.to_path_buf();
    let request = make_agent_run_request(workspace_id, prompt, Some(&session_id));
    let tx = tx.clone();
    let cancel_for_worker = cancel.clone();
    thread::spawn(move || {
        let event_tx = tx.clone();
        let expiry_tx = tx.clone();
        let result = stream_agent_rpc(
            path,
            request,
            AGENT_RESPONSE_TIMEOUT,
            &cancel_for_worker,
            move |approval| {
                let timeout = Duration::from_millis(approval.timeout_ms.max(1));
                match approval_rx.recv_timeout(timeout) {
                    Ok(approved) => Ok(Some(approved)),
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        let _ = expiry_tx.send(ResultKind::ApprovalExpired);
                        Ok(None)
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        Err("agent approval cancelled".to_owned())
                    }
                }
            },
            move |event| {
                let _ = event_tx.send(ResultKind::AgentEvent(event.clone()));
            },
        )
        .map(|_| ());
        let _ = tx.send(ResultKind::AgentFinished(result));
    });
}

fn request_permissions(path: PathBuf, tx: Sender<ResultKind>, display: bool) {
    thread::spawn(move || {
        let result = rpc(path, make_permissions_get_request(), RESPONSE_TIMEOUT);
        let _ = tx.send(ResultKind::Permissions(result, display));
    });
}

fn request_models(path: PathBuf, tx: Sender<ResultKind>) {
    thread::spawn(move || {
        let result = rpc(
            path,
            make_ollama_request(OllamaCommand::Models),
            RESPONSE_TIMEOUT,
        );
        let _ = tx.send(ResultKind::Models(result));
    });
}

fn request_limits(path: PathBuf, tx: Sender<ResultKind>, display: bool) {
    thread::spawn(move || {
        let result = rpc(path, make_limits_get_request(), RESPONSE_TIMEOUT);
        let _ = tx.send(ResultKind::Limits(result, display));
    });
}

fn apply_limits_profile(
    path: PathBuf,
    profile: LimitProfile,
    label: String,
    tx: Sender<ResultKind>,
) {
    thread::spawn(move || {
        let result = rpc(path, make_limits_profile_request(profile), RESPONSE_TIMEOUT);
        let _ = tx.send(ResultKind::LimitsChanged(label, result));
    });
}

fn apply_custom_limits(path: PathBuf, overrides: String, tx: Sender<ResultKind>) {
    thread::spawn(move || {
        let result =
            rpc(path.clone(), make_limits_get_request(), RESPONSE_TIMEOUT).and_then(|status| {
                let base = parse_limits_status_limits(&status)?;
                let custom = parse_limit_overrides(base, &overrides)?;
                rpc(path, make_limits_custom_request(custom), RESPONSE_TIMEOUT)
            });
        let _ = tx.send(ResultKind::LimitsChanged(
            "Custom limits applied".into(),
            result,
        ));
    });
}

fn draw(frame: &mut ratatui::Frame<'_>, app: &mut App) {
    let area = frame.area();
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(5),
            Constraint::Length(5),
            Constraint::Length(1),
        ])
        .split(area);
    let model = app
        .conversation
        .model
        .as_deref()
        .unwrap_or("no model selected");
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                " MANACODE ",
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("│ Ollama  ", Style::default().fg(Color::DarkGray)),
            Span::styled(model, Style::default().fg(Color::Gray)),
            Span::styled("  Session 01  ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                "●",
                Style::default().fg(if app.status.starts_with("Provider unavailable") {
                    Color::Gray
                } else {
                    Color::White
                }),
            ),
            Span::styled(" daemon", Style::default().fg(Color::DarkGray)),
        ]))
        .block(
            Block::default()
                .borders(Borders::BOTTOM)
                .border_style(Style::default().fg(Color::DarkGray)),
        ),
        rows[0],
    );
    let (conversation_area, sidebar_area) = if rows[1].width > 105 && rows[1].height > 8 {
        let columns = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(60), Constraint::Length(30)])
            .split(rows[1]);
        (columns[0], Some(columns[1]))
    } else {
        (rows[1], None)
    };
    let conversation_block = Block::default()
        .title(" Conversation ")
        .borders(Borders::LEFT)
        .border_style(Style::default().fg(Color::DarkGray));
    let conversation_inner = conversation_block.inner(conversation_area);
    let wrap_width = usize::from(conversation_inner.width.max(1));
    let display_rows = conversation_rows(app, wrap_width);
    if app.scroll.viewport_width != wrap_width {
        app.selection = None;
        app.selecting = false;
    }
    app.scroll.update(
        wrap_width,
        usize::from(conversation_inner.height),
        display_rows.len(),
    );
    app.conversation_area = conversation_inner;
    let visible_lines: Vec<Line<'static>> = display_rows
        .iter()
        .skip(app.scroll.offset)
        .take(usize::from(conversation_inner.height))
        .map(|row| Line::from(Span::styled(row.text.clone(), row.style)))
        .collect();
    frame.render_widget(
        Paragraph::new(Text::from(visible_lines)).block(conversation_block),
        conversation_area,
    );
    draw_selection(frame, app, &display_rows, conversation_inner);
    let prompt = if app.pending_approval.is_some() {
        "Approval required · y approve · n deny · Esc cancel"
    } else if app.custom_limits_mode {
        "Custom limits · KEY=VALUE overrides · Enter apply · Esc cancel"
    } else if app.active_chat.is_some() {
        "Streaming · Esc cancel · Ctrl+C cancel"
    } else if app.busy {
        "Working…"
    } else {
        "Message · Enter send · Shift+Enter newline"
    };
    let input_lines = app.input.lines().map(Line::from).collect::<Vec<_>>();
    let input_area = Paragraph::new(Text::from(input_lines))
        .wrap(Wrap { trim: false })
        .block(
            Block::default()
                .title(prompt)
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Gray)),
        );
    frame.render_widget(input_area, rows[2]);
    let input_lines = app.input.lines().count().max(1) as u16;
    let cursor_x = rows[2]
        .x
        .saturating_add(1)
        .saturating_add(app.input.lines().last().unwrap_or_default().chars().count() as u16)
        .min(rows[2].right().saturating_sub(1));
    let cursor_y = rows[2]
        .y
        .saturating_add(input_lines)
        .min(rows[2].bottom().saturating_sub(1));
    frame.set_cursor_position((cursor_x, cursor_y));
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                " /help  /model  /models  /limits  /workspace  /permissions  /agent  /clear  /exit  ",
                Style::default().fg(Color::DarkGray),
            ),
            Span::styled("│ ", Style::default().fg(Color::Gray)),
            Span::styled(&app.status, Style::default().fg(Color::Gray)),
        ])),
        rows[3],
    );
    if let Some(sidebar_area) = sidebar_area {
        draw_sidebar(frame, app, sidebar_area);
    }
}

fn display_width(text: &str) -> usize {
    Span::raw(text).width()
}

fn wrap_into(
    rows: &mut Vec<DisplayRow>,
    text: &str,
    style: Style,
    source_line: usize,
    max_width: usize,
) {
    let max_width = max_width.max(1);
    if text.is_empty() {
        rows.push(DisplayRow {
            text: String::new(),
            style,
            source_line,
        });
        return;
    }
    let mut start = 0usize;
    while start < text.len() {
        let mut end = start;
        let mut last_break = None;
        for (offset, ch) in text[start..].char_indices() {
            let next = start + offset + ch.len_utf8();
            if display_width(&text[start..next]) > max_width {
                break;
            }
            end = next;
            if ch.is_whitespace() {
                last_break = Some(next);
            }
        }
        if end == start {
            let ch = text[start..].chars().next().expect("non-empty slice");
            end = start + ch.len_utf8();
        } else if end < text.len() {
            if let Some(break_at) = last_break {
                if break_at < end && break_at > start {
                    end = break_at;
                }
            }
        }
        rows.push(DisplayRow {
            text: text[start..end].to_owned(),
            style,
            source_line,
        });
        start = end;
    }
}

fn conversation_rows(app: &App, max_width: usize) -> Vec<DisplayRow> {
    let mut rows = Vec::new();
    let mut source_line = 0usize;
    let mut push = |text: String, style: Style| {
        let id = source_line;
        source_line += 1;
        wrap_into(&mut rows, &text, style, id, max_width);
    };
    if app.messages.is_empty() {
        push(
            "  Welcome to MANACODE".into(),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        );
        push(
            "  Your local AI workspace is ready. Type a message or /help.".into(),
            Style::default().fg(Color::DarkGray),
        );
    }
    for message in &app.messages {
        push(String::new(), Style::default());
        push(
            format!("  {}", message.role),
            Style::default()
                .fg(if message.role == "YOU" {
                    Color::Gray
                } else {
                    Color::White
                })
                .add_modifier(Modifier::BOLD),
        );
        let mut in_code = false;
        for line in message.content.lines() {
            if line.trim_start().starts_with("```") {
                in_code = !in_code;
                push(
                    "  ─────────────────────────────────────".into(),
                    Style::default().fg(Color::DarkGray),
                );
            } else if in_code {
                push(
                    format!("  {line}"),
                    Style::default().fg(Color::Gray).bg(Color::Black),
                );
            } else {
                push(format!("  {line}"), Style::default());
            }
        }
    }
    rows
}

fn slice_by_cells(text: &str, start_col: usize, end_col: usize) -> String {
    if start_col >= end_col || text.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    let mut cell = 0usize;
    for (offset, ch) in text.char_indices() {
        let end_offset = offset + ch.len_utf8();
        let next_cell = display_width(&text[..end_offset]);
        if next_cell <= start_col {
            cell = next_cell;
            continue;
        }
        if cell >= end_col {
            if next_cell == cell && !out.is_empty() {
                out.push(ch);
                continue;
            }
            break;
        }
        out.push(ch);
        cell = next_cell;
    }
    out
}

fn selected_text_from_rows(rows: &[DisplayRow], selection: Selection) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let (start, end) = selection.normalized();
    if start == end {
        return String::new();
    }
    let start_row = start.row.min(rows.len() - 1);
    let end_row = end.row.min(rows.len() - 1);
    if start_row > end_row {
        return String::new();
    }
    let mut output = String::new();
    let mut previous_source: Option<usize> = None;
    for (row_idx, row) in rows.iter().enumerate().take(end_row + 1).skip(start_row) {
        let row_width = display_width(&row.text);
        let from = if row_idx == start_row {
            start.col.min(row_width)
        } else {
            0
        };
        let to = if row_idx == end_row {
            end.col.min(row_width)
        } else {
            row_width
        };
        if let Some(previous) = previous_source {
            if previous != row.source_line {
                output.push('\n');
            }
        }
        if to > from {
            output.push_str(&slice_by_cells(&row.text, from, to));
        }
        previous_source = Some(row.source_line);
    }
    output
}

fn draw_selection(frame: &mut ratatui::Frame<'_>, app: &App, rows: &[DisplayRow], inner: Rect) {
    let Some(selection) = app.selection else {
        return;
    };
    if inner.width == 0 || inner.height == 0 || rows.is_empty() || selection.is_empty() {
        return;
    }
    let (start, end) = selection.normalized();
    let visible_start = app.scroll.offset;
    let visible_end = visible_start
        .saturating_add(usize::from(inner.height))
        .min(rows.len());
    if visible_start >= visible_end {
        return;
    }
    let first_row = start.row.max(visible_start);
    let last_row = end.row.min(visible_end - 1);
    if first_row > last_row {
        return;
    }
    let max_col = usize::from(inner.width);
    let highlight = Style::default().add_modifier(Modifier::REVERSED);
    for (row_idx, row) in rows.iter().enumerate().take(last_row + 1).skip(first_row) {
        let row_width = display_width(&row.text).min(max_col);
        let from = if row_idx == start.row { start.col } else { 0 }.min(row_width);
        let to = if row_idx == end.row {
            end.col
        } else {
            row_width
        }
        .min(row_width);
        if to <= from {
            continue;
        }
        let screen_y = inner.y + (row_idx - visible_start) as u16;
        let rect = Rect::new(inner.x + from as u16, screen_y, (to - from) as u16, 1);
        frame.buffer_mut().set_style(rect, highlight);
    }
}

fn mouse_doc_position(app: &App, rows: &[DisplayRow], column: u16, row: u16) -> Option<DocPos> {
    let area = app.conversation_area;
    if rows.is_empty() || area.width == 0 || area.height == 0 {
        return None;
    }
    if column < area.x || column >= area.right() || row < area.y || row >= area.bottom() {
        return None;
    }
    let visible_row = usize::from(row - area.y);
    let doc_row = app.scroll.offset.saturating_add(visible_row);
    if doc_row >= rows.len() {
        return None;
    }
    let row_width = display_width(&rows[doc_row].text);
    let col = usize::from(column - area.x).min(row_width);
    Some(DocPos { row: doc_row, col })
}

fn drag_doc_position(app: &App, rows: &[DisplayRow], column: u16, row: u16) -> Option<DocPos> {
    let area = app.conversation_area;
    if rows.is_empty() || area.width == 0 || area.height == 0 {
        return None;
    }
    let clamped_row = row.clamp(area.y, area.bottom().saturating_sub(1));
    let visible_row = usize::from(clamped_row - area.y).min(usize::from(area.height) - 1);
    let doc_row = app
        .scroll
        .offset
        .saturating_add(visible_row)
        .min(rows.len() - 1);
    let col = if column <= area.x {
        0
    } else {
        usize::from(column - area.x).min(display_width(&rows[doc_row].text))
    };
    Some(DocPos { row: doc_row, col })
}

fn handle_mouse(app: &mut App, mouse: MouseEvent) -> Option<String> {
    match mouse.kind {
        MouseEventKind::ScrollUp => {
            app.scroll.scroll_up(MOUSE_SCROLL_LINES);
            None
        }
        MouseEventKind::ScrollDown => {
            app.scroll.scroll_down(MOUSE_SCROLL_LINES);
            None
        }
        MouseEventKind::Down(MouseButton::Left) => {
            let rows = conversation_rows(app, app.scroll.viewport_width.max(1));
            if let Some(pos) = mouse_doc_position(app, &rows, mouse.column, mouse.row) {
                app.selection = Some(Selection::new(pos));
                app.selecting = true;
            } else {
                app.selection = None;
                app.selecting = false;
            }
            None
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            if app.selecting {
                let rows = conversation_rows(app, app.scroll.viewport_width.max(1));
                let pos = drag_doc_position(app, &rows, mouse.column, mouse.row);
                if let (Some(selection), Some(pos)) = (app.selection.as_mut(), pos) {
                    selection.focus = pos;
                }
            }
            None
        }
        MouseEventKind::Up(MouseButton::Left) => {
            if !app.selecting {
                return None;
            }
            let rows = conversation_rows(app, app.scroll.viewport_width.max(1));
            let pos = drag_doc_position(app, &rows, mouse.column, mouse.row);
            if let (Some(selection), Some(pos)) = (app.selection.as_mut(), pos) {
                selection.focus = pos;
            }
            app.selecting = false;
            let selection = app.selection?;
            if selection.is_empty() {
                app.selection = None;
                return None;
            }
            let text = selected_text_from_rows(&rows, selection);
            if text.is_empty() {
                app.selection = None;
                None
            } else {
                Some(text)
            }
        }
        _ => None,
    }
}

fn copy_to_clipboard(text: &str) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    stdout.write_all(osc52_copy_sequence(text).as_bytes())?;
    stdout.flush()
}

fn osc52_copy_sequence(text: &str) -> String {
    format!("\x1b]52;c;{}\x1b\\", base64_encode(text.as_bytes()))
}

fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[((triple >> 18) & 0x3f) as usize] as char);
        out.push(ALPHABET[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn draw_sidebar(frame: &mut ratatui::Frame<'_>, app: &App, area: Rect) {
    let mut entries = vec![Line::from(Span::styled(
        " SESSION",
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
    ))];
    entries.push(Line::from(Span::styled(
        "  Current conversation",
        Style::default().fg(Color::Gray),
    )));
    entries.push(Line::from(""));
    entries.push(Line::from(Span::styled(
        " WORKSPACE",
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
    )));
    entries.push(Line::from(Span::styled(
        format!("  {}", app.workspace),
        Style::default().fg(Color::Gray),
    )));
    entries.push(Line::from(""));
    entries.push(Line::from(Span::styled(
        " PERMISSIONS",
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
    )));
    entries.push(Line::from(Span::styled(
        format!(
            "  write: {}",
            app.permissions
                .as_ref()
                .and_then(|value| value.get("file_write"))
                .and_then(Value::as_str)
                .unwrap_or("unknown")
        ),
        Style::default().fg(Color::Gray),
    )));
    entries.push(Line::from(Span::styled(
        format!(
            "  command: {}",
            app.permissions
                .as_ref()
                .and_then(|value| value.get("command"))
                .and_then(Value::as_str)
                .unwrap_or("unknown")
        ),
        Style::default().fg(Color::Gray),
    )));
    entries.push(Line::from(""));
    entries.push(Line::from(Span::styled(
        " LIMITS",
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
    )));
    entries.push(Line::from(Span::styled(
        format!(
            "  {}",
            app.limits
                .as_ref()
                .and_then(|value| value.get("profile"))
                .and_then(Value::as_str)
                .unwrap_or("unknown")
        ),
        Style::default().fg(Color::Gray),
    )));
    entries.push(Line::from(""));
    entries.push(Line::from(Span::styled(
        " MODELS",
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
    )));
    entries.extend(app.models.iter().map(|name| {
        Line::from(Span::styled(
            format!(
                "  {} {name}",
                if app.conversation.model.as_deref() == Some(name) {
                    "›"
                } else {
                    " "
                }
            ),
            Style::default().fg(Color::Gray),
        ))
    }));
    frame.render_widget(
        Paragraph::new(entries).block(
            Block::default()
                .title(" Models ")
                .borders(Borders::LEFT)
                .border_style(Style::default().fg(Color::DarkGray)),
        ),
        area,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEventKind;
    use ratatui::backend::TestBackend;

    fn render(app: &mut App, width: u16, height: u16) -> Terminal<TestBackend> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| draw(frame, app)).unwrap();
        terminal
    }

    fn redraw(terminal: &mut Terminal<TestBackend>, app: &mut App) {
        terminal.draw(|frame| draw(frame, app)).unwrap();
    }

    fn buffer_lines(terminal: &Terminal<TestBackend>) -> Vec<String> {
        let buffer = terminal.backend().buffer();
        let area = buffer.area;
        (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    }

    fn buffer_line_at(terminal: &Terminal<TestBackend>, y: u16) -> String {
        let buffer = terminal.backend().buffer();
        let area = buffer.area;
        (0..area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect::<String>()
    }

    fn mouse_event(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn press_key(app: &mut App, code: KeyCode) {
        let (tx, _rx) = mpsc::channel();
        assert!(!handle_key(
            app,
            KeyEvent::new(code, KeyModifiers::NONE),
            &PathBuf::new(),
            &tx
        ));
    }

    #[test]
    fn multiline_input_and_empty_send_are_handled() {
        let (tx, _rx) = mpsc::channel();
        let mut app = App::default();
        for ch in "سلام".chars() {
            handle_key(
                &mut app,
                KeyEvent {
                    code: KeyCode::Char(ch),
                    modifiers: KeyModifiers::NONE,
                    kind: KeyEventKind::Press,
                    state: event::KeyEventState::NONE,
                },
                &PathBuf::new(),
                &tx,
            );
        }
        assert_eq!(app.input, "سلام");
        handle_key(
            &mut app,
            KeyEvent {
                code: KeyCode::Enter,
                modifiers: KeyModifiers::SHIFT,
                kind: KeyEventKind::Press,
                state: event::KeyEventState::NONE,
            },
            &PathBuf::new(),
            &tx,
        );
        assert_eq!(app.input, "سلام\n");
        app.input = " \n ".into();
        submit(&mut app, &PathBuf::new(), &tx);
        assert!(!app.busy);
    }

    #[test]
    fn clear_preserves_selected_model_and_resets_scroll_and_selection() {
        let (tx, _rx) = mpsc::channel();
        let mut app = App::default();
        app.conversation.model = Some("qwen".into());
        app.messages.push(Message {
            role: "YOU",
            content: "x".into(),
        });
        app.scroll.offset = 2;
        app.scroll.follow_tail = false;
        app.selection = Some(Selection::new(DocPos { row: 0, col: 0 }));
        app.selecting = true;
        app.input = "/clear".into();
        submit(&mut app, &PathBuf::new(), &tx);
        assert!(app.messages.is_empty());
        assert_eq!(app.conversation.model.as_deref(), Some("qwen"));
        assert_eq!(app.scroll.offset, 0);
        assert!(app.scroll.follow_tail);
        assert!(app.selection.is_none());
        assert!(!app.selecting);
        assert_eq!(app.scroll.total_rows, 0);
    }

    #[test]
    fn custom_limits_mode_enters_and_cancels_without_sending_chat() {
        let (tx, rx) = mpsc::channel();
        let mut app = App {
            input: "/limits custom".into(),
            ..App::default()
        };
        assert!(!submit(&mut app, &PathBuf::new(), &tx));
        assert!(app.custom_limits_mode);
        assert!(app.status.contains("Custom limits"));
        assert!(!app.busy);

        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &PathBuf::new(),
            &tx,
        );
        assert!(!app.custom_limits_mode);
        assert!(app.status.contains("cancelled"));

        app.input = "/limits custom".into();
        submit(&mut app, &PathBuf::new(), &tx);
        assert!(app.custom_limits_mode);
        app.input = "max_connections=7".into();
        assert!(!submit(&mut app, &PathBuf::new(), &tx));
        assert!(app.input.is_empty());
        assert!(!app.custom_limits_mode);
        assert!(app.busy);
        assert!(app.status.contains("Applying custom limits"));
        let result = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        match result {
            ResultKind::LimitsChanged(label, Err(_)) => {
                assert_eq!(label, "Custom limits applied");
            }
            _ => panic!("expected a custom limits result"),
        }
    }

    #[test]
    fn limits_results_update_display_and_report_feedback() {
        let mut app = App::default();
        let balanced = serde_json::json!({
            "profile":"balanced",
            "limits": manacode_core::ResourceLimits::default(),
            "custom": null
        });
        apply_result(&mut app, ResultKind::Limits(Ok(balanced), true));
        assert_eq!(
            app.limits
                .as_ref()
                .and_then(|value| value["profile"].as_str()),
            Some("balanced")
        );
        assert_eq!(app.status, "Limits profile: balanced");
        assert_eq!(app.messages.last().unwrap().role, "LIMITS");
        assert!(app
            .messages
            .last()
            .unwrap()
            .content
            .contains("max_connections"));

        let low = serde_json::json!({
            "profile":"low",
            "limits": manacode_core::ResourceLimits::low(),
            "custom": null
        });
        apply_result(
            &mut app,
            ResultKind::LimitsChanged("Limits profile set to low".into(), Ok(low)),
        );
        assert!(app.status.contains("Limits profile set to low"));
        assert!(app.status.contains("profile low"));
        assert!(app
            .messages
            .last()
            .unwrap()
            .content
            .contains("Limits profile: low"));

        apply_result(
            &mut app,
            ResultKind::LimitsChanged(
                "Limits reset to balanced defaults".into(),
                Err("daemon error -32602: Invalid limits".into()),
            ),
        );
        assert_eq!(
            app.status,
            "Limits update failed: daemon error -32602: Invalid limits"
        );

        apply_result(&mut app, ResultKind::Limits(Err("offline".into()), false));
        assert_eq!(app.status, "Limits unavailable: offline");
    }

    #[test]
    fn invalid_limits_usage_reports_unknown_command_without_network() {
        let (tx, _rx) = mpsc::channel();
        let mut app = App {
            input: "/limits bogus".into(),
            ..App::default()
        };
        assert!(!submit(&mut app, &PathBuf::new(), &tx));
        assert!(!app.busy);
        assert!(app.status.contains("Unknown command"));
    }

    fn streaming_app() -> (App, ChatCancellation, Vec<Value>) {
        let mut app = App::default();
        let pending = app.conversation.pending_turn("hi");
        app.messages.push(Message {
            role: "YOU",
            content: "hi".into(),
        });
        app.streaming_message = Some(app.messages.len());
        app.messages.push(Message {
            role: "MANACODE",
            content: String::new(),
        });
        app.busy = true;
        let cancellation = ChatCancellation::new();
        app.active_chat = Some(cancellation.clone());
        (app, cancellation, pending)
    }

    #[test]
    fn streamed_deltas_render_before_completion_and_finalize_conversation() {
        let (mut app, _cancellation, pending) = streaming_app();
        apply_result(&mut app, ResultKind::ChatDelta("Hel".into()));
        assert!(app.busy);
        assert!(app.active_chat.is_some());
        assert_eq!(app.messages.last().unwrap().content, "Hel");
        assert!(app.conversation.history.is_empty());
        assert!(app.status.contains("responding"));

        apply_result(&mut app, ResultKind::ChatToolCalls(1));
        assert!(app.busy);
        assert!(app.status.contains("1 tool call"));

        apply_result(&mut app, ResultKind::ChatDelta("lo".into()));
        assert_eq!(app.messages.last().unwrap().content, "Hello");
        assert!(app.conversation.history.is_empty());

        apply_result(
            &mut app,
            ResultKind::ChatFinished(pending, Ok("Hello".into())),
        );
        assert!(!app.busy);
        assert!(app.active_chat.is_none());
        assert!(app.streaming_message.is_none());
        assert_eq!(app.status, "Response complete");
        assert_eq!(app.messages.len(), 2);
        assert_eq!(app.messages[1].role, "MANACODE");
        assert_eq!(app.messages[1].content, "Hello");
        assert_eq!(app.conversation.history.len(), 2);
        assert_eq!(app.conversation.history[0]["role"], "user");
        assert_eq!(app.conversation.history[0]["content"], "hi");
        assert_eq!(app.conversation.history[1]["role"], "assistant");
        assert_eq!(app.conversation.history[1]["content"], "Hello");
    }

    #[test]
    fn stream_errors_keep_partial_output_without_committing_history() {
        let (mut app, _cancellation, pending) = streaming_app();
        apply_result(&mut app, ResultKind::ChatDelta("par".into()));
        apply_result(
            &mut app,
            ResultKind::ChatFinished(
                pending,
                Err("daemon error -32004: Ollama returned invalid data".into()),
            ),
        );
        assert!(!app.busy);
        assert!(app.active_chat.is_none());
        assert!(app.streaming_message.is_none());
        assert_eq!(app.messages.len(), 2);
        assert_eq!(app.messages[1].content, "par");
        assert!(app.conversation.history.is_empty());
        assert_eq!(
            app.status,
            "Chat error: daemon error -32004: Ollama returned invalid data"
        );

        let (mut app, _cancellation, pending) = streaming_app();
        apply_result(
            &mut app,
            ResultKind::ChatFinished(pending, Err("offline".into())),
        );
        assert_eq!(app.messages.len(), 1);
        assert_eq!(app.messages[0].role, "YOU");
        assert_eq!(app.status, "Chat error: offline");
    }

    #[test]
    fn escape_and_ctrl_c_cancel_an_active_stream_without_exiting() {
        let (tx, _rx) = mpsc::channel();
        let mut idle = App::default();
        assert!(handle_key(
            &mut idle,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            Path::new(""),
            &tx
        ));
        assert!(handle_key(
            &mut idle,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            Path::new(""),
            &tx
        ));

        let (mut app, cancellation, pending) = streaming_app();
        apply_result(&mut app, ResultKind::ChatDelta("partial".into()));
        assert!(!handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            Path::new(""),
            &tx
        ));
        assert!(cancellation.is_cancelled());
        assert!(app.busy);
        assert!(app.active_chat.is_some());
        assert!(app.status.contains("Cancelling"));
        assert!(!handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            Path::new(""),
            &tx
        ));
        assert!(app.busy);

        apply_result(
            &mut app,
            ResultKind::ChatFinished(pending, Err("chat cancelled".into())),
        );
        assert!(!app.busy);
        assert!(app.active_chat.is_none());
        assert_eq!(app.status, "Chat cancelled");
        assert_eq!(app.messages[1].content, "partial");
        assert!(app.conversation.history.is_empty());
    }

    #[test]
    fn long_wrapped_history_scrolls_by_page_and_mouse_wheel() {
        let content = (0..30)
            .map(|index| {
                format!(
                    "wrapped response row {index:02} with extra words so every row wraps at narrow widths"
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let mut app = App::default();
        app.messages.push(Message {
            role: "MANACODE",
            content,
        });
        let mut terminal = render(&mut app, 60, 24);
        let rows = conversation_rows(&app, app.scroll.viewport_width);
        let viewport_height = app.scroll.viewport_height;
        assert!(viewport_height >= 5);
        assert_eq!(app.scroll.total_rows, rows.len());
        assert!(
            rows.len() > 32,
            "wrapped rows should exceed the 30 logical content lines: {}",
            rows.len()
        );
        assert!(app.scroll.follow_tail);
        assert_eq!(app.scroll.offset, rows.len() - viewport_height);
        let bottom_text = buffer_lines(&terminal);
        assert!(bottom_text.iter().any(|line| line.contains("row 29")));

        let bottom_offset = app.scroll.offset;
        let page = app.scroll.page_lines();
        press_key(&mut app, KeyCode::PageUp);
        assert!(!app.scroll.follow_tail);
        assert_eq!(app.scroll.offset, bottom_offset - page);
        redraw(&mut terminal, &mut app);
        let page_up_text = buffer_lines(&terminal);
        assert_ne!(page_up_text, bottom_text);
        assert!(!page_up_text.iter().any(|line| line.contains("row 29")));

        let before_wheel = app.scroll.offset;
        assert_eq!(
            handle_mouse(&mut app, mouse_event(MouseEventKind::ScrollUp, 10, 8)),
            None
        );
        assert_eq!(app.scroll.offset, before_wheel - MOUSE_SCROLL_LINES);
        assert!(!app.scroll.follow_tail);

        for _ in 0..100 {
            handle_mouse(&mut app, mouse_event(MouseEventKind::ScrollDown, 10, 8));
        }
        assert!(app.scroll.follow_tail);
        assert_eq!(app.scroll.offset, rows.len() - viewport_height);

        for _ in 0..100 {
            press_key(&mut app, KeyCode::PageUp);
        }
        assert_eq!(app.scroll.offset, 0);
        assert!(!app.scroll.follow_tail);
        redraw(&mut terminal, &mut app);
        let top_text = buffer_lines(&terminal);
        assert!(top_text
            .iter()
            .any(|line| line.contains("wrapped response")));
        assert!(!top_text.iter().any(|line| line.contains("row 29")));

        for _ in 0..100 {
            press_key(&mut app, KeyCode::PageDown);
        }
        assert!(app.scroll.follow_tail);
        assert_eq!(app.scroll.offset, rows.len() - viewport_height);

        for _ in 0..100 {
            press_key(&mut app, KeyCode::PageUp);
        }
        assert_eq!(app.scroll.offset, 0);
        assert_eq!(
            handle_mouse(&mut app, mouse_event(MouseEventKind::ScrollDown, 10, 8)),
            None
        );
        assert_eq!(app.scroll.offset, MOUSE_SCROLL_LINES);
        assert!(!app.scroll.follow_tail);
        assert_eq!(
            handle_mouse(&mut app, mouse_event(MouseEventKind::ScrollUp, 10, 8)),
            None
        );
        assert_eq!(app.scroll.offset, 0);
        assert!(!app.scroll.follow_tail);
    }

    fn streaming_over_history_app(history: &str) -> (App, ChatCancellation, Vec<Value>) {
        let mut app = App::default();
        app.messages.push(Message {
            role: "MANACODE",
            content: history.into(),
        });
        let pending = app.conversation.pending_turn("hi");
        app.messages.push(Message {
            role: "YOU",
            content: "hi".into(),
        });
        app.streaming_message = Some(app.messages.len());
        app.messages.push(Message {
            role: "MANACODE",
            content: String::new(),
        });
        app.busy = true;
        let cancellation = ChatCancellation::new();
        app.active_chat = Some(cancellation.clone());
        (app, cancellation, pending)
    }

    #[test]
    fn streaming_preserves_scrolled_history_and_follows_only_at_bottom() {
        let history = (0..40)
            .map(|index| format!("history line {index:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (mut app, cancellation, _pending) = streaming_over_history_app(&history);
        let mut terminal = render(&mut app, 70, 20);
        let viewport_height = app.scroll.viewport_height;
        let initial_rows = app.scroll.total_rows;
        assert!(initial_rows > viewport_height);
        assert!(app.scroll.follow_tail);
        assert_eq!(app.scroll.offset, initial_rows - viewport_height);

        apply_result(&mut app, ResultKind::ChatDelta("first chunk\n".into()));
        redraw(&mut terminal, &mut app);
        let after_first = app.scroll.total_rows;
        assert!(after_first > initial_rows);
        assert!(app.scroll.follow_tail);
        assert_eq!(app.scroll.offset, after_first - viewport_height);
        assert!(buffer_lines(&terminal)
            .iter()
            .any(|line| line.contains("first chunk")));

        press_key(&mut app, KeyCode::PageUp);
        assert!(!app.scroll.follow_tail);
        let scrolled_offset = app.scroll.offset;
        redraw(&mut terminal, &mut app);
        let top_before = buffer_line_at(&terminal, app.conversation_area.y);

        let more = (0..8)
            .map(|index| format!("streamed detail line {index}\n"))
            .collect::<String>();
        apply_result(&mut app, ResultKind::ChatDelta(more));
        redraw(&mut terminal, &mut app);
        assert!(!cancellation.is_cancelled());
        assert!(!app.scroll.follow_tail);
        assert_eq!(
            app.scroll.offset, scrolled_offset,
            "streaming must not move a scrolled-up viewport"
        );
        assert_eq!(
            buffer_line_at(&terminal, app.conversation_area.y),
            top_before
        );
        assert!(!buffer_lines(&terminal)
            .iter()
            .any(|line| line.contains("streamed detail line 7")));

        for _ in 0..100 {
            press_key(&mut app, KeyCode::PageDown);
        }
        redraw(&mut terminal, &mut app);
        assert!(app.scroll.follow_tail);
        assert_eq!(app.scroll.offset, app.scroll.total_rows - viewport_height);
        assert!(buffer_lines(&terminal)
            .iter()
            .any(|line| line.contains("streamed detail line 7")));

        let before_follow = app.scroll.total_rows;
        apply_result(&mut app, ResultKind::ChatDelta("tail chunk".into()));
        redraw(&mut terminal, &mut app);
        assert!(app.scroll.total_rows > before_follow);
        assert!(app.scroll.follow_tail);
        assert_eq!(app.scroll.offset, app.scroll.total_rows - viewport_height);
        assert!(buffer_lines(&terminal)
            .iter()
            .any(|line| line.contains("tail chunk")));
    }

    #[test]
    fn mouse_drag_selects_highlights_and_copies_visible_text() {
        let mut app = App::default();
        app.messages.push(Message {
            role: "MANACODE",
            content: "first line\nalpha beta gamma\nlast line".into(),
        });
        let mut terminal = render(&mut app, 80, 24);
        let area = app.conversation_area;
        let rows = conversation_rows(&app, app.scroll.viewport_width);
        let target_row = rows
            .iter()
            .position(|row| row.text.starts_with("  alpha beta gamma"))
            .unwrap();
        assert!(target_row >= app.scroll.offset);
        assert!(target_row < app.scroll.offset + app.scroll.viewport_height);
        let screen_y = area.y + (target_row - app.scroll.offset) as u16;
        let start_x = area.x + 2;
        let end_x = start_x + "alpha beta".len() as u16;

        assert_eq!(
            handle_mouse(
                &mut app,
                mouse_event(
                    MouseEventKind::Down(MouseButton::Left),
                    area.x.saturating_sub(1),
                    screen_y
                )
            ),
            None
        );
        assert!(app.selection.is_none());
        assert_eq!(
            handle_mouse(
                &mut app,
                mouse_event(MouseEventKind::Down(MouseButton::Left), start_x, screen_y)
            ),
            None
        );
        assert!(app.selecting);
        assert!(app.selection.is_some());
        assert_eq!(
            handle_mouse(
                &mut app,
                mouse_event(MouseEventKind::Drag(MouseButton::Left), end_x, screen_y)
            ),
            None
        );
        redraw(&mut terminal, &mut app);
        let buffer = terminal.backend().buffer();
        for x in start_x..end_x {
            assert!(
                buffer[(x, screen_y)].modifier.contains(Modifier::REVERSED),
                "cell {x} was not highlighted"
            );
        }
        assert!(!buffer[(start_x - 1, screen_y)]
            .modifier
            .contains(Modifier::REVERSED));
        assert!(!buffer[(end_x, screen_y)]
            .modifier
            .contains(Modifier::REVERSED));

        let copied = handle_mouse(
            &mut app,
            mouse_event(MouseEventKind::Up(MouseButton::Left), end_x, screen_y),
        );
        assert_eq!(copied.as_deref(), Some("alpha beta"));
        assert!(!app.selecting);
        assert!(app.selection.is_some());

        assert_eq!(
            handle_mouse(
                &mut app,
                mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 0)
            ),
            None
        );
        assert!(app.selection.is_none());
        assert!(!app.selecting);
        redraw(&mut terminal, &mut app);
        let buffer = terminal.backend().buffer();
        for x in start_x..end_x {
            assert!(!buffer[(x, screen_y)].modifier.contains(Modifier::REVERSED));
        }
    }

    #[test]
    fn selection_across_wrapped_rows_reconstructs_logical_text() {
        let sentence = "the quick brown fox jumps over the lazy dog and keeps running far beyond the edge of the viewport";
        let mut app = App::default();
        app.messages.push(Message {
            role: "MANACODE",
            content: format!("{sentence}\nsecond line"),
        });
        let mut terminal = render(&mut app, 32, 24);
        let area = app.conversation_area;
        let rows = conversation_rows(&app, app.scroll.viewport_width);
        let first_row = rows
            .iter()
            .position(|row| row.text.starts_with("  the quick"))
            .unwrap();
        let next_line_row = rows
            .iter()
            .position(|row| row.text.starts_with("  second line"))
            .unwrap();
        let last_row = next_line_row - 1;
        assert!(last_row > first_row);
        assert_eq!(rows[first_row].source_line, rows[last_row].source_line);
        let first_y = area.y + (first_row - app.scroll.offset) as u16;
        let last_y = area.y + (last_row - app.scroll.offset) as u16;
        let next_y = area.y + (next_line_row - app.scroll.offset) as u16;
        let start_x = area.x + 2;
        let last_end_x = area.x + display_width(&rows[last_row].text) as u16;
        let next_end_x = area.x + display_width(&rows[next_line_row].text) as u16;

        assert_eq!(
            handle_mouse(
                &mut app,
                mouse_event(MouseEventKind::Down(MouseButton::Left), start_x, first_y)
            ),
            None
        );
        assert_eq!(
            handle_mouse(
                &mut app,
                mouse_event(MouseEventKind::Drag(MouseButton::Left), last_end_x, last_y)
            ),
            None
        );
        let copied = handle_mouse(
            &mut app,
            mouse_event(MouseEventKind::Up(MouseButton::Left), last_end_x, last_y),
        );
        assert_eq!(copied.as_deref(), Some(sentence));

        assert_eq!(
            handle_mouse(
                &mut app,
                mouse_event(MouseEventKind::Down(MouseButton::Left), start_x, first_y)
            ),
            None
        );
        let copied = handle_mouse(
            &mut app,
            mouse_event(MouseEventKind::Up(MouseButton::Left), next_end_x, next_y),
        );
        assert_eq!(copied, Some(format!("{sentence}\n  second line")));
        redraw(&mut terminal, &mut app);
    }

    #[test]
    fn selection_maps_through_scrolled_history() {
        let content = (0..40)
            .map(|index| format!("history line {index:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut app = App::default();
        app.messages.push(Message {
            role: "MANACODE",
            content,
        });
        let mut terminal = render(&mut app, 70, 20);
        for _ in 0..2 {
            press_key(&mut app, KeyCode::PageUp);
        }
        redraw(&mut terminal, &mut app);
        assert!(app.scroll.offset > 0);
        let rows = conversation_rows(&app, app.scroll.viewport_width);
        let visible_index = (0..app.scroll.viewport_height)
            .find(|offset| {
                rows.get(app.scroll.offset + offset)
                    .is_some_and(|row| row.text.starts_with("  history line"))
            })
            .unwrap();
        let doc_row = app.scroll.offset + visible_index;
        let row = &rows[doc_row];
        let area = app.conversation_area;
        let screen_y = area.y + visible_index as u16;
        let start_x = area.x + 2;
        let end_x = area.x + display_width(&row.text) as u16;
        assert_eq!(
            handle_mouse(
                &mut app,
                mouse_event(MouseEventKind::Down(MouseButton::Left), start_x, screen_y)
            ),
            None
        );
        let copied = handle_mouse(
            &mut app,
            mouse_event(MouseEventKind::Up(MouseButton::Left), end_x, screen_y),
        );
        assert_eq!(copied.as_deref(), Some(row.text[2..].as_ref()));
    }

    #[test]
    fn scrolling_and_resizing_preserve_input_and_tail_behavior() {
        let content = (0..30)
            .map(|index| format!("line {index:02} {}", "content ".repeat(6)))
            .collect::<Vec<_>>()
            .join("\n");
        let mut app = App::default();
        app.messages.push(Message {
            role: "MANACODE",
            content,
        });
        app.input = "draft\nsecond".into();
        let mut terminal = render(&mut app, 90, 24);
        assert!(app.scroll.follow_tail);
        assert_eq!(
            app.scroll.offset,
            app.scroll.total_rows - app.scroll.viewport_height
        );
        let tall_viewport = app.scroll.viewport_height;

        terminal.backend_mut().resize(55, 16);
        terminal.autoresize().unwrap();
        redraw(&mut terminal, &mut app);
        assert!(app.scroll.follow_tail);
        assert!(app.scroll.viewport_height < tall_viewport);
        assert_eq!(
            app.scroll.offset,
            app.scroll.total_rows - app.scroll.viewport_height
        );
        assert!(buffer_lines(&terminal)
            .iter()
            .any(|line| line.contains("line 29")));
        assert_eq!(app.input, "draft\nsecond");

        press_key(&mut app, KeyCode::PageUp);
        redraw(&mut terminal, &mut app);
        assert!(!app.scroll.follow_tail);
        let scrolled_offset = app.scroll.offset;
        let (tx, _rx) = mpsc::channel();
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
            &PathBuf::new(),
            &tx,
        );
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &PathBuf::new(),
            &tx,
        );
        assert_eq!(app.scroll.offset, scrolled_offset);
        assert_eq!(app.input, "draft\nsecond");
        let source_area = app.conversation_area;
        assert_eq!(
            handle_mouse(
                &mut app,
                mouse_event(
                    MouseEventKind::Down(MouseButton::Left),
                    source_area.x + 2,
                    source_area.y
                )
            ),
            None
        );
        assert_eq!(
            handle_mouse(
                &mut app,
                mouse_event(
                    MouseEventKind::Drag(MouseButton::Left),
                    source_area.x + 12,
                    source_area.y
                )
            ),
            None
        );
        assert!(app.selection.is_some());
        assert!(app.selecting);

        terminal.backend_mut().resize(45, 12);
        terminal.autoresize().unwrap();
        redraw(&mut terminal, &mut app);
        assert!(app.selection.is_none());
        assert!(!app.selecting);
        assert!(!app.scroll.follow_tail);
        assert_eq!(app.scroll.offset, scrolled_offset);
        assert_eq!(app.input, "draft\nsecond");

        terminal.backend_mut().resize(140, 52);
        terminal.autoresize().unwrap();
        redraw(&mut terminal, &mut app);
        assert_eq!(app.scroll.offset, 0);
        assert!(app.scroll.follow_tail);
        assert_eq!(app.input, "draft\nsecond");

        for (width, height) in [(20, 8), (10, 4), (1, 1)] {
            terminal.backend_mut().resize(width, height);
            terminal.autoresize().unwrap();
            redraw(&mut terminal, &mut app);
        }
        assert_eq!(app.input, "draft\nsecond");
    }

    #[test]
    fn clipboard_copy_uses_osc52_base64_encoding() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(osc52_copy_sequence("hello"), "\x1b]52;c;aGVsbG8=\x1b\\");
        assert_eq!(base64_encode("سلام".as_bytes()), "2LPZhNin2YU=");
    }

    fn approval_prompt() -> ApprovalPrompt {
        ApprovalPrompt {
            approval_id: "approval-1".into(),
            session_id: "tui-1".into(),
            call_id: "call-1".into(),
            tool: "filesystem.write".into(),
            category: manacode_ipc::ToolCategory::FileWrite,
            workspace_id: "workspace-1".into(),
            request_hash: "hash-1".into(),
            summary: "Write new.txt".into(),
            details: serde_json::json!({"path":"new.txt"}),
            unsandboxed_command: false,
            timeout_ms: 5000,
        }
    }

    #[test]
    fn agent_events_stream_text_and_require_local_approval_keys() {
        let mut app = App {
            workspace_id: Some("workspace-1".into()),
            workspace: "demo (workspace-1)".into(),
            busy: true,
            streaming_message: Some(1),
            ..App::default()
        };
        app.messages.push(Message {
            role: "YOU",
            content: "write file".into(),
        });
        app.messages.push(Message {
            role: "MANACODE",
            content: String::new(),
        });
        apply_result(
            &mut app,
            ResultKind::AgentEvent(AgentEvent::SessionStarted {
                session_id: "tui-1".into(),
                workspace_id: "workspace-1".into(),
            }),
        );
        apply_result(
            &mut app,
            ResultKind::AgentEvent(AgentEvent::TextDelta {
                content: "Partial".into(),
            }),
        );
        assert!(app.busy);
        assert_eq!(app.messages[1].content, "Partial");

        apply_result(
            &mut app,
            ResultKind::AgentEvent(AgentEvent::ApprovalRequired {
                approval: approval_prompt(),
            }),
        );
        assert!(app.pending_approval.is_some());
        assert!(app.status.contains("Approval required"));
        let (tx, _rx) = mpsc::channel();
        app.input = "ignored".into();
        assert!(!submit(&mut app, Path::new(""), &tx));
        assert_eq!(app.input, "ignored");

        let (approval_tx, approval_rx) = mpsc::channel();
        app.approval_sender = Some(approval_tx);
        assert!(!handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            Path::new(""),
            &tx
        ));
        assert!(approval_rx.recv_timeout(Duration::from_secs(1)).unwrap());
        assert!(app.pending_approval.is_none());
        apply_result(
            &mut app,
            ResultKind::AgentEvent(AgentEvent::ApprovalResolved {
                approval_id: "approval-1".into(),
                decision: "approved".into(),
            }),
        );
        apply_result(
            &mut app,
            ResultKind::AgentEvent(AgentEvent::ToolCompleted {
                call_id: "call-1".into(),
                tool: "filesystem.write".into(),
                outcome: "ok".into(),
                duration_ms: 5,
            }),
        );
        assert!(app.messages.iter().any(
            |message| message.role == "TOOL" && message.content.contains("filesystem.write ok")
        ));
        apply_result(&mut app, ResultKind::AgentFinished(Ok(())));
        assert!(!app.busy);
        assert!(app.active_chat.is_none());
        assert!(app.streaming_message.is_none());
        assert_eq!(app.status, "Agent run complete");
        assert_eq!(app.messages[1].content, "Partial");
        assert!(app.conversation.history.is_empty());
    }

    #[test]
    fn agent_denial_and_cancel_clear_pending_state_and_keep_partial_text() {
        let mut app = App {
            busy: true,
            streaming_message: Some(1),
            ..App::default()
        };
        app.messages.push(Message {
            role: "YOU",
            content: "command".into(),
        });
        app.messages.push(Message {
            role: "MANACODE",
            content: String::new(),
        });
        apply_result(
            &mut app,
            ResultKind::AgentEvent(AgentEvent::TextDelta {
                content: "partial".into(),
            }),
        );
        apply_result(
            &mut app,
            ResultKind::AgentEvent(AgentEvent::ApprovalRequired {
                approval: approval_prompt(),
            }),
        );
        assert_eq!(app.messages.len(), 3);
        assert_eq!(app.messages[2].role, "APPROVAL");
        assert!(app.messages[2].content.contains("filesystem.write"));
        assert!(app.messages[2].content.contains("new.txt"));
        assert!(app.messages[2].content.contains("y to approve"));
        let (approval_tx, approval_rx) = mpsc::channel();
        app.approval_sender = Some(approval_tx);
        let (tx, _rx) = mpsc::channel();
        assert!(!handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE),
            Path::new(""),
            &tx
        ));
        assert!(!approval_rx.recv_timeout(Duration::from_secs(1)).unwrap());
        assert!(app.pending_approval.is_none());
        apply_result(
            &mut app,
            ResultKind::AgentFinished(Err("daemon error -32045: step limit exceeded".into())),
        );
        assert_eq!(app.messages.len(), 3);
        assert_eq!(app.messages[1].content, "partial");
        assert_eq!(app.messages[2].role, "APPROVAL");
        assert!(app.status.starts_with("Agent error:"));

        let mut cancelled = App {
            busy: true,
            streaming_message: Some(1),
            ..App::default()
        };
        cancelled.messages.push(Message {
            role: "YOU",
            content: "command".into(),
        });
        cancelled.messages.push(Message {
            role: "MANACODE",
            content: String::new(),
        });
        apply_result(
            &mut cancelled,
            ResultKind::AgentEvent(AgentEvent::TextDelta {
                content: "partial".into(),
            }),
        );
        apply_result(
            &mut cancelled,
            ResultKind::AgentEvent(AgentEvent::ApprovalRequired {
                approval: approval_prompt(),
            }),
        );
        let (approval_tx, approval_rx) = mpsc::channel::<bool>();
        cancelled.approval_sender = Some(approval_tx);
        let cancellation = ChatCancellation::new();
        cancelled.active_chat = Some(cancellation.clone());
        assert!(!handle_key(
            &mut cancelled,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            Path::new(""),
            &tx
        ));
        assert!(cancellation.is_cancelled());
        assert!(cancelled.pending_approval.is_none());
        assert!(cancelled.approval_sender.is_none());
        assert!(approval_rx.recv().is_err());
        apply_result(
            &mut cancelled,
            ResultKind::AgentFinished(Err("chat cancelled".into())),
        );
        assert_eq!(cancelled.status, "Agent cancelled");
        assert_eq!(cancelled.messages[1].content, "partial");
    }

    #[test]
    fn approval_timeout_clears_prompt_without_ending_agent_run() {
        let mut app = App {
            busy: true,
            pending_approval: Some(approval_prompt()),
            ..App::default()
        };
        let (approval_tx, _approval_rx) = mpsc::channel();
        app.approval_sender = Some(approval_tx);
        apply_result(&mut app, ResultKind::ApprovalExpired);
        assert!(app.busy);
        assert!(app.pending_approval.is_none());
        assert!(app.approval_sender.is_none());
        assert!(app.status.contains("timed out"));
        let mut app = App {
            pending_approval: Some(approval_prompt()),
            ..App::default()
        };
        let (approval_tx, _approval_rx) = mpsc::channel();
        app.approval_sender = Some(approval_tx);
        apply_result(
            &mut app,
            ResultKind::AgentEvent(AgentEvent::ApprovalResolved {
                approval_id: "approval-1".into(),
                decision: "expired".into(),
            }),
        );
        assert!(app.approval_sender.is_none());
        assert!(app.status.contains("expired"));
    }

    #[test]
    fn workspace_and_permissions_results_update_state_and_messages() {
        let mut app = App::default();
        apply_result(
            &mut app,
            ResultKind::Workspace(Ok(serde_json::json!({
                "id":"workspace-7","name":"demo"
            }))),
        );
        assert_eq!(app.workspace_id.as_deref(), Some("workspace-7"));
        assert!(app.workspace.contains("demo (workspace-7)"));
        assert!(app.status.contains("Workspace registered"));
        apply_result(
            &mut app,
            ResultKind::Permissions(
                Ok(serde_json::json!({"file_write":"ask","command":"deny"})),
                false,
            ),
        );
        assert_eq!(app.permissions.as_ref().unwrap()["command"], "deny");
        apply_result(
            &mut app,
            ResultKind::PermissionsChanged(Ok(serde_json::json!({
                "file_write":"allow_session","command":"deny"
            }))),
        );
        assert_eq!(app.messages.last().unwrap().role, "PERMISSIONS");
        assert!(app
            .messages
            .last()
            .unwrap()
            .content
            .contains("file_write: allow_session"));
        apply_result(&mut app, ResultKind::Workspace(Err("denied".into())));
        assert!(app.status.contains("Workspace registration failed"));
    }

    #[test]
    fn agent_and_permission_commands_validate_locally_before_network() {
        let (tx, _rx) = mpsc::channel();
        let mut app = App {
            input: "/agent hello".into(),
            ..App::default()
        };
        assert!(!submit(&mut app, Path::new(""), &tx));
        assert!(!app.busy);
        assert!(app.status.contains("Register a workspace first"));
        app.input = "/permissions allow bogus".into();
        assert!(!submit(&mut app, Path::new(""), &tx));
        assert!(!app.busy);
        assert!(app.status.contains("invalid permission policy"));
        app.input = "/workspace".into();
        assert!(!submit(&mut app, Path::new(""), &tx));
        assert!(app.status.contains("none registered"));
        app.workspace_id = Some("workspace-1".into());
        app.input = "/agent".into();
        assert!(!submit(&mut app, Path::new(""), &tx));
        assert!(app.status.contains("Usage: /agent"));
    }
}
