//! MANACODE daemon with concurrent newline-delimited JSON-RPC clients.

use async_trait::async_trait;
use manacode_agent::{
    AgentError, AgentEvent, AgentRuntime, CancellationToken, Dispatcher, GatePermit,
    PermissionManager, PermitGate, StorePersistence,
};
use manacode_core::{LimitsHandle, ResourceLimits};
use manacode_provider::{chat::ChatStreamEvent, ollama::OllamaProvider, Provider};
use manacode_store::{Store, DATABASE_FILE_NAME};
use manacode_tools::WorkspaceRegistry;
use nix::{
    fcntl::{Flock, FlockArg},
    sys::socket::{getsockopt, sockopt::PeerCredentials},
    unistd::Uid,
};
use signal_hook::{
    consts::signal::{SIGINT, SIGTERM},
    flag,
};
use std::{
    env,
    fs::{self, OpenOptions},
    future::Future,
    io,
    os::unix::{
        fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener as TokioUnixListener, UnixStream as TokioUnixStream},
    sync::{mpsc, Mutex, Notify},
    task::JoinSet,
    time::{timeout, timeout_at, Instant},
};

fn paths() -> Result<(PathBuf, PathBuf), Box<dyn std::error::Error>> {
    let xdg_state_home = env::var_os("XDG_STATE_HOME");
    let home = env::var_os("HOME");
    let socket = manacode_ipc::resolve_socket_path(
        None,
        env::var_os("MANACODE_SOCKET"),
        xdg_state_home.clone(),
        home.clone(),
    )?;
    let base = manacode_ipc::resolve_state_dir(xdg_state_home, home)?.join("manacode");
    let db = env::var_os("MANACODE_DATABASE")
        .map(PathBuf::from)
        .unwrap_or_else(|| base.join(DATABASE_FILE_NAME));
    Ok((socket, db))
}

fn secure_dir(path: &Path, expected_uid: u32) -> io::Result<()> {
    fs::create_dir_all(path)?;
    let metadata = fs::metadata(path)?;
    if metadata.uid() != expected_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "state directory is not owned by this user",
        ));
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "could not restrict state directory {}: {error}",
                path.display()
            ),
        )
    })
}

struct SocketCleanup {
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl SocketCleanup {
    fn bind(path: PathBuf) -> io::Result<(UnixListener, Self)> {
        clear_stale_socket(&path)?;
        let listener = UnixListener::bind(&path)?;
        let metadata = fs::symlink_metadata(&path)?;
        let cleanup = Self {
            path: path.clone(),
            device: metadata.dev(),
            inode: metadata.ino(),
        };
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("could not restrict socket permissions: {error}"),
            )
        })?;
        Ok((listener, cleanup))
    }
}

fn clear_stale_socket(path: &Path) -> io::Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if !metadata.file_type().is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!("refusing to replace non-socket path {}", path.display()),
        ));
    }
    match UnixStream::connect(path) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!("another daemon is listening at {}", path.display()),
        )),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
            ) =>
        {
            let current = fs::symlink_metadata(path)?;
            if current.dev() != metadata.dev() || current.ino() != metadata.ino() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "socket path changed during stale-socket check",
                ));
            }
            fs::remove_file(path)
        }
        Err(error) => Err(error),
    }
}

impl Drop for SocketCleanup {
    fn drop(&mut self) {
        if let Ok(metadata) = fs::symlink_metadata(&self.path) {
            if metadata.file_type().is_socket()
                && metadata.dev() == self.device
                && metadata.ino() == self.inode
            {
                if let Err(error) = fs::remove_file(&self.path) {
                    tracing::warn!("could not remove daemon socket during shutdown: {error}");
                }
            }
        }
    }
}

fn process_uid() -> io::Result<u32> {
    Ok(Uid::current().as_raw())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestAdmissionError {
    ClientLimit,
    DaemonQueueFull,
    ApprovalCapacityFull,
    AgentControlCapacityFull,
}

/// Maximum outbound responses buffered per connection. This matches the
/// absolute validation cap for `outbound_queue_per_connection`; the configured
/// runtime value is enforced by the gate in front of the channel.
const MAX_OUTBOUND_QUEUE: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GateKind {
    Connections,
    ClientRequests,
    RequestCapacity,
    ApprovalClientRequests,
    ApprovalCapacity,
    AgentControlClientRequests,
    AgentControlCapacity,
    ChatWorkers,
    AgentSessions,
    FilesystemWorkers,
    OutboundQueue,
}

impl GateKind {
    fn limit(self, limits: &ResourceLimits) -> usize {
        match self {
            Self::Connections => limits.max_connections as usize,
            Self::ClientRequests => limits.max_requests_per_client as usize,
            Self::RequestCapacity => {
                limits.ordinary_workers as usize + limits.ordinary_queue as usize
            }
            Self::ApprovalClientRequests | Self::AgentControlClientRequests => {
                limits.max_requests_per_client as usize
            }
            Self::ApprovalCapacity | Self::AgentControlCapacity => limits.agent_sessions as usize,
            Self::ChatWorkers => limits.active_streams as usize,
            Self::AgentSessions => limits.agent_sessions as usize,
            Self::FilesystemWorkers => limits.filesystem_workers as usize,
            Self::OutboundQueue => limits.outbound_queue_per_connection as usize,
        }
    }
}

/// Adapts a daemon [`LimitGate`] to the agent runtime's provider-neutral gate.
#[derive(Clone)]
struct RuntimeGate(Arc<LimitGate>);

#[async_trait]
impl PermitGate for RuntimeGate {
    async fn acquire(&self) -> GatePermit {
        Box::new(self.0.acquire().await)
    }
}

/// A runtime-adjustable admission counter.
///
/// Existing permits always finish normally. When a limit is lowered, new
/// admissions wait until the active count falls below the new limit; when it
/// is raised, `notify_waiters` wakes blocked admissions.
struct LimitGate {
    kind: GateKind,
    active: AtomicUsize,
    limits: LimitsHandle,
    changed: Arc<Notify>,
}

impl LimitGate {
    fn new(kind: GateKind, limits: LimitsHandle, changed: Arc<Notify>) -> Arc<Self> {
        Arc::new(Self {
            kind,
            active: AtomicUsize::new(0),
            limits,
            changed,
        })
    }

    fn try_acquire(self: &Arc<Self>) -> Option<LimitPermit> {
        loop {
            let active = self.active.load(Ordering::Acquire);
            if active >= self.kind.limit(&self.limits.limits()) {
                return None;
            }
            if self
                .active
                .compare_exchange_weak(active, active + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Some(LimitPermit {
                    gate: Arc::clone(self),
                });
            }
        }
    }

    async fn acquire(self: &Arc<Self>) -> LimitPermit {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            // Register before re-checking capacity so a limit increase or
            // permit release cannot be missed between the check and the await.
            notified.as_mut().enable();
            if let Some(permit) = self.try_acquire() {
                return permit;
            }
            notified.await;
        }
    }
}

struct LimitPermit {
    gate: Arc<LimitGate>,
}

impl Drop for LimitPermit {
    fn drop(&mut self) {
        self.gate.active.fetch_sub(1, Ordering::AcqRel);
        self.gate.changed.notify_waiters();
    }
}

struct OutboundResponse {
    response: serde_json::Value,
    slot: LimitPermit,
}

#[derive(Clone)]
struct OutboundQueue {
    tx: mpsc::Sender<OutboundResponse>,
    gate: Arc<LimitGate>,
}

impl OutboundQueue {
    fn new(limits: LimitsHandle, changed: Arc<Notify>) -> (Self, mpsc::Receiver<OutboundResponse>) {
        let (tx, rx) = mpsc::channel(MAX_OUTBOUND_QUEUE);
        let gate = LimitGate::new(GateKind::OutboundQueue, limits, changed);
        (Self { tx, gate }, rx)
    }

    async fn send(&self, response: serde_json::Value) -> bool {
        let slot = self.gate.acquire().await;
        self.tx
            .send(OutboundResponse { response, slot })
            .await
            .is_ok()
    }

    async fn closed(&self) {
        self.tx.closed().await;
    }
}

#[derive(Clone)]
struct DaemonState {
    uid: u32,
    store: Arc<Mutex<Store>>,
    provider: Arc<dyn Provider>,
    chat_gate: Arc<LimitGate>,
    agent_runtime: Arc<AgentRuntime>,
    workspaces: Arc<WorkspaceRegistry>,
    filesystem_gate: Arc<LimitGate>,
    request_gate: Arc<LimitGate>,
    approval_gate: Arc<LimitGate>,
    agent_control_gate: Arc<LimitGate>,
    limits: LimitsHandle,
    limits_changed: Arc<Notify>,
    next_connection_id: Arc<AtomicU64>,
}

fn build_daemon_state(
    uid: u32,
    store: Arc<Mutex<Store>>,
    provider: Arc<dyn Provider>,
    limits: LimitsHandle,
    limits_changed: Arc<Notify>,
) -> Result<DaemonState, AgentError> {
    let chat_gate = LimitGate::new(
        GateKind::ChatWorkers,
        limits.clone(),
        Arc::clone(&limits_changed),
    );
    let agent_gate = LimitGate::new(
        GateKind::AgentSessions,
        limits.clone(),
        Arc::clone(&limits_changed),
    );
    let workspaces = Arc::new(WorkspaceRegistry::with_shared_limits(limits.clone()));
    let filesystem_gate = LimitGate::new(
        GateKind::FilesystemWorkers,
        limits.clone(),
        Arc::clone(&limits_changed),
    );
    let persistence = Arc::new(StorePersistence::new(Arc::clone(&store)));
    let permissions = Arc::new(PermissionManager::new(persistence));
    let dispatcher = Arc::new(Dispatcher::new(
        Arc::clone(&workspaces),
        Arc::new(RuntimeGate(Arc::clone(&filesystem_gate))),
    ));
    let agent_runtime = Arc::new(AgentRuntime::new(
        Arc::clone(&provider),
        permissions,
        dispatcher,
        limits.clone(),
        Arc::new(RuntimeGate(Arc::clone(&chat_gate))),
        Arc::new(RuntimeGate(Arc::clone(&agent_gate))),
    )?);
    Ok(DaemonState {
        uid,
        store,
        provider,
        chat_gate,
        agent_runtime,
        workspaces,
        filesystem_gate,
        request_gate: LimitGate::new(
            GateKind::RequestCapacity,
            limits.clone(),
            limits_changed.clone(),
        ),
        approval_gate: LimitGate::new(
            GateKind::ApprovalCapacity,
            limits.clone(),
            limits_changed.clone(),
        ),
        agent_control_gate: LimitGate::new(
            GateKind::AgentControlCapacity,
            limits.clone(),
            limits_changed.clone(),
        ),
        limits,
        limits_changed,
        next_connection_id: Arc::new(AtomicU64::new(1)),
    })
}

struct RequestAdmission {
    client_slot: LimitPermit,
    daemon_slot: LimitPermit,
}

fn admit_request(
    client_gate: &Arc<LimitGate>,
    daemon_gate: &Arc<LimitGate>,
) -> Result<RequestAdmission, RequestAdmissionError> {
    admit_request_with_reason(
        client_gate,
        daemon_gate,
        RequestAdmissionError::DaemonQueueFull,
    )
}

fn admit_request_with_reason(
    client_gate: &Arc<LimitGate>,
    daemon_gate: &Arc<LimitGate>,
    daemon_full_reason: RequestAdmissionError,
) -> Result<RequestAdmission, RequestAdmissionError> {
    let client_slot = client_gate
        .try_acquire()
        .ok_or(RequestAdmissionError::ClientLimit)?;
    let daemon_slot = daemon_gate.try_acquire().ok_or(daemon_full_reason)?;
    Ok(RequestAdmission {
        client_slot,
        daemon_slot,
    })
}

async fn with_request_timeout<F: Future>(
    duration: Duration,
    future: F,
) -> Result<F::Output, tokio::time::error::Elapsed> {
    timeout(duration, future).await
}

fn error_response_for(
    id: &Option<serde_json::Value>,
    code: i64,
    message: impl Into<String>,
) -> Option<serde_json::Value> {
    id.as_ref().map(|id| {
        serde_json::json!({
            "jsonrpc":"2.0",
            "id":id,
            "error":{"code":code,"message":message.into()}
        })
    })
}

fn timeout_response_for(id: &Option<serde_json::Value>) -> Option<serde_json::Value> {
    error_response_for(id, -32098, "Request execution timed out")
}

async fn drain_remaining_line<R: tokio::io::AsyncRead + Unpin>(reader: &mut R, max_bytes: usize) {
    let mut remaining = max_bytes;
    let mut buffer = [0u8; 4096];
    let _ = timeout(Duration::from_millis(250), async {
        while remaining > 0 {
            let limit = remaining.min(buffer.len());
            match reader.read(&mut buffer[..limit]).await {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    remaining -= count;
                    if buffer[..count].contains(&b'\n') {
                        break;
                    }
                }
            }
        }
    })
    .await;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamSendOutcome {
    Sent,
    BudgetExceeded,
    Closed,
}

fn encoded_frame_len(frame: &serde_json::Value) -> Option<usize> {
    serde_json::to_vec(frame)
        .ok()
        .and_then(|encoded| encoded.len().checked_add(1))
}

async fn send_stream_frame(
    queue: &OutboundQueue,
    frame: &serde_json::Value,
    sent_bytes: &mut usize,
    max_bytes: usize,
) -> StreamSendOutcome {
    let Some(frame_len) = encoded_frame_len(frame) else {
        return StreamSendOutcome::BudgetExceeded;
    };
    let Some(total) = sent_bytes.checked_add(frame_len) else {
        return StreamSendOutcome::BudgetExceeded;
    };
    if total > max_bytes {
        return StreamSendOutcome::BudgetExceeded;
    }
    if !queue.send(frame.clone()).await {
        return StreamSendOutcome::Closed;
    }
    *sent_bytes = total;
    StreamSendOutcome::Sent
}

fn fit_stream_terminal(
    response: serde_json::Value,
    limit_response: &serde_json::Value,
    sent_bytes: usize,
    max_bytes: usize,
) -> serde_json::Value {
    if encoded_frame_len(&response).is_some_and(|frame_len| {
        sent_bytes
            .checked_add(frame_len)
            .is_some_and(|total| total <= max_bytes)
    }) {
        response
    } else {
        limit_response.clone()
    }
}

fn stream_done_response(id: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"done":true}})
}

fn stream_limit_response(id: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc":"2.0",
        "id":id,
        "error":{"code":-32099,"message":"Response exceeded configured size limit"}
    })
}

async fn dispatch_chat_stream(
    provider: &dyn Provider,
    request: &serde_json::Value,
    queue: &OutboundQueue,
    limits: ResourceLimits,
) -> Option<serde_json::Value> {
    let parsed = match manacode_ipc::parse_chat_stream_request(request) {
        Ok(Some(parsed)) => parsed,
        Ok(None) => return None,
        Err(response) => return Some(response),
    };
    let mut stream = match provider.chat_stream(parsed.messages, parsed.tools).await {
        Ok(stream) => stream,
        Err(error) => return Some(manacode_ipc::provider_error_response(parsed.id, error)),
    };
    let max_bytes = limits.max_response_bytes as usize;
    let limit_response = stream_limit_response(parsed.id.clone());
    let Some(notification_budget) =
        encoded_frame_len(&limit_response).and_then(|reserve| max_bytes.checked_sub(reserve))
    else {
        return Some(limit_response);
    };
    let mut sent_bytes = 0usize;
    loop {
        match stream.next_event().await {
            Ok(Some(ChatStreamEvent::Delta(content))) => {
                if content.is_empty() {
                    continue;
                }
                let notification =
                    manacode_ipc::chat_stream_delta_notification(&parsed.id, &content);
                match send_stream_frame(queue, &notification, &mut sent_bytes, notification_budget)
                    .await
                {
                    StreamSendOutcome::Sent => {}
                    StreamSendOutcome::BudgetExceeded => {
                        return Some(limit_response);
                    }
                    StreamSendOutcome::Closed => return None,
                }
            }
            Ok(Some(ChatStreamEvent::ToolCalls(tool_calls))) => {
                if tool_calls.is_empty() {
                    continue;
                }
                let notification =
                    manacode_ipc::chat_stream_tool_calls_notification(&parsed.id, &tool_calls);
                match send_stream_frame(queue, &notification, &mut sent_bytes, notification_budget)
                    .await
                {
                    StreamSendOutcome::Sent => {}
                    StreamSendOutcome::BudgetExceeded => {
                        return Some(limit_response);
                    }
                    StreamSendOutcome::Closed => return None,
                }
            }
            Ok(None) => break,
            Err(error) => {
                let response = manacode_ipc::provider_error_response(parsed.id, error);
                return Some(fit_stream_terminal(
                    response,
                    &limit_response,
                    sent_bytes,
                    max_bytes,
                ));
            }
        }
    }
    let response = match stream.response() {
        Ok(_) => stream_done_response(parsed.id),
        Err(error) => manacode_ipc::provider_error_response(parsed.id, error),
    };
    Some(fit_stream_terminal(
        response,
        &limit_response,
        sent_bytes,
        max_bytes,
    ))
}

struct CancelOnDrop(CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

async fn send_agent_event(
    queue: &OutboundQueue,
    request_id: &serde_json::Value,
    event: &AgentEvent,
    sent_bytes: &mut usize,
    budget: usize,
) -> StreamSendOutcome {
    let notification = manacode_ipc::agent_event_notification(request_id, event);
    send_stream_frame(queue, &notification, sent_bytes, budget).await
}

async fn finish_cancelled_agent_run(
    run: &mut tokio::task::JoinHandle<Result<manacode_agent::AgentRunOutcome, AgentError>>,
    events: &mut mpsc::Receiver<AgentEvent>,
) -> Result<manacode_agent::AgentRunOutcome, AgentError> {
    loop {
        tokio::select! {
            result = &mut *run => return result.unwrap_or_else(|error| {
                tracing::warn!("agent runtime task failed during stream shutdown: {error}");
                Err(AgentError::EventClosed)
            }),
            event = events.recv() => if event.is_none() {
                return Err(AgentError::EventClosed);
            },
        }
    }
}

async fn dispatch_agent_run(
    runtime: Arc<AgentRuntime>,
    request: &serde_json::Value,
    queue: &OutboundQueue,
    limits: ResourceLimits,
    owner_id: u64,
    connection_cancel: CancellationToken,
) -> Option<serde_json::Value> {
    let parsed = match manacode_ipc::parse_agent_run_request(request) {
        Ok(Some(parsed)) => parsed,
        Ok(None) => return None,
        Err(response) => return Some(response),
    };
    let request_id = parsed.id.clone();
    let run_request = parsed.into_run_request(owner_id);
    let max_bytes = limits.max_response_bytes as usize;
    let limit_response = stream_limit_response(request_id.clone());
    let Some(notification_budget) =
        encoded_frame_len(&limit_response).and_then(|reserve| max_bytes.checked_sub(reserve))
    else {
        return Some(limit_response);
    };
    let cancel = CancellationToken::new();
    let (event_tx, mut event_rx) = mpsc::channel::<AgentEvent>(64);
    let run_cancel = cancel.clone();
    // Keep runtime cleanup alive when the client stream stops receiving.
    let mut run = tokio::spawn(async move { runtime.run(run_request, run_cancel, event_tx).await });
    let _cancel_guard = CancelOnDrop(cancel.clone());
    let mut sent_bytes = 0usize;
    let mut stream_end = None;
    let run_result: Result<manacode_agent::AgentRunOutcome, AgentError> = loop {
        tokio::select! {
            biased;
            result = &mut run => {
                let result = result.unwrap_or_else(|error| {
                    tracing::warn!("agent runtime task failed: {error}");
                    Err(AgentError::EventClosed)
                });
                while let Ok(event) = event_rx.try_recv() {
                    match send_agent_event(queue, &request_id, &event, &mut sent_bytes, notification_budget).await {
                        StreamSendOutcome::Sent => {}
                        StreamSendOutcome::BudgetExceeded => { stream_end = Some(Some(limit_response.clone())); break; }
                        StreamSendOutcome::Closed => { stream_end = Some(None); break; }
                    }
                }
                break result;
            }
            _ = queue.closed() => {
                stream_end = Some(None);
                cancel.cancel();
                break finish_cancelled_agent_run(&mut run, &mut event_rx).await;
            }
            _ = connection_cancel.cancelled() => {
                stream_end = Some(None);
                cancel.cancel();
                break finish_cancelled_agent_run(&mut run, &mut event_rx).await;
            }
            event = event_rx.recv() => match event {
                Some(event) => match send_agent_event(queue, &request_id, &event, &mut sent_bytes, notification_budget).await {
                    StreamSendOutcome::Sent => {}
                    StreamSendOutcome::BudgetExceeded => {
                        stream_end = Some(Some(limit_response.clone()));
                        cancel.cancel();
                        break finish_cancelled_agent_run(&mut run, &mut event_rx).await;
                    }
                    StreamSendOutcome::Closed => {
                        stream_end = Some(None);
                        cancel.cancel();
                        break finish_cancelled_agent_run(&mut run, &mut event_rx).await;
                    }
                },
                None => break (&mut run).await.unwrap_or_else(|error| {
                    tracing::warn!("agent runtime task failed: {error}");
                    Err(AgentError::EventClosed)
                }),
            }
        }
    };
    if let Err(error) = &run_result {
        if !matches!(error, AgentError::Cancelled) {
            tracing::warn!("agent runtime ended with an error while closing its stream: {error}");
        }
    }
    if let Some(response) = stream_end {
        return response;
    }
    let response = match run_result {
        Ok(outcome) => manacode_ipc::agent_stream_done_response(request_id, &outcome),
        Err(error) => manacode_ipc::agent_error_response(request_id, &error),
    };
    Some(fit_stream_terminal(
        response,
        &limit_response,
        sent_bytes,
        max_bytes,
    ))
}

async fn reject_oversized_request<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
    queue: &OutboundQueue,
    max_bytes: usize,
) {
    let _ = queue
        .send(
            serde_json::json!({"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"Request line too large"}}),
        )
        .await;
    drain_remaining_line(reader, max_bytes).await;
}

async fn handle_client(
    stream: TokioUnixStream,
    state: DaemonState,
    _connection_permit: LimitPermit,
    shutdown_cancel: CancellationToken,
) -> io::Result<()> {
    if getsockopt(&stream, PeerCredentials)?.uid() != state.uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "IPC peer has a different user id",
        ));
    }
    let owner_id = state.next_connection_id.fetch_add(1, Ordering::Relaxed);
    let connection_cancel = CancellationToken::new();
    let (read_half, write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let (queue, mut response_rx) =
        OutboundQueue::new(state.limits.clone(), Arc::clone(&state.limits_changed));
    let write_limits = state.limits.clone();
    let writer = tokio::spawn(async move {
        let mut write_half = write_half;
        while let Some(OutboundResponse { response, slot }) = response_rx.recv().await {
            drop(slot);
            write_response(&mut write_half, &response, write_limits.limits()).await?;
        }
        Ok::<(), io::Error>(())
    });
    let mut requests = JoinSet::new();
    let client_requests = LimitGate::new(
        GateKind::ClientRequests,
        state.limits.clone(),
        Arc::clone(&state.limits_changed),
    );
    let client_approvals = LimitGate::new(
        GateKind::ApprovalClientRequests,
        state.limits.clone(),
        Arc::clone(&state.limits_changed),
    );
    let client_agent_controls = LimitGate::new(
        GateKind::AgentControlClientRequests,
        state.limits.clone(),
        Arc::clone(&state.limits_changed),
    );
    let mut outcome = Ok(());
    let mut input = Vec::new();
    let mut eof = false;
    let mut read_deadline: Option<Instant> = None;
    loop {
        let loop_limits = state.limits.limits();
        let maximum = loop_limits.max_request_bytes as usize;
        let line = if let Some(newline) = input.iter().position(|byte| *byte == b'\n') {
            if newline + 1 > maximum {
                let _ = queue
                    .send(serde_json::json!({"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"Request line too large"}}))
                    .await;
                break;
            }
            let mut line: Vec<u8> = input.drain(..=newline).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            read_deadline = None;
            Some(line)
        } else if input.len() > maximum {
            reject_oversized_request(&mut reader, &queue, maximum).await;
            break;
        } else if eof {
            if input.is_empty() {
                break;
            }
            read_deadline = None;
            Some(std::mem::take(&mut input))
        } else {
            None
        };
        let Some(line) = line else {
            let read_timeout = if !input.is_empty() {
                Some(Duration::from_millis(
                    loop_limits.request_read_timeout_ms as u64,
                ))
            } else if requests.is_empty() {
                Some(Duration::from_millis(loop_limits.idle_timeout_ms as u64))
            } else {
                None
            };
            let deadline = match read_timeout {
                Some(read_timeout) => {
                    Some(*read_deadline.get_or_insert_with(|| Instant::now() + read_timeout))
                }
                None => {
                    // A quiet read side is expected while an active request
                    // streams events or waits for approval. The request-read
                    // timeout only bounds completion of a partial line.
                    read_deadline = None;
                    None
                }
            };
            let remaining_budget = (maximum + 1).saturating_sub(input.len());
            let mut buffer = [0u8; 8192];
            let read_limit = remaining_budget.min(buffer.len());
            let read = tokio::select! {
                // `read` is cancellation safe, unlike `read_until`, so poll
                // completion events without losing a partial request line.
                result = async {
                    match deadline {
                        Some(deadline) => timeout_at(deadline, reader.read(&mut buffer[..read_limit]))
                            .await
                            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "IPC request timed out"))?,
                        None => reader.read(&mut buffer[..read_limit]).await,
                    }
                } => match result {
                    Ok(read) => Some(read),
                    Err(error) => {
                        outcome = Err(error);
                        break;
                    }
                },
                completed = requests.join_next(), if !requests.is_empty() => {
                    if let Some(Err(error)) = completed {
                        tracing::warn!("IPC request task failed: {error}");
                    }
                    if requests.is_empty() && input.is_empty() {
                        read_deadline = None;
                    }
                    None
                }
                _ = queue.closed() => {
                    break;
                }
                _ = shutdown_cancel.cancelled() => {
                    break;
                }
            };
            let Some(read) = read else { continue };
            if read == 0 {
                eof = true;
            } else {
                input.extend_from_slice(&buffer[..read]);
            }
            continue;
        };
        let parsed = serde_json::from_slice::<serde_json::Value>(&line);
        match parsed {
            Ok(request) => {
                while let Some(result) = requests.try_join_next() {
                    if let Err(error) = result {
                        tracing::warn!("IPC request task failed: {error}");
                    }
                }
                let response_id = request.get("id").cloned();
                let is_approval_response =
                    request.get("method").and_then(serde_json::Value::as_str)
                        == Some(manacode_ipc::APPROVAL_RESPOND_METHOD);
                let is_agent_control = manacode_ipc::is_agent_control_method(&request);
                let admission_result = if is_approval_response {
                    admit_request_with_reason(
                        &client_approvals,
                        &state.approval_gate,
                        RequestAdmissionError::ApprovalCapacityFull,
                    )
                } else if is_agent_control {
                    admit_request_with_reason(
                        &client_agent_controls,
                        &state.agent_control_gate,
                        RequestAdmissionError::AgentControlCapacityFull,
                    )
                } else {
                    admit_request(&client_requests, &state.request_gate)
                };
                let admission = match admission_result {
                    Ok(admission) => admission,
                    Err(reason) => {
                        if let Some(response_id) = response_id {
                            let _ = queue.send(overload_response(response_id, reason)).await;
                        }
                        continue;
                    }
                };
                let timeout_ms = loop_limits.request_timeout_ms;
                let timeout_id = response_id.clone();
                let task_state = state.clone();
                let queue = queue.clone();
                let request_connection_cancel = connection_cancel.clone();
                let stream_limits = loop_limits;
                let is_stream_chat = request.get("method").and_then(serde_json::Value::as_str)
                    == Some(manacode_ipc::CHAT_STREAM_METHOD);
                let is_agent_run = manacode_ipc::is_agent_run_method(&request);
                requests.spawn(async move {
                    let stream_queue = queue.clone();
                    let response = if is_agent_run {
                        // AgentRuntime owns agent duration and terminal state.
                        let _client_slot = admission.client_slot;
                        let _daemon_slot = admission.daemon_slot;
                        dispatch_agent_run(
                            task_state.agent_runtime.clone(),
                            &request,
                            &stream_queue,
                            stream_limits,
                            owner_id,
                            request_connection_cancel,
                        )
                        .await
                    } else if manacode_ipc::is_tool_method(&request) {
                        // Filesystem workers need to return their actual
                        // result because dropping a blocking JoinHandle does
                        // not stop an in-flight mutation.
                        let _client_slot = admission.client_slot;
                        let _daemon_slot = admission.daemon_slot;
                        let workspaces = Arc::clone(&task_state.workspaces);
                        let filesystem_gate = Arc::clone(&task_state.filesystem_gate);
                        let slot = filesystem_gate.acquire().await;
                        let fallback_id = response_id.clone();
                        match tokio::task::spawn_blocking(move || {
                            let _slot = slot;
                            manacode_ipc::dispatch_tools(&request, workspaces.as_ref())
                        })
                        .await
                        {
                            Ok(response) => response,
                            Err(error) => {
                                tracing::warn!("filesystem worker task failed: {error}");
                                error_response_for(&fallback_id, -32603, "Filesystem worker failed")
                            }
                        }
                    } else {
                        with_request_timeout(Duration::from_millis(timeout_ms as u64), async move {
                            let _client_slot = admission.client_slot;
                            let _daemon_slot = admission.daemon_slot;
                            if is_agent_control {
                                let mut store = task_state.store.lock().await;
                                manacode_ipc::dispatch_agent_control(
                                    &request,
                                    &mut store,
                                    task_state.agent_runtime.permissions(),
                                    owner_id,
                                )
                            } else if manacode_ipc::is_provider_method(&request) {
                                if manacode_ipc::is_chat_method(&request) {
                                    let _slot = task_state.chat_gate.clone().acquire().await;
                                    if is_stream_chat {
                                        tokio::select! {
                                            biased;
                                            _ = request_connection_cancel.cancelled() => None,
                                            response = dispatch_chat_stream(
                                                task_state.provider.as_ref(),
                                                &request,
                                                &stream_queue,
                                                stream_limits,
                                            ) => response,
                                        }
                                    } else {
                                        manacode_ipc::dispatch_provider(
                                            &request,
                                            task_state.provider.as_ref(),
                                        )
                                        .await
                                    }
                                } else {
                                    manacode_ipc::dispatch_provider(
                                        &request,
                                        task_state.provider.as_ref(),
                                    )
                                    .await
                                }
                            } else if manacode_ipc::is_limits_method(&request) {
                                let mut store = task_state.store.lock().await;
                                let response = manacode_ipc::dispatch_limits(
                                    &request,
                                    &mut store,
                                    &task_state.limits,
                                );
                                drop(store);
                                if request.get("method").and_then(serde_json::Value::as_str)
                                    == Some("limits.set")
                                {
                                    task_state.limits_changed.notify_waiters();
                                    task_state.workspaces.notify_limits_changed();
                                }
                                response
                            } else {
                                let mut store = task_state.store.lock().await;
                                manacode_ipc::dispatch(&request, &mut store)
                            }
                        })
                        .await
                        .unwrap_or_else(|_| timeout_response_for(&timeout_id))
                    };
                    if let Some(response) = response {
                        let _ = queue.send(response).await;
                    }
                });
            }
            Err(_) => {
                let _ = queue
                    .send(serde_json::json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}}))
                    .await;
            }
        }
    }
    // Wake AgentRuntime even when its event receiver and outbound queue remain
    // open (for example, while it is waiting on an approval decision).
    connection_cancel.cancel();
    while requests.join_next().await.is_some() {}
    drop(queue);
    match writer.await {
        Ok(writer_result) => writer_result?,
        Err(error) => tracing::warn!("IPC response writer task failed: {error}"),
    }
    outcome
}

async fn write_response<W: AsyncWriteExt + Unpin>(
    stream: &mut W,
    response: &serde_json::Value,
    limits: ResourceLimits,
) -> io::Result<()> {
    let mut encoded = encode_response(response, limits).map_err(io::Error::other)?;
    encoded.push(b'\n');
    timeout(
        Duration::from_millis(limits.response_timeout_ms as u64),
        stream.write_all(&encoded),
    )
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "IPC response timed out"))??;
    Ok(())
}

fn encode_response(
    response: &serde_json::Value,
    limits: ResourceLimits,
) -> Result<Vec<u8>, serde_json::Error> {
    let limit = limits.max_response_bytes as usize;
    let encoded = serde_json::to_vec(response)?;
    if encoded.len().saturating_add(1) <= limit {
        return Ok(encoded);
    }
    let id = response
        .get("id")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let error_with_id = |id: serde_json::Value| {
        serde_json::to_vec(&serde_json::json!({
            "jsonrpc":"2.0","id":id,
            "error":{"code":-32099,"message":"Response exceeded configured size limit"}
        }))
    };
    let fallback = error_with_id(id)?;
    if fallback.len().saturating_add(1) <= limit {
        return Ok(fallback);
    }
    let fallback = error_with_id(serde_json::Value::Null)?;
    if fallback.len().saturating_add(1) <= limit {
        return Ok(fallback);
    }
    Ok(
        br#"{"jsonrpc":"2.0","id":null,"error":{"code":-32099,"message":"Response exceeded configured size limit"}}"#
            .to_vec(),
    )
}

fn overload_response(id: serde_json::Value, reason: RequestAdmissionError) -> serde_json::Value {
    let (message, kind) = match reason {
        RequestAdmissionError::ClientLimit => (
            "Too many in-flight requests for this client",
            "client_in_flight_limit",
        ),
        RequestAdmissionError::DaemonQueueFull => {
            ("Daemon request capacity is full", "daemon_request_capacity")
        }
        RequestAdmissionError::ApprovalCapacityFull => (
            "Approval response capacity is full",
            "approval_response_capacity",
        ),
        RequestAdmissionError::AgentControlCapacityFull => {
            ("Agent control capacity is full", "agent_control_capacity")
        }
    };
    serde_json::json!({
        "jsonrpc":"2.0","id":id,
        "error":{"code":-32096,"message":message,"data":{"kind":kind}}
    })
}

async fn serve() -> Result<(), Box<dyn std::error::Error>> {
    let (socket, database) = paths()?;
    let uid = process_uid()?;
    let socket_parent = socket
        .parent()
        .ok_or("socket path must have a parent directory")?;
    let database_parent = database
        .parent()
        .ok_or("database path must have a parent directory")?;
    secure_dir(socket_parent, uid)?;
    if database_parent != socket_parent {
        secure_dir(database_parent, uid)?;
    }

    let lock_path = socket.with_extension("lock");
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)?;
    fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600))?;
    let _instance_lock =
        Flock::lock(lock_file, FlockArg::LockExclusiveNonblock).map_err(|(_, error)| {
            io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("another daemon owns the instance lock: {error}"),
            )
        })?;

    // The kernel lock excludes other MANACODE instances before probing a socket.
    // A listening socket is preserved; only a refused connection is stale.
    let (listener, _cleanup) = SocketCleanup::bind(socket.clone())?;
    listener.set_nonblocking(true)?;
    let store = Store::open(&database)
        .map_err(|error| io::Error::other(format!("could not open settings database: {error}")))?;
    fs::set_permissions(&database, fs::Permissions::from_mode(0o600)).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("could not restrict database permissions: {error}"),
        )
    })?;
    let limits_config = store.load_limits_config().map_err(|error| {
        io::Error::other(format!("could not load limits configuration: {error}"))
    })?;
    let limits = LimitsHandle::new(&limits_config)
        .map_err(|error| io::Error::other(format!("invalid limits configuration: {error}")))?;
    let limits_changed = Arc::new(Notify::new());
    let shutdown = Arc::new(AtomicBool::new(false));
    flag::register(SIGINT, Arc::clone(&shutdown))?;
    flag::register(SIGTERM, Arc::clone(&shutdown))?;
    let endpoint = env::var("MANACODE_OLLAMA_ENDPOINT")
        .unwrap_or_else(|_| manacode_provider::ollama::DEFAULT_ENDPOINT.to_owned());
    let model = env::var("MANACODE_OLLAMA_MODEL").ok();
    let provider: Arc<dyn Provider> = Arc::new(OllamaProvider::with_options(
        endpoint,
        model,
        manacode_provider::ollama::DEFAULT_CONNECT_TIMEOUT,
        manacode_provider::ollama::DEFAULT_REQUEST_TIMEOUT,
    )?);
    let listener = TokioUnixListener::from_std(listener)?;
    let state = build_daemon_state(
        uid,
        Arc::new(Mutex::new(store)),
        provider,
        limits.clone(),
        Arc::clone(&limits_changed),
    )
    .map_err(|error| io::Error::other(format!("could not initialize agent runtime: {error}")))?;
    let connection_gate = LimitGate::new(GateKind::Connections, limits.clone(), limits_changed);
    let shutdown_cancel = CancellationToken::new();
    let mut clients = JoinSet::new();
    tracing::info!(socket = %socket.display(), "MANACODE daemon listening");

    while !shutdown.load(Ordering::Relaxed) {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    let connection_permit = match connection_gate.try_acquire() {
                        Some(permit) => permit,
                        None => {
                            let mut stream = stream;
                            let _ = write_response(
                                &mut stream,
                                &serde_json::json!({
                                    "jsonrpc":"2.0","id":null,
                                    "error":{"code":-32097,"message":"Daemon is at client capacity"}
                                }),
                                limits.limits(),
                            ).await;
                            continue;
                        }
                    };
                    clients.spawn(handle_client(
                        stream,
                        state.clone(),
                        connection_permit,
                        shutdown_cancel.clone(),
                    ));
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => tracing::warn!("could not accept IPC client: {error}"),
            },
            Some(result) = clients.join_next(), if !clients.is_empty() => {
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) if error.kind() == io::ErrorKind::TimedOut => {}
                    Ok(Err(error)) => tracing::warn!("IPC client failed: {error}"),
                    Err(error) => tracing::warn!("IPC client task failed: {error}"),
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(40)) => {}
        }
    }
    shutdown_cancel.cancel();
    while clients.join_next().await.is_some() {}
    tracing::info!("MANACODE daemon shutting down");
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_target(false)
        .init();
    match serve().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!("daemon failed: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use manacode_agent::{ApprovalPrompt, ToolCategory};
    use manacode_core::{LimitProfile, LimitsConfig};
    use manacode_provider::{
        chat::{ChatMessage, ChatResponse, ToolCall, ToolDefinition},
        ollama::OllamaProvider,
        ProviderCapabilities, ProviderError, ProviderInfo,
    };
    use serde_json::{json, Value};
    use std::{collections::VecDeque, sync::Mutex as StdMutex};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
    use tokio::task::JoinHandle;

    fn test_limits() -> ResourceLimits {
        ResourceLimits {
            max_request_bytes: 4096,
            max_response_bytes: 4096,
            max_requests_per_client: 2,
            request_timeout_ms: 1000,
            request_read_timeout_ms: 3000,
            idle_timeout_ms: 1000,
            response_timeout_ms: 1000,
            ordinary_workers: 1,
            ordinary_queue: 0,
            outbound_queue_per_connection: 2,
            ..ResourceLimits::default()
        }
    }

    fn stalled_provider() -> (std::net::TcpListener, Arc<dyn Provider>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let provider = OllamaProvider::with_options(
            endpoint,
            Some("test-model".to_owned()),
            Duration::from_millis(100),
            Duration::from_secs(30),
        )
        .unwrap();
        (listener, Arc::new(provider))
    }

    fn test_state(
        limits: ResourceLimits,
        provider: Arc<dyn Provider>,
        _request_slots: usize,
    ) -> DaemonState {
        let limits = LimitsHandle::from_limits(limits).unwrap();
        let changed = Arc::new(Notify::new());
        build_daemon_state(
            process_uid().unwrap(),
            Arc::new(Mutex::new(Store::open(":memory:").unwrap())),
            provider,
            limits,
            changed,
        )
        .unwrap()
    }

    struct TestClient {
        writer: OwnedWriteHalf,
        reader: BufReader<OwnedReadHalf>,
    }

    impl TestClient {
        async fn write_json(&mut self, value: &Value) {
            let mut encoded = serde_json::to_vec(value).unwrap();
            encoded.push(b'\n');
            self.writer.write_all(&encoded).await.unwrap();
        }

        async fn read_json(&mut self) -> Value {
            let mut line = String::new();
            timeout(Duration::from_secs(4), self.reader.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            serde_json::from_str(&line).unwrap()
        }
    }

    async fn spawn_test_client(state: DaemonState) -> (TestClient, JoinHandle<io::Result<()>>) {
        spawn_test_client_with_shutdown(state, CancellationToken::new()).await
    }

    async fn spawn_test_client_with_shutdown(
        state: DaemonState,
        shutdown_cancel: CancellationToken,
    ) -> (TestClient, JoinHandle<io::Result<()>>) {
        let (client, server) = TokioUnixStream::pair().unwrap();
        let gate = LimitGate::new(
            GateKind::Connections,
            state.limits.clone(),
            Arc::clone(&state.limits_changed),
        );
        let permit = gate.try_acquire().unwrap();
        let handle = tokio::spawn(handle_client(server, state, permit, shutdown_cancel));
        let (read_half, write_half) = client.into_split();
        (
            TestClient {
                writer: write_half,
                reader: BufReader::new(read_half),
            },
            handle,
        )
    }

    fn chat_request(id: u64) -> Value {
        json!({
            "jsonrpc":"2.0",
            "id":id,
            "method":"ollama.chat",
            "params":{"messages":[{"role":"user","content":"wait"}]}
        })
    }

    #[test]
    fn admission_enforces_client_and_daemon_limits() {
        let limits = LimitsHandle::from_limits(ResourceLimits {
            max_requests_per_client: 1,
            ordinary_workers: 1,
            ordinary_queue: 0,
            ..test_limits()
        })
        .unwrap();
        let changed = Arc::new(Notify::new());
        let client_gate = LimitGate::new(
            GateKind::ClientRequests,
            limits.clone(),
            Arc::clone(&changed),
        );
        let daemon_gate = LimitGate::new(GateKind::RequestCapacity, limits.clone(), changed);
        let held_daemon_slot = daemon_gate.try_acquire().unwrap();
        assert!(matches!(
            admit_request(&client_gate, &daemon_gate),
            Err(RequestAdmissionError::DaemonQueueFull)
        ));
        drop(held_daemon_slot);
        let admission = admit_request(&client_gate, &daemon_gate).unwrap();
        assert!(matches!(
            admit_request(&client_gate, &daemon_gate),
            Err(RequestAdmissionError::ClientLimit)
        ));
        drop(admission);
        assert!(admit_request(&client_gate, &daemon_gate).is_ok());
    }

    #[test]
    fn agent_control_lanes_are_independent_bounded_and_release_permits() {
        let limits = LimitsHandle::from_limits(ResourceLimits {
            max_requests_per_client: 1,
            agent_sessions: 1,
            ordinary_workers: 1,
            ordinary_queue: 0,
            ..test_limits()
        })
        .unwrap();
        let changed = Arc::new(Notify::new());
        let ordinary_client = LimitGate::new(
            GateKind::ClientRequests,
            limits.clone(),
            Arc::clone(&changed),
        );
        let ordinary_daemon = LimitGate::new(
            GateKind::RequestCapacity,
            limits.clone(),
            Arc::clone(&changed),
        );
        let approval_client = LimitGate::new(
            GateKind::ApprovalClientRequests,
            limits.clone(),
            Arc::clone(&changed),
        );
        let approval_daemon = LimitGate::new(
            GateKind::ApprovalCapacity,
            limits.clone(),
            Arc::clone(&changed),
        );
        let control_client = LimitGate::new(
            GateKind::AgentControlClientRequests,
            limits.clone(),
            Arc::clone(&changed),
        );
        let control_daemon = LimitGate::new(GateKind::AgentControlCapacity, limits, changed);

        let ordinary_slot = admit_request(&ordinary_client, &ordinary_daemon).unwrap();
        assert!(matches!(
            admit_request(&ordinary_client, &ordinary_daemon),
            Err(RequestAdmissionError::ClientLimit)
        ));
        let approval_slot = admit_request_with_reason(
            &approval_client,
            &approval_daemon,
            RequestAdmissionError::ApprovalCapacityFull,
        )
        .expect("approval lane must remain available while ordinary capacity is full");
        let control_slot = admit_request_with_reason(
            &control_client,
            &control_daemon,
            RequestAdmissionError::AgentControlCapacityFull,
        )
        .expect("Agent control lane must remain independent of ordinary capacity");

        let other_approval_client = LimitGate::new(
            GateKind::ApprovalClientRequests,
            approval_daemon.limits.clone(),
            Arc::clone(&approval_daemon.changed),
        );
        assert!(matches!(
            admit_request_with_reason(
                &other_approval_client,
                &approval_daemon,
                RequestAdmissionError::ApprovalCapacityFull,
            ),
            Err(RequestAdmissionError::ApprovalCapacityFull)
        ));

        let other_control_client = LimitGate::new(
            GateKind::AgentControlClientRequests,
            control_daemon.limits.clone(),
            Arc::clone(&control_daemon.changed),
        );
        assert!(matches!(
            admit_request_with_reason(
                &other_control_client,
                &control_daemon,
                RequestAdmissionError::AgentControlCapacityFull,
            ),
            Err(RequestAdmissionError::AgentControlCapacityFull)
        ));
        assert_eq!(approval_daemon.active.load(Ordering::Acquire), 1);
        assert_eq!(control_daemon.active.load(Ordering::Acquire), 1);

        drop(approval_slot);
        drop(control_slot);
        assert_eq!(approval_daemon.active.load(Ordering::Acquire), 0);
        assert_eq!(control_daemon.active.load(Ordering::Acquire), 0);
        assert!(admit_request_with_reason(
            &other_approval_client,
            &approval_daemon,
            RequestAdmissionError::ApprovalCapacityFull,
        )
        .is_ok());
        assert!(admit_request_with_reason(
            &other_control_client,
            &control_daemon,
            RequestAdmissionError::AgentControlCapacityFull,
        )
        .is_ok());
        drop(ordinary_slot);
    }

    #[test]
    fn response_encoding_falls_back_within_the_byte_bound() {
        let limits = test_limits();
        let huge_id =
            json!({"jsonrpc":"2.0","id":"request".repeat(2000),"result":"x".repeat(5000)});
        let encoded = encode_response(&huge_id, limits).unwrap();
        assert!(encoded.len() < limits.max_response_bytes as usize);
        let parsed: Value = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(parsed["error"]["code"], -32099);
        assert_eq!(parsed["id"], Value::Null);

        let normal_id = json!({"jsonrpc":"2.0","id":7,"result":"x".repeat(5000)});
        let encoded = encode_response(&normal_id, limits).unwrap();
        assert!(encoded.len() < limits.max_response_bytes as usize);
        let parsed: Value = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(parsed["error"]["code"], -32099);
        assert_eq!(parsed["id"], 7);
    }

    #[tokio::test]
    async fn response_write_timeout_is_reported() {
        let limits = ResourceLimits {
            response_timeout_ms: 20,
            ..ResourceLimits::default()
        };
        let (mut stream, _peer) = tokio::io::duplex(1);
        let response = json!({"jsonrpc":"2.0","id":1,"result":"x".repeat(1000)});
        let result = write_response(&mut stream, &response, limits).await;
        assert!(matches!(
            result,
            Err(error) if error.kind() == io::ErrorKind::TimedOut
        ));
    }

    #[tokio::test]
    async fn completed_requests_release_the_per_client_slot() {
        let (_listener, provider) = stalled_provider();
        let limits = ResourceLimits {
            max_requests_per_client: 1,
            ..test_limits()
        };
        let state = test_state(limits, provider, 1);
        let (mut client, server) = spawn_test_client(state).await;
        for id in 1..=2 {
            client
                .write_json(&json!({
                    "jsonrpc":"2.0",
                    "id":id,
                    "method":"settings.list",
                    "params":{}
                }))
                .await;
            let response = client.read_json().await;
            assert_eq!(response["id"], id);
            assert!(response["result"].is_array());
        }
        drop(client);
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn request_timeout_returns_a_structured_error() {
        let (listener, provider) = stalled_provider();
        let limits = test_limits();
        let state = test_state(limits, provider, 2);
        let (mut client, server) = spawn_test_client(state).await;
        client.write_json(&chat_request(1)).await;
        let response = client.read_json().await;
        assert_eq!(response["id"], 1);
        assert_eq!(response["error"]["code"], -32098);
        drop(client);
        server.await.unwrap().unwrap();
        drop(listener);
    }

    #[tokio::test]
    async fn per_client_request_limit_returns_an_overload_error() {
        let (listener, provider) = stalled_provider();
        let limits = ResourceLimits {
            max_requests_per_client: 1,
            request_timeout_ms: 1000,
            ..test_limits()
        };
        let state = test_state(limits, provider, 2);
        let (mut client, server) = spawn_test_client(state).await;
        let mut pipeline = serde_json::to_vec(&chat_request(1)).unwrap();
        pipeline.push(b'\n');
        pipeline.extend(
            serde_json::to_vec(&json!({
                "jsonrpc":"2.0","id":2,"method":"settings.list","params":{}
            }))
            .unwrap(),
        );
        pipeline.push(b'\n');
        client.writer.write_all(&pipeline).await.unwrap();
        let overload = client.read_json().await;
        assert_eq!(overload["id"], 2);
        assert_eq!(overload["error"]["code"], -32096);
        assert_eq!(overload["error"]["data"]["kind"], "client_in_flight_limit");
        let timed_out = client.read_json().await;
        assert_eq!(timed_out["id"], 1);
        assert_eq!(timed_out["error"]["code"], -32098);
        drop(client);
        server.await.unwrap().unwrap();
        drop(listener);
    }

    #[tokio::test]
    async fn daemon_request_capacity_returns_an_overload_error() {
        let (listener, provider) = stalled_provider();
        let limits = ResourceLimits {
            request_timeout_ms: 1000,
            ..test_limits()
        };
        let state = test_state(limits, provider, 1);
        let (mut client, server) = spawn_test_client(state).await;
        let mut pipeline = serde_json::to_vec(&chat_request(1)).unwrap();
        pipeline.push(b'\n');
        pipeline.extend(
            serde_json::to_vec(&json!({
                "jsonrpc":"2.0","id":2,"method":"settings.list","params":{}
            }))
            .unwrap(),
        );
        pipeline.push(b'\n');
        client.writer.write_all(&pipeline).await.unwrap();
        let overload = client.read_json().await;
        assert_eq!(overload["id"], 2);
        assert_eq!(overload["error"]["code"], -32096);
        assert_eq!(overload["error"]["data"]["kind"], "daemon_request_capacity");
        let timed_out = client.read_json().await;
        assert_eq!(timed_out["id"], 1);
        assert_eq!(timed_out["error"]["code"], -32098);
        drop(client);
        server.await.unwrap().unwrap();
        drop(listener);
    }

    #[tokio::test]
    async fn timed_out_notifications_do_not_emit_responses() {
        let (listener, provider) = stalled_provider();
        let limits = ResourceLimits {
            max_requests_per_client: 1,
            request_timeout_ms: 1000,
            ..test_limits()
        };
        let state = test_state(limits, provider, 2);
        let (mut client, server) = spawn_test_client(state).await;
        client
            .write_json(&json!({
                "jsonrpc":"2.0",
                "method":"ollama.chat",
                "params":{"messages":[{"role":"user","content":"wait"}]}
            }))
            .await;
        tokio::time::sleep(Duration::from_millis(1100)).await;
        client
            .write_json(&json!({
                "jsonrpc":"2.0","id":2,"method":"settings.list","params":{}
            }))
            .await;
        let response = client.read_json().await;
        assert_eq!(response["id"], 2);
        assert!(response["result"].is_array());
        drop(client);
        server.await.unwrap().unwrap();
        drop(listener);
    }

    #[tokio::test]
    async fn oversized_request_returns_an_error_and_drains_the_line() {
        let (listener, provider) = stalled_provider();
        let limits = test_limits();
        let state = test_state(limits, provider, 1);
        let (mut client, server) = spawn_test_client(state).await;
        let mut oversized = vec![b'x'; limits.max_request_bytes as usize + 1];
        oversized.push(b'\n');
        client.writer.write_all(&oversized).await.unwrap();
        let response = client.read_json().await;
        assert_eq!(response["error"]["code"], -32600);
        assert_eq!(response["error"]["message"], "Request line too large");
        drop(client);
        server.await.unwrap().unwrap();
        drop(listener);
    }

    #[tokio::test]
    async fn request_line_limit_accepts_the_exact_maximum_and_rejects_one_more() {
        let (listener, provider) = stalled_provider();
        let limits = test_limits();
        let state = test_state(limits, provider, 1);
        let (mut client, server) = spawn_test_client(state).await;
        let prefix = br#"{"jsonrpc":"2.0","id":1,"method":"settings.list","params":{}}"#;
        let maximum = limits.max_request_bytes as usize;
        let mut exact = prefix.to_vec();
        exact.resize(maximum - 1, b' ');
        exact.push(b'\n');
        assert_eq!(exact.len(), maximum);
        client.writer.write_all(&exact).await.unwrap();
        let response = client.read_json().await;
        assert!(response["result"].is_array(), "response: {response}");

        let mut oversized = prefix.to_vec();
        oversized.resize(maximum, b' ');
        oversized.push(b'\n');
        assert_eq!(oversized.len(), maximum + 1);
        client.writer.write_all(&oversized).await.unwrap();
        let error = client.read_json().await;
        assert_eq!(error["error"]["code"], -32600);
        assert_eq!(error["error"]["message"], "Request line too large");
        drop(client);
        server.await.unwrap().unwrap();
        drop(listener);
    }

    #[tokio::test]
    async fn partial_request_times_out() {
        let (_listener, provider) = stalled_provider();
        let limits = ResourceLimits {
            idle_timeout_ms: 1000,
            request_read_timeout_ms: 1000,
            ..test_limits()
        };
        let state = test_state(limits, provider, 1);
        let (mut client, server) = spawn_test_client(state).await;
        client.writer.write_all(b"{\"jsonrpc\":").await.unwrap();
        let result = timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            result,
            Err(error) if error.kind() == io::ErrorKind::TimedOut
        ));
    }

    #[tokio::test]
    async fn partial_line_survives_concurrent_request_completion() {
        let (listener, provider) = stalled_provider();
        let limits = ResourceLimits {
            request_timeout_ms: 1000,
            ..test_limits()
        };
        let state = test_state(limits, provider, 2);
        let (mut client, server) = spawn_test_client(state).await;
        client.write_json(&chat_request(1)).await;
        client
            .writer
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(1100)).await;
        let timed_out = client.read_json().await;
        assert_eq!(timed_out["id"], 1);
        assert_eq!(timed_out["error"]["code"], -32098);
        client
            .writer
            .write_all(b"\"settings.list\",\"params\":{}}\n")
            .await
            .unwrap();
        let response = client.read_json().await;
        assert_eq!(response["id"], 2);
        assert!(response["result"].is_array());
        drop(client);
        server.await.unwrap().unwrap();
        drop(listener);
    }

    fn custom_config(limits: ResourceLimits) -> LimitsConfig {
        LimitsConfig {
            profile: LimitProfile::Custom,
            custom: Some(limits),
        }
    }

    #[test]
    fn limit_gate_applies_runtime_changes_without_cancelling_active_permits() {
        let limits = LimitsHandle::new(&custom_config(ResourceLimits {
            max_requests_per_client: 2,
            ..test_limits()
        }))
        .unwrap();
        let changed = Arc::new(Notify::new());
        let gate = LimitGate::new(
            GateKind::ClientRequests,
            limits.clone(),
            Arc::clone(&changed),
        );
        let first = gate.try_acquire().unwrap();
        let second = gate.try_acquire().unwrap();
        assert!(gate.try_acquire().is_none());

        limits
            .replace(&custom_config(ResourceLimits {
                max_requests_per_client: 1,
                ..test_limits()
            }))
            .unwrap();
        changed.notify_waiters();
        // Both existing permits remain valid, but no new admission is allowed
        // until the active count is below the lowered limit.
        assert!(gate.try_acquire().is_none());
        drop(first);
        assert!(gate.try_acquire().is_none());
        drop(second);
        let replacement = gate.try_acquire().unwrap();
        drop(replacement);
        assert!(gate.try_acquire().is_some());
    }

    #[tokio::test]
    async fn runtime_limit_increase_wakes_blocked_async_admissions() {
        let limits = LimitsHandle::new(&custom_config(ResourceLimits {
            active_streams: 1,
            ..test_limits()
        }))
        .unwrap();
        let changed = Arc::new(Notify::new());
        let gate = LimitGate::new(GateKind::ChatWorkers, limits.clone(), Arc::clone(&changed));
        let held = gate.try_acquire().unwrap();
        assert!(gate.try_acquire().is_none());
        let waiting_gate = gate.clone();
        let waiter = tokio::spawn(async move { waiting_gate.acquire().await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!waiter.is_finished());

        limits
            .replace(&custom_config(ResourceLimits {
                active_streams: 2,
                ..test_limits()
            }))
            .unwrap();
        changed.notify_waiters();
        let permit = timeout(Duration::from_secs(1), waiter)
            .await
            .unwrap()
            .unwrap();
        assert!(gate.try_acquire().is_none());
        drop(permit);
        assert!(gate.try_acquire().is_some());
        drop(held);
    }

    #[tokio::test]
    async fn limits_rpc_get_set_rejects_invalid_without_partial_change() {
        let (_listener, provider) = stalled_provider();
        let initial = test_limits();
        let state = test_state(initial, provider, 1);
        let (mut client, server) = spawn_test_client(state.clone()).await;

        client
            .write_json(&json!({
                "jsonrpc":"2.0","id":1,"method":"limits.get","params":{}
            }))
            .await;
        let response = client.read_json().await;
        assert_eq!(response["result"]["profile"], "custom");
        assert_eq!(response["result"]["limits"], json!(initial));

        client
            .write_json(&json!({
                "jsonrpc":"2.0","id":2,"method":"limits.set",
                "params":{"profile":"low"}
            }))
            .await;
        let response = client.read_json().await;
        assert_eq!(response["result"]["profile"], "low");
        assert_eq!(response["result"]["limits"], json!(ResourceLimits::low()));
        assert_eq!(state.limits.limits(), ResourceLimits::low());

        let mut invalid = ResourceLimits::low();
        invalid.max_connections = 65;
        client
            .write_json(&json!({
                "jsonrpc":"2.0","id":3,"method":"limits.set",
                "params":{"profile":"custom","custom":invalid}
            }))
            .await;
        let response = client.read_json().await;
        assert_eq!(response["error"]["code"], -32602);
        assert_eq!(state.limits.limits(), ResourceLimits::low());

        let mut invalid_agent_step = ResourceLimits::low();
        invalid_agent_step.agent_max_steps = 0;
        client
            .write_json(&json!({
                "jsonrpc":"2.0","id":31,"method":"limits.set",
                "params":{"profile":"custom","custom":invalid_agent_step}
            }))
            .await;
        let response = client.read_json().await;
        assert_eq!(response["error"]["code"], -32602);
        assert!(response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("agent_max_steps"));
        assert_eq!(state.limits.limits(), ResourceLimits::low());

        let custom = ResourceLimits {
            max_connections: 6,
            ..ResourceLimits::low()
        };
        client
            .write_json(&json!({
                "jsonrpc":"2.0","id":4,"method":"limits.set",
                "params":{"profile":"custom","custom":custom}
            }))
            .await;
        let response = client.read_json().await;
        assert_eq!(response["result"]["profile"], "custom");
        assert_eq!(response["result"]["limits"], json!(custom));
        assert_eq!(state.limits.limits(), custom);

        drop(client);
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn idle_connection_times_out() {
        let (_listener, provider) = stalled_provider();
        let limits = ResourceLimits {
            idle_timeout_ms: 1000,
            ..test_limits()
        };
        let state = test_state(limits, provider, 1);
        let (_client, server) = spawn_test_client(state).await;
        let result = timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            result,
            Err(error) if error.kind() == io::ErrorKind::TimedOut
        ));
    }

    static NEXT_AGENT_TEST_WORKSPACE: AtomicU64 = AtomicU64::new(0);

    struct AgentTempWorkspace {
        root: PathBuf,
    }

    impl AgentTempWorkspace {
        fn new() -> Self {
            let id = NEXT_AGENT_TEST_WORKSPACE.fetch_add(1, Ordering::Relaxed);
            let root =
                env::temp_dir().join(format!("manacode-daemon-agent-{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            fs::write(root.join("hello.txt"), "hello world\n").unwrap();
            Self { root }
        }
    }

    impl Drop for AgentTempWorkspace {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[derive(Clone)]
    struct AgentProviderRequest {
        messages: Vec<ChatMessage>,
        tools: Vec<ToolDefinition>,
    }

    enum AgentScript {
        Reply(ChatResponse),
    }

    struct ScriptedAgentProvider {
        script: StdMutex<VecDeque<AgentScript>>,
        requests: StdMutex<Vec<AgentProviderRequest>>,
    }

    impl ScriptedAgentProvider {
        fn new(script: Vec<AgentScript>) -> Arc<Self> {
            Arc::new(Self {
                script: StdMutex::new(script.into()),
                requests: StdMutex::new(Vec::new()),
            })
        }

        fn reply(content: &str, tool_calls: Vec<ToolCall>) -> AgentScript {
            AgentScript::Reply(ChatResponse {
                content: content.to_owned(),
                tool_calls,
            })
        }

        fn requests(&self) -> Vec<AgentProviderRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Provider for ScriptedAgentProvider {
        fn info(&self) -> ProviderInfo {
            ProviderInfo {
                id: "scripted-daemon".into(),
                name: "Scripted Daemon Test Provider".into(),
            }
        }

        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                tool_calling: true,
                streaming: false,
            }
        }

        async fn list_models(&self) -> Result<Vec<manacode_provider::ModelInfo>, ProviderError> {
            Ok(Vec::new())
        }

        fn select_model(&self, _model: String) -> Result<(), ProviderError> {
            Ok(())
        }

        fn selected_model(&self) -> Option<String> {
            Some("scripted-model".into())
        }

        async fn chat(&self, _messages: Vec<ChatMessage>) -> Result<String, ProviderError> {
            Ok("unused".into())
        }

        async fn chat_with_tools(
            &self,
            messages: Vec<ChatMessage>,
            tools: Vec<ToolDefinition>,
        ) -> Result<ChatResponse, ProviderError> {
            self.requests
                .lock()
                .unwrap()
                .push(AgentProviderRequest { messages, tools });
            match self.script.lock().unwrap().pop_front() {
                Some(AgentScript::Reply(response)) => Ok(response),
                None => Err(ProviderError::InvalidRequest("no scripted response")),
            }
        }
    }

    fn agent_test_state(
        provider: &Arc<ScriptedAgentProvider>,
        limits: ResourceLimits,
    ) -> (DaemonState, AgentTempWorkspace, String) {
        let workspace = AgentTempWorkspace::new();
        let provider_dyn: Arc<dyn Provider> = Arc::clone(provider) as Arc<dyn Provider>;
        let state = test_state(limits, provider_dyn, 1);
        let info = state.workspaces.register(&workspace.root).unwrap();
        (state, workspace, info.id)
    }

    fn agent_run_request(
        id: u64,
        workspace_id: &str,
        prompt: &str,
        session_id: Option<&str>,
    ) -> Value {
        let mut params = json!({"workspace_id": workspace_id, "prompt": prompt});
        if let Some(session_id) = session_id {
            params["session_id"] = json!(session_id);
        }
        json!({"jsonrpc":"2.0","id":id,"method":"agent.run","params":params})
    }

    fn approval_respond_request(id: u64, prompt: &ApprovalPrompt, decision: &str) -> Value {
        json!({
            "jsonrpc":"2.0",
            "id":id,
            "method":"approval.respond",
            "params":{
                "approval_id":prompt.approval_id,
                "request_hash":prompt.request_hash,
                "decision":decision
            }
        })
    }

    async fn read_agent_frame(
        client: &mut TestClient,
        request_id: &Value,
    ) -> Result<AgentEvent, Value> {
        let frame = client.read_json().await;
        match manacode_ipc::parse_agent_event_notification(&frame, request_id) {
            Ok(Some(event)) => Ok(event),
            Ok(None) => Err(frame),
            Err(message) => panic!("invalid agent frame ({message}): {frame}"),
        }
    }

    async fn read_until_approval(
        client: &mut TestClient,
        request_id: &Value,
    ) -> (Vec<AgentEvent>, ApprovalPrompt) {
        let mut events = Vec::new();
        loop {
            match read_agent_frame(client, request_id).await {
                Ok(AgentEvent::ApprovalRequired { approval }) => {
                    events.push(AgentEvent::ApprovalRequired {
                        approval: approval.clone(),
                    });
                    return (events, approval);
                }
                Ok(event) => events.push(event),
                Err(response) => panic!("agent run ended before approval prompt: {response}"),
            }
        }
    }

    async fn read_until_terminal(
        client: &mut TestClient,
        request_id: &Value,
    ) -> (Vec<AgentEvent>, Value) {
        let mut events = Vec::new();
        loop {
            match read_agent_frame(client, request_id).await {
                Ok(event) => events.push(event),
                Err(response) => return (events, response),
            }
        }
    }

    async fn read_rpc_response_collecting_agent_events(
        client: &mut TestClient,
        agent_request_id: &Value,
        expected_response_id: u64,
        events: &mut Vec<AgentEvent>,
    ) -> Value {
        loop {
            let frame = client.read_json().await;
            match manacode_ipc::parse_agent_event_notification(&frame, agent_request_id) {
                Ok(Some(event)) => events.push(event),
                Ok(None) => {
                    assert_eq!(frame["id"], json!(expected_response_id), "frame: {frame}");
                    return frame;
                }
                Err(message) => panic!("invalid agent frame ({message}): {frame}"),
            }
        }
    }

    fn assert_agent_done(response: &Value, session_id: &str, steps: u16) {
        assert_eq!(
            response["result"],
            json!({
                "done": true,
                "session_id": session_id,
                "steps": steps,
                "state": "completed"
            }),
            "response: {response}"
        );
    }

    #[tokio::test]
    async fn agent_run_streams_read_only_tool_loop_and_audit_is_queryable() {
        let provider = ScriptedAgentProvider::new(vec![
            ScriptedAgentProvider::reply(
                "checking",
                vec![
                    ToolCall::new("filesystem.read", json!({"path":"hello.txt"}))
                        .with_id("provider-call-1"),
                ],
            ),
            ScriptedAgentProvider::reply("Done: hello world", Vec::new()),
        ]);
        let limits = ResourceLimits {
            request_timeout_ms: 10_000,
            ..test_limits()
        };
        let (state, _workspace, workspace_id) = agent_test_state(&provider, limits);
        let (mut client, server) = spawn_test_client(state).await;
        client
            .write_json(&agent_run_request(
                1,
                &workspace_id,
                "read hello.txt",
                Some("session-read"),
            ))
            .await;
        let (events, response) = read_until_terminal(&mut client, &json!(1)).await;
        assert_agent_done(&response, "session-read", 2);
        assert!(matches!(
            events.first(),
            Some(AgentEvent::SessionStarted { session_id, workspace_id: started_workspace })
                if session_id == "session-read" && started_workspace == &workspace_id
        ));
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolCompleted { tool, outcome, .. }
                if tool == "filesystem.read" && outcome == "ok"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::TextDelta { content } if content == "Done: hello world"
        )));
        assert!(events
            .iter()
            .any(|event| matches!(event, AgentEvent::Completed { steps: 2, .. })));

        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        for request in &requests {
            assert_eq!(request.tools.len(), 8);
            for tool in &request.tools {
                assert!(tool.parameters["properties"].get("workspace_id").is_none());
                assert!(!tool.parameters["required"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|value| value == "workspace_id"));
            }
        }
        let tool_result = requests[1]
            .messages
            .iter()
            .find(|message| message.role == manacode_provider::chat::ChatRole::Tool)
            .expect("tool result retained");
        assert_eq!(tool_result.tool_call_id.as_deref(), Some("provider-call-1"));
        assert!(tool_result.content.contains("hello world"));

        client
            .write_json(&json!({
                "jsonrpc":"2.0","id":2,"method":"audit.list",
                "params":{"session_id":"session-read"}
            }))
            .await;
        let audit = client.read_json().await;
        let events = audit["result"]["events"].as_array().unwrap();
        assert!(events
            .iter()
            .any(|event| { event["action"] == "tool.call" && event["outcome"] == "authorized" }));
        assert!(events
            .iter()
            .any(|event| { event["action"] == "tool.result" && event["outcome"] == "ok" }));
        assert!(!events
            .iter()
            .any(|event| { event["action"] == "approval.request" }));

        client
            .write_json(&json!({
                "jsonrpc":"2.0","id":3,"method":"permissions.get","params":{}
            }))
            .await;
        let permissions = client.read_json().await;
        assert_eq!(
            permissions["result"],
            json!({"file_write":"ask","command":"ask"})
        );
        drop(client);
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn agent_approval_requires_same_connection_exact_binding_and_is_single_use() {
        let marker = "unique-body-marker-92831";
        let provider = ScriptedAgentProvider::new(vec![
            ScriptedAgentProvider::reply(
                "writing",
                vec![ToolCall::new(
                    "filesystem.write",
                    json!({"path":"new.txt","content":marker}),
                )
                .with_id("write-1")],
            ),
            ScriptedAgentProvider::reply("written", Vec::new()),
        ]);
        let limits = ResourceLimits {
            request_timeout_ms: 10_000,
            approval_timeout_ms: 5000,
            ordinary_workers: 4,
            ordinary_queue: 4,
            ..test_limits()
        };
        let (state, workspace, workspace_id) = agent_test_state(&provider, limits);
        let (mut owner, owner_server) = spawn_test_client(state.clone()).await;
        let (mut intruder, intruder_server) = spawn_test_client(state).await;
        owner
            .write_json(&agent_run_request(
                1,
                &workspace_id,
                "write new.txt",
                Some("session-approval"),
            ))
            .await;
        let (mut events, prompt) = read_until_approval(&mut owner, &json!(1)).await;
        assert_eq!(prompt.tool, "filesystem.write");
        assert_eq!(prompt.category, ToolCategory::FileWrite);
        assert_eq!(prompt.workspace_id, workspace_id);
        assert!(!prompt.summary.contains(marker));
        assert!(prompt.details.get("content").is_none());
        assert_eq!(prompt.details["content_bytes"], marker.len());
        assert!(!workspace.root.join("new.txt").exists());

        intruder
            .write_json(&approval_respond_request(10, &prompt, "approve"))
            .await;
        let cross_connection = intruder.read_json().await;
        assert_eq!(cross_connection["error"]["code"], -32063);
        assert_eq!(
            cross_connection["error"]["data"]["kind"],
            "approval_owner_mismatch"
        );

        owner
            .write_json(&json!({
                "jsonrpc":"2.0","id":2,"method":"approval.respond",
                "params":{
                    "approval_id":prompt.approval_id,
                    "request_hash":"forged-hash",
                    "decision":"approve"
                }
            }))
            .await;
        let forged = owner.read_json().await;
        assert_eq!(forged["error"]["code"], -32064);
        assert_eq!(forged["error"]["data"]["kind"], "approval_mismatch");
        assert!(!workspace.root.join("new.txt").exists());

        owner
            .write_json(&approval_respond_request(3, &prompt, "approve"))
            .await;
        let approval_response =
            read_rpc_response_collecting_agent_events(&mut owner, &json!(1), 3, &mut events).await;
        assert_eq!(
            approval_response["result"],
            json!({"approval_id":prompt.approval_id,"decision":"approve"})
        );
        let (rest, response) = read_until_terminal(&mut owner, &json!(1)).await;
        events.extend(rest);
        assert_agent_done(&response, "session-approval", 2);
        assert_eq!(
            fs::read_to_string(workspace.root.join("new.txt")).unwrap(),
            marker
        );
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ApprovalResolved { decision, .. } if decision == "approved"
        )));

        owner
            .write_json(&approval_respond_request(4, &prompt, "deny"))
            .await;
        let duplicate = owner.read_json().await;
        assert_eq!(duplicate["error"]["code"], -32061);
        assert_eq!(duplicate["error"]["data"]["kind"], "approval_duplicate");

        drop(owner);
        owner_server.await.unwrap().unwrap();
        drop(intruder);
        intruder_server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn agent_approval_denial_is_audited_and_never_executes() {
        let provider = ScriptedAgentProvider::new(vec![
            ScriptedAgentProvider::reply(
                "writing",
                vec![ToolCall::new(
                    "filesystem.write",
                    json!({"path":"denied.txt","content":"never"}),
                )
                .with_id("write-denied")],
            ),
            ScriptedAgentProvider::reply("understood", Vec::new()),
        ]);
        let limits = ResourceLimits {
            request_timeout_ms: 10_000,
            approval_timeout_ms: 5000,
            ordinary_workers: 4,
            ordinary_queue: 4,
            ..test_limits()
        };
        let (state, workspace, workspace_id) = agent_test_state(&provider, limits);
        let (mut client, server) = spawn_test_client(state).await;
        client
            .write_json(&agent_run_request(
                1,
                &workspace_id,
                "write denied.txt",
                Some("session-denied"),
            ))
            .await;
        let (mut events, prompt) = read_until_approval(&mut client, &json!(1)).await;
        client
            .write_json(&approval_respond_request(2, &prompt, "deny"))
            .await;
        let denial_response =
            read_rpc_response_collecting_agent_events(&mut client, &json!(1), 2, &mut events).await;
        assert_eq!(denial_response["result"]["decision"], "deny");
        let (rest, response) = read_until_terminal(&mut client, &json!(1)).await;
        events.extend(rest);
        assert_agent_done(&response, "session-denied", 2);
        assert!(!workspace.root.join("denied.txt").exists());
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ApprovalResolved { decision, .. } if decision == "denied"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolDenied { reason, .. } if reason == "approval_denied"
        )));
        assert!(!events
            .iter()
            .any(|event| matches!(event, AgentEvent::ToolStarted { .. })));

        client
            .write_json(&json!({
                "jsonrpc":"2.0","id":3,"method":"audit.list",
                "params":{"session_id":"session-denied"}
            }))
            .await;
        let audit = client.read_json().await;
        let events = audit["result"]["events"].as_array().unwrap();
        assert!(events.iter().any(|event| {
            event["action"] == "approval.request" && event["outcome"] == "pending"
        }));
        assert!(events.iter().any(|event| {
            event["action"] == "approval.decision"
                && event["decision"] == "denied"
                && event["outcome"] == "denied"
        }));
        assert!(events.iter().any(|event| {
            event["action"] == "tool.call"
                && event["decision"] == "denied_by_user"
                && event["outcome"] == "denied"
        }));
        drop(client);
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn expired_agent_approval_denies_side_effect_and_rejects_late_response() {
        let provider = ScriptedAgentProvider::new(vec![
            ScriptedAgentProvider::reply(
                "writing",
                vec![ToolCall::new(
                    "filesystem.write",
                    json!({"path":"expired.txt","content":"never"}),
                )
                .with_id("write-expired")],
            ),
            ScriptedAgentProvider::reply("expired", Vec::new()),
        ]);
        let limits = ResourceLimits {
            request_timeout_ms: 5000,
            approval_timeout_ms: 1000,
            ..test_limits()
        };
        let (state, workspace, workspace_id) = agent_test_state(&provider, limits);
        let (mut client, server) = spawn_test_client(state).await;
        client
            .write_json(&agent_run_request(
                1,
                &workspace_id,
                "write expired.txt",
                Some("session-expired"),
            ))
            .await;
        let (mut events, prompt) = read_until_approval(&mut client, &json!(1)).await;
        let (rest, response) = read_until_terminal(&mut client, &json!(1)).await;
        events.extend(rest);
        assert_agent_done(&response, "session-expired", 2);
        assert!(!workspace.root.join("expired.txt").exists());
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ApprovalResolved { decision, .. } if decision == "expired"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolDenied { reason, .. } if reason == "approval_expired"
        )));

        client
            .write_json(&approval_respond_request(2, &prompt, "approve"))
            .await;
        let late = client.read_json().await;
        assert_eq!(late["error"]["code"], -32061);
        assert_eq!(late["error"]["data"]["kind"], "approval_duplicate");
        assert!(!workspace.root.join("expired.txt").exists());
        drop(client);
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn agent_permission_policy_update_is_audited_and_denies_file_mutations() {
        let provider = ScriptedAgentProvider::new(vec![
            ScriptedAgentProvider::reply(
                "trying",
                vec![ToolCall::new(
                    "filesystem.write",
                    json!({"path":"blocked.txt","content":"no"}),
                )
                .with_id("write-blocked")],
            ),
            ScriptedAgentProvider::reply("blocked", Vec::new()),
        ]);
        let limits = ResourceLimits {
            request_timeout_ms: 10_000,
            ..test_limits()
        };
        let (state, workspace, workspace_id) = agent_test_state(&provider, limits);
        let (mut client, server) = spawn_test_client(state).await;
        client
            .write_json(&json!({
                "jsonrpc":"2.0","id":1,"method":"permissions.set",
                "params":{"file_write":"deny","command":"ask"}
            }))
            .await;
        let updated = client.read_json().await;
        assert_eq!(
            updated["result"],
            json!({"file_write":"deny","command":"ask"})
        );

        client
            .write_json(&json!({
                "jsonrpc":"2.0","id":2,"method":"permissions.set",
                "params":{"file_write":"allow","command":"ask","extra":true}
            }))
            .await;
        let invalid = client.read_json().await;
        assert_eq!(invalid["error"]["code"], -32602);

        client
            .write_json(&agent_run_request(
                3,
                &workspace_id,
                "write blocked file",
                Some("session-deny-policy"),
            ))
            .await;
        let (events, response) = read_until_terminal(&mut client, &json!(3)).await;
        assert_agent_done(&response, "session-deny-policy", 2);
        assert!(!workspace.root.join("blocked.txt").exists());
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolDenied { tool, reason, .. }
                if tool == "filesystem.write" && reason == "policy_denied"
        )));
        assert!(!events
            .iter()
            .any(|event| matches!(event, AgentEvent::ApprovalRequired { .. })));

        client
            .write_json(&json!({
                "jsonrpc":"2.0","id":4,"method":"permissions.get","params":{}
            }))
            .await;
        let policy = client.read_json().await;
        assert_eq!(
            policy["result"],
            json!({"file_write":"deny","command":"ask"})
        );

        client
            .write_json(&json!({
                "jsonrpc":"2.0","id":5,"method":"audit.list",
                "params":{"session_id":"session-deny-policy"}
            }))
            .await;
        let audit = client.read_json().await;
        let events = audit["result"]["events"].as_array().unwrap();
        assert!(events.iter().any(|event| {
            event["action"] == "tool.call"
                && event["decision"] == "denied_by_policy"
                && event["outcome"] == "denied"
        }));

        client
            .write_json(&json!({
                "jsonrpc":"2.0","id":6,"method":"audit.list","params":{"limit":50}
            }))
            .await;
        let audit = client.read_json().await;
        let events = audit["result"]["events"].as_array().unwrap();
        assert!(events.iter().any(|event| {
            event["action"] == "permissions.set"
                && event["actor"] == "local"
                && event["detail"]
                    .as_str()
                    .is_some_and(|detail| detail.contains("file_write=deny"))
        }));
        drop(client);
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn invalid_model_tool_calls_and_workspace_injection_fail_closed_before_execution() {
        let provider = ScriptedAgentProvider::new(vec![
            ScriptedAgentProvider::reply(
                "calling",
                vec![
                    ToolCall::new(
                        "filesystem.write",
                        json!({"path":"should-not-exist.txt","content":"x"}),
                    )
                    .with_id("first-call"),
                    ToolCall::new(
                        "filesystem.read",
                        json!({"path":"hello.txt","workspace_id":"workspace-forged"}),
                    )
                    .with_id("second-call"),
                ],
            ),
            ScriptedAgentProvider::reply(
                "local-only",
                vec![ToolCall::new(
                    "permissions.set",
                    json!({"file_write":"allow","command":"allow"}),
                )
                .with_id("local-call")],
            ),
        ]);
        let limits = ResourceLimits {
            request_timeout_ms: 10_000,
            ..test_limits()
        };
        let (state, workspace, workspace_id) = agent_test_state(&provider, limits);
        let (mut client, server) = spawn_test_client(state).await;
        client
            .write_json(&agent_run_request(
                1,
                &workspace_id,
                "run invalid calls",
                Some("session-invalid"),
            ))
            .await;
        let (events, response) = read_until_terminal(&mut client, &json!(1)).await;
        assert_eq!(response["error"]["code"], -32602);
        assert_eq!(response["error"]["data"]["kind"], "invalid_tool_call");
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::Failed { code, .. } if code == "invalid_tool_call"
        )));
        assert!(!events
            .iter()
            .any(|event| matches!(event, AgentEvent::ToolStarted { .. })));
        assert!(!workspace.root.join("should-not-exist.txt").exists());

        client
            .write_json(&agent_run_request(
                2,
                &workspace_id,
                "call local-only method",
                Some("session-local-only"),
            ))
            .await;
        let (events, response) = read_until_terminal(&mut client, &json!(2)).await;
        assert_eq!(response["error"]["code"], -32602);
        assert_eq!(response["error"]["data"]["kind"], "invalid_tool_call");
        assert!(!events
            .iter()
            .any(|event| matches!(event, AgentEvent::ToolStarted { .. })));

        client
            .write_json(&json!({
                "jsonrpc":"2.0","id":3,"method":"permissions.get","params":{}
            }))
            .await;
        let policy = client.read_json().await;
        assert_eq!(
            policy["result"],
            json!({"file_write":"ask","command":"ask"})
        );
        drop(client);
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn client_disconnect_cancels_pending_approval_and_releases_session() {
        let provider = ScriptedAgentProvider::new(vec![
            ScriptedAgentProvider::reply(
                "waiting",
                vec![ToolCall::new(
                    "filesystem.write",
                    json!({"path":"cancel.txt","content":"never"}),
                )
                .with_id("write-cancel")],
            ),
            ScriptedAgentProvider::reply("done", Vec::new()),
        ]);
        let limits = ResourceLimits {
            request_timeout_ms: 3000,
            approval_timeout_ms: 10_000,
            ..test_limits()
        };
        let (state, workspace, workspace_id) = agent_test_state(&provider, limits);
        let (mut first, first_server) = spawn_test_client(state.clone()).await;
        first
            .write_json(&agent_run_request(
                1,
                &workspace_id,
                "write cancel.txt",
                Some("session-cancel"),
            ))
            .await;
        let (_events, prompt) = read_until_approval(&mut first, &json!(1)).await;
        assert_eq!(state.agent_runtime.permissions().pending_count(), 1);
        drop(first);
        first_server.await.unwrap().unwrap();
        assert_eq!(state.agent_runtime.permissions().pending_count(), 0);
        assert!(!workspace.root.join("cancel.txt").exists());

        let (mut second, second_server) = spawn_test_client(state).await;
        second
            .write_json(&approval_respond_request(2, &prompt, "approve"))
            .await;
        let late = second.read_json().await;
        assert_eq!(late["error"]["code"], -32061);
        assert_eq!(late["error"]["data"]["kind"], "approval_duplicate");

        second
            .write_json(&agent_run_request(
                3,
                &workspace_id,
                "again",
                Some("session-cancel"),
            ))
            .await;
        let (events, response) = read_until_terminal(&mut second, &json!(3)).await;
        assert_agent_done(&response, "session-cancel", 1);
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::TextDelta { content } if content == "done"
        )));
        assert!(!workspace.root.join("cancel.txt").exists());
        drop(second);
        second_server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn client_disconnect_during_tool_execution_drains_runtime_audit() {
        let provider = ScriptedAgentProvider::new(vec![ScriptedAgentProvider::reply(
            "running a command",
            vec![ToolCall::new(
                "command.run",
                json!({
                    "executable":"sh",
                    "args":["-c","touch disconnect-command-started; sleep 30"],
                    "cwd":"."
                }),
            )
            .with_id("disconnect-command")],
        )]);
        let (state, workspace, workspace_id) = agent_test_state(&provider, test_limits());
        let (mut client, server) = spawn_test_client(state.clone()).await;
        client
            .write_json(&agent_run_request(
                1,
                &workspace_id,
                "run a command",
                Some("session-disconnect-tool"),
            ))
            .await;
        let (events, prompt) = read_until_approval(&mut client, &json!(1)).await;
        assert!(events
            .iter()
            .any(|event| matches!(event, AgentEvent::ApprovalRequired { .. })));
        client
            .write_json(&approval_respond_request(2, &prompt, "approve"))
            .await;
        loop {
            let value = client.read_json().await;
            if let Some(event) =
                manacode_ipc::parse_agent_event_notification(&value, &json!(1)).unwrap()
            {
                if matches!(event, AgentEvent::ToolStarted { tool, .. } if tool == "command.run") {
                    break;
                }
            }
        }
        timeout(Duration::from_secs(2), async {
            while !workspace.root.join("disconnect-command-started").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("unsandboxed command should start before client disconnect");
        drop(client);
        server.await.unwrap().unwrap();
        let store = state.store.lock().await;
        let audit = store
            .list_audit_events(None, Some("session-disconnect-tool"), 100)
            .unwrap();
        assert!(audit.iter().any(|event| {
            event.action == "tool.result" && event.outcome.as_deref() == Some("cancelled")
        }));
    }

    #[tokio::test]
    async fn daemon_shutdown_cancels_agent_waiting_for_approval_and_joins_cleanup() {
        let provider = ScriptedAgentProvider::new(vec![ScriptedAgentProvider::reply(
            "waiting",
            vec![ToolCall::new(
                "filesystem.write",
                json!({"path":"shutdown.txt","content":"never"}),
            )
            .with_id("shutdown-write")],
        )]);
        let limits = ResourceLimits {
            approval_timeout_ms: 10_000,
            ..test_limits()
        };
        let (state, workspace, workspace_id) = agent_test_state(&provider, limits);
        let shutdown_cancel = CancellationToken::new();
        let (mut client, server) =
            spawn_test_client_with_shutdown(state.clone(), shutdown_cancel.clone()).await;
        client
            .write_json(&agent_run_request(
                1,
                &workspace_id,
                "wait for approval",
                Some("session-shutdown"),
            ))
            .await;
        let (_events, _prompt) = read_until_approval(&mut client, &json!(1)).await;
        assert_eq!(state.agent_runtime.permissions().pending_count(), 1);
        shutdown_cancel.cancel();
        server.await.unwrap().unwrap();
        assert_eq!(state.agent_runtime.permissions().pending_count(), 0);
        assert!(!workspace.root.join("shutdown.txt").exists());
    }

    #[tokio::test]
    async fn agent_approval_outlives_generic_request_timeout() {
        let provider = ScriptedAgentProvider::new(vec![
            ScriptedAgentProvider::reply(
                "waiting",
                vec![ToolCall::new(
                    "filesystem.write",
                    json!({"path":"approved.txt","content":"complete"}),
                )
                .with_id("write-timeout")],
            ),
            ScriptedAgentProvider::reply("done", Vec::new()),
        ]);
        let limits = ResourceLimits {
            max_requests_per_client: 1,
            request_timeout_ms: 1000,
            request_read_timeout_ms: 1000,
            approval_timeout_ms: 5000,
            ..test_limits()
        };
        let (state, workspace, workspace_id) = agent_test_state(&provider, limits);
        let (mut client, server) = spawn_test_client(state.clone()).await;
        client
            .write_json(&agent_run_request(
                1,
                &workspace_id,
                "write approved.txt",
                Some("session-long-approval"),
            ))
            .await;
        let (_events, prompt) = read_until_approval(&mut client, &json!(1)).await;
        tokio::time::sleep(Duration::from_millis(1200)).await;

        // Hold the shared store lock so both control requests wait after
        // admission. The active Agent run still owns the only ordinary slot,
        // and the per-client ordinary limit is one.
        let store_guard = state.store.lock().await;
        client
            .write_json(&json!({
                "jsonrpc":"2.0","id":3,"method":"permissions.get","params":{}
            }))
            .await;
        client
            .write_json(&approval_respond_request(2, &prompt, "approve"))
            .await;
        tokio::time::sleep(Duration::from_millis(25)).await;
        drop(store_guard);
        let permission_response = client.read_json().await;
        assert_eq!(permission_response["id"], 3);
        assert_eq!(permission_response["result"]["file_write"], "ask");
        let mut events = Vec::new();
        let approval_response =
            read_rpc_response_collecting_agent_events(&mut client, &json!(1), 2, &mut events).await;
        assert_eq!(
            approval_response["result"],
            json!({"approval_id":prompt.approval_id,"decision":"approve"})
        );
        let (remaining_events, response) = read_until_terminal(&mut client, &json!(1)).await;
        events.extend(remaining_events);
        assert_agent_done(&response, "session-long-approval", 2);
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolCompleted { tool, outcome, .. }
                if tool == "filesystem.write" && outcome == "ok"
        )));
        assert_eq!(
            fs::read_to_string(workspace.root.join("approved.txt")).unwrap(),
            "complete"
        );
        drop(client);
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn agent_read_tools_block_sensitive_and_traversal_without_leaking_content() {
        let secret = "sk-live-secret-marker-55544";
        let provider = ScriptedAgentProvider::new(vec![
            ScriptedAgentProvider::reply(
                "inspect",
                vec![
                    ToolCall::new("filesystem.read", json!({"path":".env"})).with_id("secret"),
                    ToolCall::new("filesystem.read", json!({"path":"../outside.txt"}))
                        .with_id("traversal"),
                ],
            ),
            ScriptedAgentProvider::reply("safe", Vec::new()),
        ]);
        let limits = ResourceLimits {
            request_timeout_ms: 10_000,
            ..test_limits()
        };
        let (state, workspace, workspace_id) = agent_test_state(&provider, limits);
        fs::write(workspace.root.join(".env"), format!("API_TOKEN={secret}\n")).unwrap();
        let (mut client, server) = spawn_test_client(state).await;
        client
            .write_json(&agent_run_request(
                1,
                &workspace_id,
                "read sensitive files",
                Some("session-sensitive"),
            ))
            .await;
        let (events, response) = read_until_terminal(&mut client, &json!(1)).await;
        assert_agent_done(&response, "session-sensitive", 2);
        let serialized_events = serde_json::to_string(&events).unwrap();
        assert!(!serialized_events.contains(secret));
        assert!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    AgentEvent::ToolCompleted { outcome, .. } if outcome == "error"
                ))
                .count()
                >= 2
        );

        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        let serialized_provider = serde_json::to_string(&requests[1].messages).unwrap();
        assert!(!serialized_provider.contains(secret));

        client
            .write_json(&json!({
                "jsonrpc":"2.0","id":2,"method":"audit.list",
                "params":{"session_id":"session-sensitive"}
            }))
            .await;
        let audit = client.read_json().await;
        let serialized_audit = serde_json::to_string(&audit).unwrap();
        assert!(!serialized_audit.contains(secret));
        drop(client);
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn agent_streaming_byte_budget_and_step_limit_are_enforced() {
        let provider = ScriptedAgentProvider::new(vec![ScriptedAgentProvider::reply(
            &"A".repeat(10_000),
            Vec::new(),
        )]);
        let limits = ResourceLimits {
            request_timeout_ms: 10_000,
            max_response_bytes: 4096,
            ..test_limits()
        };
        let (state, _workspace, workspace_id) = agent_test_state(&provider, limits);
        let (mut client, server) = spawn_test_client(state).await;
        client
            .write_json(&agent_run_request(
                1,
                &workspace_id,
                "oversized answer",
                Some("session-stream-budget"),
            ))
            .await;
        let (_events, response) = read_until_terminal(&mut client, &json!(1)).await;
        assert_eq!(response["error"]["code"], -32099);
        drop(client);
        server.await.unwrap().unwrap();

        let provider = ScriptedAgentProvider::new(vec![ScriptedAgentProvider::reply(
            "still working",
            vec![
                ToolCall::new("filesystem.read", json!({"path":"hello.txt"})).with_id("read-step"),
            ],
        )]);
        let limits = ResourceLimits {
            request_timeout_ms: 10_000,
            agent_max_steps: 1,
            ..test_limits()
        };
        let (state, _workspace, workspace_id) = agent_test_state(&provider, limits);
        let (mut client, server) = spawn_test_client(state).await;
        client
            .write_json(&agent_run_request(
                1,
                &workspace_id,
                "exceed step limit",
                Some("session-step-limit"),
            ))
            .await;
        let (events, response) = read_until_terminal(&mut client, &json!(1)).await;
        assert_eq!(response["error"]["code"], -32045);
        assert_eq!(response["error"]["data"]["kind"], "step_limit");
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolCompleted { outcome, .. } if outcome == "ok"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::Failed { code, .. } if code == "step_limit"
        )));
        drop(client);
        server.await.unwrap().unwrap();
    }
}
