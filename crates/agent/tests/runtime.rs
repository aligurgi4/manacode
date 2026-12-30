//! End-to-end runtime tests with a scripted provider and real workspace tools.

use async_trait::async_trait;
use manacode_agent::{
    AgentError, AgentEvent, AgentPersistence, AgentRunRequest, AgentRuntime, ApprovalDecision,
    CancellationToken, Dispatcher, PermissionManager, StorePersistence, UnlimitedGate,
};
use manacode_core::{
    ApprovalPolicy, AuditEventInput, LimitsHandle, PermissionPolicy, ResourceLimits,
};
use manacode_provider::{
    chat::{ChatMessage, ChatResponse, ToolCall, ToolDefinition},
    Provider, ProviderCapabilities, ProviderError, ProviderInfo,
};
use manacode_store::Store;
use manacode_tools::WorkspaceRegistry;
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    fs,
    path::{Path, PathBuf},
    process,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{
    sync::{mpsc, Mutex as AsyncMutex},
    task::JoinHandle,
};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

struct TempWorkspace {
    root: PathBuf,
}

impl TempWorkspace {
    fn new() -> Self {
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("manacode-agent-test-{}-{id}", process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create temp workspace");
        fs::write(root.join("hello.txt"), "hello world\n").expect("write hello.txt");
        Self { root }
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct MemoryPersistence {
    policy: Mutex<PermissionPolicy>,
    audits: Mutex<Vec<AuditEventInput>>,
    fail_audit: AtomicBool,
    fail_policy: AtomicBool,
}

impl MemoryPersistence {
    fn new(policy: PermissionPolicy) -> Self {
        Self {
            policy: Mutex::new(policy),
            audits: Mutex::new(Vec::new()),
            fail_audit: AtomicBool::new(false),
            fail_policy: AtomicBool::new(false),
        }
    }

    fn set_policy(&self, policy: PermissionPolicy) {
        *self.policy.lock().unwrap() = policy;
    }

    fn set_fail_audit(&self, fail: bool) {
        self.fail_audit.store(fail, Ordering::SeqCst);
    }

    fn set_fail_policy(&self, fail: bool) {
        self.fail_policy.store(fail, Ordering::SeqCst);
    }

    fn audits(&self) -> Vec<AuditEventInput> {
        self.audits.lock().unwrap().clone()
    }
}

#[async_trait]
impl AgentPersistence for MemoryPersistence {
    async fn load_permission_policy(&self) -> Result<PermissionPolicy, AgentError> {
        if self.fail_policy.load(Ordering::SeqCst) {
            return Err(AgentError::Persistence);
        }
        Ok(*self.policy.lock().unwrap())
    }

    async fn append_audit_event(&self, input: &AuditEventInput) -> Result<i64, AgentError> {
        if self.fail_audit.load(Ordering::SeqCst) {
            return Err(AgentError::Audit);
        }
        let mut audits = self.audits.lock().unwrap();
        audits.push(input.clone());
        Ok(audits.len() as i64)
    }
}

enum ScriptedResponse {
    Reply(ChatResponse),
    Error(ProviderError),
    Block,
}

#[derive(Clone)]
struct ProviderRequest {
    messages: Vec<ChatMessage>,
    tools: Vec<ToolDefinition>,
}

struct ScriptedProvider {
    script: Mutex<VecDeque<ScriptedResponse>>,
    requests: Mutex<Vec<ProviderRequest>>,
}

impl ScriptedProvider {
    fn new(script: Vec<ScriptedResponse>) -> Arc<Self> {
        Arc::new(Self {
            script: Mutex::new(script.into()),
            requests: Mutex::new(Vec::new()),
        })
    }

    fn reply(content: &str, tool_calls: Vec<ToolCall>) -> ScriptedResponse {
        ScriptedResponse::Reply(ChatResponse {
            content: content.to_owned(),
            tool_calls,
        })
    }

    fn requests(&self) -> Vec<ProviderRequest> {
        self.requests.lock().unwrap().clone()
    }
}

fn call(name: &str, arguments: Value, id: Option<&str>) -> ToolCall {
    let call = ToolCall::new(name, arguments);
    match id {
        Some(id) => call.with_id(id),
        None => call,
    }
}

#[async_trait]
impl Provider for ScriptedProvider {
    fn info(&self) -> ProviderInfo {
        ProviderInfo {
            id: "scripted".into(),
            name: "Scripted Test Provider".into(),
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
            .push(ProviderRequest { messages, tools });
        let next = self.script.lock().unwrap().pop_front();
        match next {
            Some(ScriptedResponse::Reply(response)) => Ok(response),
            Some(ScriptedResponse::Error(error)) => Err(error),
            Some(ScriptedResponse::Block) => std::future::pending().await,
            None => Err(ProviderError::InvalidRequest("no scripted response")),
        }
    }
}

struct Fixture {
    workspace: TempWorkspace,
    workspace_id: String,
    permissions: Arc<PermissionManager>,
    persistence: Arc<MemoryPersistence>,
    runtime: Arc<AgentRuntime>,
    provider: Arc<ScriptedProvider>,
}

impl Fixture {
    fn root(&self) -> &Path {
        &self.workspace.root
    }
}

fn make_fixture(
    provider: Arc<ScriptedProvider>,
    limits: ResourceLimits,
    policy: PermissionPolicy,
) -> Fixture {
    let limits = LimitsHandle::from_limits(limits).expect("valid test limits");
    let workspace = TempWorkspace::new();
    let registry = Arc::new(WorkspaceRegistry::with_shared_limits(limits.clone()));
    let info = registry
        .register(&workspace.root)
        .expect("register test workspace");
    let dispatcher = Arc::new(Dispatcher::new(registry, Arc::new(UnlimitedGate)));
    let persistence = Arc::new(MemoryPersistence::new(policy));
    let permissions = Arc::new(PermissionManager::new(
        Arc::clone(&persistence) as Arc<dyn AgentPersistence>
    ));
    let provider_dyn: Arc<dyn Provider> = Arc::clone(&provider) as Arc<dyn Provider>;
    let runtime = Arc::new(
        AgentRuntime::new(
            provider_dyn,
            Arc::clone(&permissions),
            dispatcher,
            limits.clone(),
            Arc::new(UnlimitedGate),
            Arc::new(UnlimitedGate),
        )
        .expect("create runtime"),
    );
    Fixture {
        workspace,
        workspace_id: info.id,
        permissions,
        persistence,
        runtime,
        provider,
    }
}

struct Running {
    handle: JoinHandle<Result<manacode_agent::AgentRunOutcome, AgentError>>,
    events: mpsc::Receiver<AgentEvent>,
}

fn start_run(fixture: &Fixture, request: AgentRunRequest, cancel: CancellationToken) -> Running {
    let (tx, events) = mpsc::channel(512);
    let runtime = Arc::clone(&fixture.runtime);
    let handle = tokio::spawn(async move { runtime.run(request, cancel, tx).await });
    Running { handle, events }
}

async fn next_event(events: &mut mpsc::Receiver<AgentEvent>) -> AgentEvent {
    tokio::time::timeout(Duration::from_secs(4), events.recv())
        .await
        .expect("timed out waiting for agent event")
        .expect("agent event stream closed")
}

async fn finish_run(
    running: Running,
) -> (
    Result<manacode_agent::AgentRunOutcome, AgentError>,
    Vec<AgentEvent>,
) {
    let Running { handle, mut events } = running;
    let collector = async move {
        let mut collected = Vec::new();
        while let Some(event) = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("timed out draining agent events")
        {
            collected.push(event);
        }
        collected
    };
    let (result, events) = tokio::join!(handle, collector);
    (result.expect("runtime task panicked"), events)
}

async fn run_to_completion(
    fixture: &Fixture,
    request: AgentRunRequest,
) -> (
    Result<manacode_agent::AgentRunOutcome, AgentError>,
    Vec<AgentEvent>,
) {
    finish_run(start_run(fixture, request, CancellationToken::new())).await
}

fn default_policy() -> PermissionPolicy {
    PermissionPolicy::default()
}

fn allow_all_policy() -> PermissionPolicy {
    PermissionPolicy {
        file_write: ApprovalPolicy::Allow,
        command: ApprovalPolicy::Allow,
    }
}

fn write_call(path: &str, content: &str, id: &str) -> ToolCall {
    call(
        "filesystem.write",
        json!({"path": path, "content": content}),
        Some(id),
    )
}

#[tokio::test]
async fn read_only_loop_preserves_tool_pairing_and_audits_without_approval() {
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::reply(
            "checking",
            vec![call(
                "filesystem.read",
                json!({"path": "hello.txt"}),
                Some("provider-call-1"),
            )],
        ),
        ScriptedProvider::reply("Done: hello world", Vec::new()),
    ]);
    let fixture = make_fixture(provider, ResourceLimits::default(), default_policy());
    let (result, events) = run_to_completion(
        &fixture,
        AgentRunRequest::new(&fixture.workspace_id, "read hello.txt", 7),
    )
    .await;
    let outcome = result.expect("read-only run succeeds");
    assert_eq!(outcome.final_text, "Done: hello world");
    assert_eq!(outcome.steps, 2);
    assert_eq!(outcome.state, manacode_agent::SessionState::Completed);

    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::SessionStarted { workspace_id, .. } if workspace_id == &fixture.workspace_id
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::ToolCompleted { tool, outcome, .. } if tool == "filesystem.read" && outcome == "ok"
    )));
    assert!(events
        .iter()
        .any(|event| matches!(event, AgentEvent::Completed { steps: 2, .. })));
    assert!(!events
        .iter()
        .any(|event| matches!(event, AgentEvent::ApprovalRequired { .. })));

    let requests = fixture.provider.requests();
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
            assert!(!tool.parameters.get("workspace_id").is_some());
        }
    }
    let second = &requests[1].messages;
    let assistant = second
        .iter()
        .find(|message| !message.tool_calls.is_empty())
        .expect("assistant tool call message retained");
    assert_eq!(
        assistant.tool_calls[0].id.as_deref(),
        Some("provider-call-1")
    );
    let tool_result = second
        .iter()
        .find(|message| message.role == manacode_provider::chat::ChatRole::Tool)
        .expect("tool result retained");
    assert_eq!(tool_result.tool_call_id.as_deref(), Some("provider-call-1"));
    assert_eq!(tool_result.tool_name.as_deref(), Some("filesystem.read"));
    assert!(tool_result.content.contains("hello world"));
    assert!(tool_result.content.contains("\"ok\":true"));

    let audits = fixture.persistence.audits();
    let actions: Vec<&str> = audits.iter().map(|audit| audit.action.as_str()).collect();
    assert!(actions.contains(&"tool.call"));
    assert!(actions.contains(&"tool.result"));
    assert!(!actions.contains(&"approval.request"));
}

#[tokio::test]
async fn oversized_tool_result_is_bounded_before_entering_context() {
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::reply(
            "reading",
            vec![call(
                "filesystem.read",
                json!({"path": "large.txt"}),
                Some("read-1"),
            )],
        ),
        ScriptedProvider::reply("done", Vec::new()),
    ]);
    let limits = ResourceLimits {
        agent_tool_result_bytes: 1024,
        ..ResourceLimits::default()
    };
    let fixture = make_fixture(provider, limits, default_policy());
    fs::write(fixture.root().join("large.txt"), "A".repeat(16 * 1024)).unwrap();
    let (result, _) = run_to_completion(
        &fixture,
        AgentRunRequest::new(&fixture.workspace_id, "read large", 1),
    )
    .await;
    assert!(result.is_ok());
    let requests = fixture.provider.requests();
    let tool_result = requests[1]
        .messages
        .iter()
        .find(|message| message.role == manacode_provider::chat::ChatRole::Tool)
        .expect("tool result message");
    assert!(tool_result.content.len() <= 1024);
    let parsed: Value = serde_json::from_str(&tool_result.content).unwrap();
    assert_eq!(parsed["truncated"], true);
    assert_eq!(parsed["ok"], true);
}

#[tokio::test]
async fn ask_policy_prompts_once_binds_exact_call_and_never_exposes_content() {
    let marker = "ordinary-body-marker-92831";
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::reply("writing", vec![write_call("new.txt", marker, "write-1")]),
        ScriptedProvider::reply("written", Vec::new()),
    ]);
    let fixture = make_fixture(provider, ResourceLimits::default(), default_policy());
    let mut running = start_run(
        &fixture,
        AgentRunRequest::new(&fixture.workspace_id, "create new.txt", 11),
        CancellationToken::new(),
    );
    let mut seen_events = Vec::new();
    let prompt = loop {
        let event = next_event(&mut running.events).await;
        let found = match &event {
            AgentEvent::ApprovalRequired { approval } => Some(approval.clone()),
            _ => None,
        };
        seen_events.push(event);
        if let Some(prompt) = found {
            break prompt;
        }
    };
    assert_eq!(prompt.tool, "filesystem.write");
    assert_eq!(prompt.category, manacode_agent::ToolCategory::FileWrite);
    assert_eq!(prompt.workspace_id, fixture.workspace_id);
    assert!(!prompt.unsandboxed_command);
    assert!(prompt.summary.contains("new.txt"));
    assert!(!prompt.summary.contains(marker));
    assert_eq!(prompt.details["path"], "new.txt");
    assert_eq!(prompt.details["content_bytes"], marker.len());
    assert!(prompt.details.get("content").is_none());
    assert_eq!(
        prompt.timeout_ms,
        u64::from(ResourceLimits::default().approval_timeout_ms)
    );
    assert!(!fixture.root().join("new.txt").exists());
    assert!(!seen_events
        .iter()
        .any(|event| matches!(event, AgentEvent::ToolStarted { .. })));
    let serialized = serde_json::to_string(&prompt).unwrap();
    assert!(!serialized.contains(marker));

    assert!(matches!(
        fixture.permissions.resolve_approval(
            12,
            &prompt.approval_id,
            &prompt.request_hash,
            ApprovalDecision::Approve,
        ),
        Err(AgentError::ApprovalOwner)
    ));
    assert!(matches!(
        fixture.permissions.resolve_approval(
            11,
            &prompt.approval_id,
            "forged-hash",
            ApprovalDecision::Approve,
        ),
        Err(AgentError::ApprovalMismatch)
    ));
    assert_eq!(fixture.permissions.pending_count(), 1);
    assert!(!fixture.root().join("new.txt").exists());
    assert_eq!(
        fixture
            .permissions
            .resolve_approval(
                11,
                &prompt.approval_id,
                &prompt.request_hash,
                ApprovalDecision::Approve,
            )
            .unwrap(),
        ApprovalDecision::Approve
    );
    assert!(matches!(
        fixture.permissions.resolve_approval(
            11,
            &prompt.approval_id,
            &prompt.request_hash,
            ApprovalDecision::Deny,
        ),
        Err(AgentError::ApprovalDuplicate)
    ));
    let (result, mut events) = finish_run(running).await;
    assert_eq!(result.unwrap().final_text, "written");
    seen_events.append(&mut events);
    assert_eq!(
        fs::read_to_string(fixture.root().join("new.txt")).unwrap(),
        marker
    );
    let resolved = seen_events.iter().find_map(|event| match event {
        AgentEvent::ApprovalResolved {
            approval_id,
            decision,
        } if approval_id == &prompt.approval_id => Some(decision.clone()),
        _ => None,
    });
    assert_eq!(resolved.as_deref(), Some("approved"));
    assert_eq!(fixture.permissions.pending_count(), 0);
    assert!(!fixture.permissions.has_session_grant(
        &prompt.session_id,
        &fixture.workspace_id,
        manacode_agent::ToolCategory::FileWrite
    ));

    let audits = fixture.persistence.audits();
    let actions: Vec<&str> = audits.iter().map(|audit| audit.action.as_str()).collect();
    let request_index = actions
        .iter()
        .position(|action| *action == "approval.request")
        .unwrap();
    let decision_index = actions
        .iter()
        .position(|action| *action == "approval.decision")
        .unwrap();
    let call_index = actions
        .iter()
        .position(|action| {
            *action == "tool.call"
                && audits[actions.iter().position(|a| *a == "tool.call").unwrap()]
                    .decision
                    .as_deref()
                    != Some("denied")
        })
        .unwrap_or_else(|| {
            actions
                .iter()
                .rposition(|action| *action == "tool.call")
                .unwrap()
        });
    let result_index = actions
        .iter()
        .position(|action| *action == "tool.result")
        .unwrap();
    assert!(request_index < decision_index);
    assert!(decision_index < call_index);
    assert!(call_index < result_index);
    assert!(audits
        .iter()
        .all(|audit| !format!("{audit:?}").contains(marker)));
    assert!(audits
        .iter()
        .all(|audit| !format!("{audit:?}").contains("hello world")));
}

#[tokio::test]
async fn denied_approval_never_executes_and_model_receives_denial() {
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::reply("writing", vec![write_call("denied.txt", "x", "w1")]),
        ScriptedProvider::reply("Could not write", Vec::new()),
    ]);
    let fixture = make_fixture(provider, ResourceLimits::default(), default_policy());
    let mut running = start_run(
        &fixture,
        AgentRunRequest::new(&fixture.workspace_id, "write", 4),
        CancellationToken::new(),
    );
    let prompt = loop {
        if let AgentEvent::ApprovalRequired { approval } = next_event(&mut running.events).await {
            break approval;
        }
    };
    fixture
        .permissions
        .resolve_approval(
            4,
            &prompt.approval_id,
            &prompt.request_hash,
            ApprovalDecision::Deny,
        )
        .unwrap();
    let (result, _) = finish_run(running).await;
    assert_eq!(result.unwrap().final_text, "Could not write");
    assert!(!fixture.root().join("denied.txt").exists());
    let requests = fixture.provider.requests();
    let tool_result = requests[1]
        .messages
        .iter()
        .find(|message| message.role == manacode_provider::chat::ChatRole::Tool)
        .unwrap();
    let parsed: Value = serde_json::from_str(&tool_result.content).unwrap();
    assert_eq!(parsed["ok"], false);
    assert_eq!(parsed["error"], "permission_denied");
    let audits = fixture.persistence.audits();
    assert!(audits
        .iter()
        .any(|audit| audit.action == "approval.decision"
            && audit.decision.as_deref() == Some("denied")));
    assert!(audits.iter().any(|audit| audit.action == "tool.call"
        && audit.decision.as_deref() == Some("denied_by_user")
        && audit.outcome.as_deref() == Some("denied")));
    assert!(!audits.iter().any(|audit| audit.action == "tool.result"));
}

#[tokio::test]
async fn allow_session_prompts_once_per_category_and_cleans_grants() {
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::reply("first", vec![write_call("a.txt", "a", "w1")]),
        ScriptedProvider::reply("second", vec![write_call("b.txt", "b", "w2")]),
        ScriptedProvider::reply("done", Vec::new()),
    ]);
    let policy = PermissionPolicy {
        file_write: ApprovalPolicy::AllowSession,
        command: ApprovalPolicy::Ask,
    };
    let fixture = make_fixture(provider, ResourceLimits::default(), policy);
    let mut running = start_run(
        &fixture,
        AgentRunRequest::new(&fixture.workspace_id, "write both", 9),
        CancellationToken::new(),
    );
    let mut prompts = 0;
    let mut events = Vec::new();
    loop {
        match next_event(&mut running.events).await {
            AgentEvent::ApprovalRequired { approval } => {
                prompts += 1;
                fixture
                    .permissions
                    .resolve_approval(
                        9,
                        &approval.approval_id,
                        &approval.request_hash,
                        ApprovalDecision::Approve,
                    )
                    .unwrap();
                events.push(AgentEvent::ApprovalRequired { approval });
            }
            event => {
                let terminal = matches!(event, AgentEvent::Completed { .. });
                events.push(event);
                if terminal {
                    break;
                }
            }
        }
    }
    let (result, _) = finish_run(running).await;
    assert_eq!(result.unwrap().steps, 3);
    assert_eq!(prompts, 1);
    assert_eq!(
        fs::read_to_string(fixture.root().join("a.txt")).unwrap(),
        "a"
    );
    assert_eq!(
        fs::read_to_string(fixture.root().join("b.txt")).unwrap(),
        "b"
    );
    let session_id = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::SessionStarted { session_id, .. } => Some(session_id.clone()),
            _ => None,
        })
        .unwrap();
    assert!(!fixture.permissions.has_session_grant(
        &session_id,
        &fixture.workspace_id,
        manacode_agent::ToolCategory::FileWrite
    ));
    let audits = fixture.persistence.audits();
    assert!(audits
        .iter()
        .any(|audit| audit.decision.as_deref() == Some("allowed_by_session_grant")));
}

#[tokio::test]
async fn allow_policy_writes_and_deny_policy_blocks_commands_without_execution() {
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::reply("write", vec![write_call("allowed.txt", "ok", "w1")]),
        ScriptedProvider::reply(
            "run",
            vec![call(
                "command.run",
                json!({"executable":"sh","args":["-c","echo bad > should-not-run.txt"]}),
                Some("c1"),
            )],
        ),
        ScriptedProvider::reply("done", Vec::new()),
    ]);
    let policy = PermissionPolicy {
        file_write: ApprovalPolicy::Allow,
        command: ApprovalPolicy::Deny,
    };
    let fixture = make_fixture(provider, ResourceLimits::default(), policy);
    let (result, events) = run_to_completion(
        &fixture,
        AgentRunRequest::new(&fixture.workspace_id, "do things", 2),
    )
    .await;
    assert_eq!(result.unwrap().final_text, "done");
    assert_eq!(
        fs::read_to_string(fixture.root().join("allowed.txt")).unwrap(),
        "ok"
    );
    assert!(!fixture.root().join("should-not-run.txt").exists());
    assert!(!events.iter().any(|event| matches!(
        event,
        AgentEvent::ToolStarted { tool, .. } if tool == "command.run"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::ToolDenied { reason, .. } if reason == "policy_denied"
    )));
    let audits = fixture.persistence.audits();
    assert!(audits
        .iter()
        .any(|audit| audit.tool.as_deref() == Some("command.run")
            && audit.decision.as_deref() == Some("denied_by_policy")));
}

#[tokio::test]
async fn invalid_tool_call_in_turn_prevents_all_execution() {
    for bad_second in [
        call(
            "permissions.set",
            json!({"file_write":"allow"}),
            Some("bad"),
        ),
        call(
            "filesystem.read",
            json!({"workspace_id":"other","path":"hello.txt"}),
            Some("bad"),
        ),
        call("filesystem.read", json!({"path":"hello.txt"}), Some("bad")),
    ] {
        let calls = match bad_second.arguments.get("path").and_then(Value::as_str) {
            Some("hello.txt") if bad_second.name == "filesystem.read" => {
                // Same valid call is only used to construct the injection case;
                // use an unknown field for the standalone invalid variant.
                let mut bad = bad_second.clone();
                bad.arguments["unexpected"] = json!(true);
                vec![write_call("must-not-exist.txt", "x", "w1"), bad]
            }
            _ => vec![write_call("must-not-exist.txt", "x", "w1"), bad_second],
        };
        let provider = ScriptedProvider::new(vec![ScriptedProvider::reply("attempt", calls)]);
        let fixture = make_fixture(provider, ResourceLimits::default(), allow_all_policy());
        let (result, events) = run_to_completion(
            &fixture,
            AgentRunRequest::new(&fixture.workspace_id, "bad turn", 1),
        )
        .await;
        assert!(matches!(result, Err(AgentError::InvalidToolCall(_))));
        assert!(!fixture.root().join("must-not-exist.txt").exists());
        assert!(!events
            .iter()
            .any(|event| matches!(event, AgentEvent::ToolStarted { .. })));
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::Failed { code, .. } if code == "invalid_tool_call"
        )));
        assert!(fixture
            .persistence
            .audits()
            .iter()
            .all(|audit| audit.action != "tool.call"));
        assert_eq!(fixture.provider.requests().len(), 1);
    }
}

#[tokio::test]
async fn session_conflict_and_cancellation_clean_up_active_session() {
    let provider = ScriptedProvider::new(vec![
        ScriptedResponse::Block,
        ScriptedProvider::reply("ok", Vec::new()),
    ]);
    let fixture = make_fixture(provider, ResourceLimits::default(), default_policy());
    let cancel = CancellationToken::new();
    let mut running = start_run(
        &fixture,
        AgentRunRequest::with_session_id("session-1", &fixture.workspace_id, "wait", 3),
        cancel.clone(),
    );
    loop {
        if let AgentEvent::SessionStarted { session_id, .. } = next_event(&mut running.events).await
        {
            assert_eq!(session_id, "session-1");
            break;
        }
    }
    let conflict = run_to_completion(
        &fixture,
        AgentRunRequest::with_session_id("session-1", &fixture.workspace_id, "dup", 3),
    )
    .await;
    assert!(matches!(conflict.0, Err(AgentError::SessionConflict)));
    cancel.cancel();
    let (result, events) = finish_run(running).await;
    assert!(matches!(result, Err(AgentError::Cancelled)));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::Cancelled { session_id } if session_id == "session-1"
    )));
    // The cancelled session is released; a new run with the same identifier
    // on the same runtime is accepted.
    let (reused, _) = run_to_completion(
        &fixture,
        AgentRunRequest::with_session_id("session-1", &fixture.workspace_id, "hello", 3),
    )
    .await;
    assert_eq!(reused.unwrap().final_text, "ok");
}

#[tokio::test]
async fn cancelled_command_keeps_structured_result_and_records_completion() {
    let provider = ScriptedProvider::new(vec![ScriptedProvider::reply(
        "run",
        vec![call(
            "command.run",
            json!({"executable":"sh","args":["-c","touch command-started; sleep 30"],"cwd":"."}),
            Some("command-cancel"),
        )],
    )]);
    let fixture = make_fixture(provider, ResourceLimits::default(), allow_all_policy());
    let cancel = CancellationToken::new();
    let running = start_run(
        &fixture,
        AgentRunRequest::new(&fixture.workspace_id, "run", 11),
        cancel.clone(),
    );
    let mut running = running;
    loop {
        if matches!(next_event(&mut running.events).await, AgentEvent::ToolStarted { tool, .. } if tool == "command.run")
        {
            break;
        }
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while !fixture.root().join("command-started").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("command should start before cancellation");
    cancel.cancel();
    let (result, events) = finish_run(running).await;
    assert!(matches!(result, Err(AgentError::Cancelled)));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::ToolCompleted { tool, outcome, .. }
            if tool == "command.run" && outcome == "cancelled"
    )));
    let audits = fixture.persistence.audits();
    assert!(audits.iter().any(|audit| {
        audit.action == "tool.result" && audit.outcome.as_deref() == Some("cancelled")
    }));
}

#[tokio::test]
async fn cancellation_during_filesystem_write_waits_for_actual_outcome() {
    let content = "write-completion-marker".repeat(32_000);
    let provider = ScriptedProvider::new(vec![ScriptedProvider::reply(
        "write",
        vec![write_call("in-flight.txt", &content, "write-in-flight")],
    )]);
    let fixture = make_fixture(provider, ResourceLimits::default(), allow_all_policy());
    let cancel = CancellationToken::new();
    let mut running = start_run(
        &fixture,
        AgentRunRequest::new(&fixture.workspace_id, "write", 12),
        cancel.clone(),
    );
    loop {
        if matches!(next_event(&mut running.events).await, AgentEvent::ToolStarted { tool, .. } if tool == "filesystem.write")
        {
            break;
        }
    }
    cancel.cancel();
    let (result, events) = finish_run(running).await;
    assert!(matches!(result, Err(AgentError::Cancelled)));
    assert_eq!(
        fs::read_to_string(fixture.root().join("in-flight.txt")).unwrap(),
        content
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::ToolCompleted { tool, outcome, .. }
            if tool == "filesystem.write" && outcome == "ok"
    )));
    assert!(fixture
        .persistence
        .audits()
        .iter()
        .any(|audit| { audit.action == "tool.result" && audit.outcome.as_deref() == Some("ok") }));
}

#[tokio::test]
async fn cancellation_while_awaiting_approval_cleans_pending_request() {
    let provider = ScriptedProvider::new(vec![ScriptedProvider::reply(
        "write",
        vec![write_call("cancelled.txt", "x", "w1")],
    )]);
    let fixture = make_fixture(provider, ResourceLimits::default(), default_policy());
    let cancel = CancellationToken::new();
    let mut running = start_run(
        &fixture,
        AgentRunRequest::new(&fixture.workspace_id, "write", 5),
        cancel.clone(),
    );
    let prompt = loop {
        if let AgentEvent::ApprovalRequired { approval } = next_event(&mut running.events).await {
            break approval;
        }
    };
    assert_eq!(fixture.permissions.pending_count(), 1);
    cancel.cancel();
    let (result, events) = finish_run(running).await;
    assert!(matches!(result, Err(AgentError::Cancelled)));
    assert!(events
        .iter()
        .any(|event| matches!(event, AgentEvent::Cancelled { .. })));
    assert_eq!(fixture.permissions.pending_count(), 0);
    assert!(matches!(
        fixture.permissions.resolve_approval(
            5,
            &prompt.approval_id,
            &prompt.request_hash,
            ApprovalDecision::Approve,
        ),
        Err(AgentError::ApprovalDuplicate) | Err(AgentError::ApprovalNotFound)
    ));
    assert!(!fixture.root().join("cancelled.txt").exists());
}

#[tokio::test]
async fn approval_expiry_denies_without_execution_and_model_continues() {
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::reply("write", vec![write_call("expired.txt", "x", "w1")]),
        ScriptedProvider::reply("finished after expiry", Vec::new()),
    ]);
    let limits = ResourceLimits {
        approval_timeout_ms: 1000,
        ..ResourceLimits::default()
    };
    let fixture = make_fixture(provider, limits, default_policy());
    let mut running = start_run(
        &fixture,
        AgentRunRequest::new(&fixture.workspace_id, "write", 6),
        CancellationToken::new(),
    );
    let mut events = Vec::new();
    loop {
        let event = next_event(&mut running.events).await;
        let done = matches!(event, AgentEvent::Completed { .. });
        events.push(event);
        if done {
            break;
        }
    }
    let (result, _) = finish_run(running).await;
    assert_eq!(result.unwrap().final_text, "finished after expiry");
    assert!(!fixture.root().join("expired.txt").exists());
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::ApprovalResolved { decision, .. } if decision == "expired"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::ToolDenied { reason, .. } if reason == "approval_expired"
    )));
    assert!(fixture
        .persistence
        .audits()
        .iter()
        .any(|audit| audit.action == "approval.decision"
            && audit.decision.as_deref() == Some("expired")));
}

#[tokio::test]
async fn audit_failure_is_fail_closed_before_permission_prompt_or_side_effect() {
    let provider = ScriptedProvider::new(vec![ScriptedProvider::reply(
        "write",
        vec![write_call("audit-blocked.txt", "x", "w1")],
    )]);
    let fixture = make_fixture(provider, ResourceLimits::default(), default_policy());
    fixture.persistence.set_fail_audit(true);
    let (result, events) = run_to_completion(
        &fixture,
        AgentRunRequest::new(&fixture.workspace_id, "write", 7),
    )
    .await;
    assert!(matches!(result, Err(AgentError::Audit)));
    assert!(!fixture.root().join("audit-blocked.txt").exists());
    assert!(!events
        .iter()
        .any(|event| matches!(event, AgentEvent::ApprovalRequired { .. })));
    assert!(!events
        .iter()
        .any(|event| matches!(event, AgentEvent::ToolStarted { .. })));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::Failed { code, .. } if code == "audit_failure"
    )));
    assert_eq!(fixture.permissions.pending_count(), 0);

    let provider = ScriptedProvider::new(vec![ScriptedProvider::reply(
        "write",
        vec![write_call("audit-blocked-2.txt", "x", "w1")],
    )]);
    let fixture = make_fixture(provider, ResourceLimits::default(), allow_all_policy());
    fixture.persistence.set_fail_audit(true);
    let (result, _) = run_to_completion(
        &fixture,
        AgentRunRequest::new(&fixture.workspace_id, "write", 7),
    )
    .await;
    assert!(matches!(result, Err(AgentError::Audit)));
    assert!(!fixture.root().join("audit-blocked-2.txt").exists());
}

#[tokio::test]
async fn policy_change_to_deny_while_waiting_approval_blocks_execution() {
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::reply("write", vec![write_call("raced.txt", "x", "w1")]),
        ScriptedProvider::reply("done", Vec::new()),
    ]);
    let fixture = make_fixture(provider, ResourceLimits::default(), default_policy());
    let mut running = start_run(
        &fixture,
        AgentRunRequest::new(&fixture.workspace_id, "write", 8),
        CancellationToken::new(),
    );
    let prompt = loop {
        if let AgentEvent::ApprovalRequired { approval } = next_event(&mut running.events).await {
            break approval;
        }
    };
    fixture.persistence.set_policy(PermissionPolicy {
        file_write: ApprovalPolicy::Deny,
        command: ApprovalPolicy::Ask,
    });
    fixture
        .permissions
        .resolve_approval(
            8,
            &prompt.approval_id,
            &prompt.request_hash,
            ApprovalDecision::Approve,
        )
        .unwrap();
    let (result, events) = finish_run(running).await;
    assert_eq!(result.unwrap().final_text, "done");
    assert!(!fixture.root().join("raced.txt").exists());
    assert!(events.iter().any(
        |event| matches!(event, AgentEvent::ToolDenied { reason, .. } if reason == "policy_denied")
    ));
}

#[tokio::test]
async fn step_tool_call_and_context_limits_are_enforced_before_side_effects() {
    let provider = ScriptedProvider::new(vec![ScriptedProvider::reply(
        "read",
        vec![call(
            "filesystem.read",
            json!({"path": "hello.txt"}),
            Some("r1"),
        )],
    )]);
    let limits = ResourceLimits {
        agent_max_steps: 1,
        ..ResourceLimits::default()
    };
    let fixture = make_fixture(provider, limits, default_policy());
    let (result, events) = run_to_completion(
        &fixture,
        AgentRunRequest::new(&fixture.workspace_id, "read", 1),
    )
    .await;
    assert!(matches!(result, Err(AgentError::StepLimit)));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::Failed { code, .. } if code == "step_limit"
    )));

    let provider = ScriptedProvider::new(vec![ScriptedProvider::reply(
        "too many",
        vec![
            write_call("turn-limit.txt", "x", "w1"),
            write_call("turn-limit-2.txt", "x", "w2"),
        ],
    )]);
    let limits = ResourceLimits {
        max_tool_calls_per_turn: 1,
        ..ResourceLimits::default()
    };
    let fixture = make_fixture(provider, limits, allow_all_policy());
    let (result, events) = run_to_completion(
        &fixture,
        AgentRunRequest::new(&fixture.workspace_id, "write", 1),
    )
    .await;
    assert!(matches!(result, Err(AgentError::ToolCallLimit)));
    assert!(!fixture.root().join("turn-limit.txt").exists());
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::Failed { code, .. } if code == "tool_call_limit"
    )));

    let provider = ScriptedProvider::new(vec![ScriptedProvider::reply(
        "write",
        vec![write_call("context-limit.txt", "x", "w1")],
    )]);
    let limits = ResourceLimits {
        agent_context_messages: 2,
        ..ResourceLimits::default()
    };
    let fixture = make_fixture(provider, limits, allow_all_policy());
    let (result, events) = run_to_completion(
        &fixture,
        AgentRunRequest::new(&fixture.workspace_id, "write", 1),
    )
    .await;
    assert!(matches!(result, Err(AgentError::ContextLimit(_))));
    assert!(!fixture.root().join("context-limit.txt").exists());
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::Failed { code, .. } if code == "context_limit"
    )));
}

#[tokio::test]
async fn duration_limit_and_slow_approval_cancellation_are_bounded() {
    let provider = ScriptedProvider::new(vec![ScriptedResponse::Block]);
    let limits = ResourceLimits {
        agent_max_duration_ms: 1000,
        ..ResourceLimits::default()
    };
    let fixture = make_fixture(provider, limits, default_policy());
    let started = std::time::Instant::now();
    let (result, events) = run_to_completion(
        &fixture,
        AgentRunRequest::new(&fixture.workspace_id, "block", 1),
    )
    .await;
    assert!(matches!(result, Err(AgentError::DurationLimit)));
    assert!(started.elapsed() >= Duration::from_millis(800));
    assert!(started.elapsed() < Duration::from_secs(4));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::Failed { code, .. } if code == "duration_limit"
    )));
}

#[tokio::test]
async fn command_approval_has_unsandboxed_warning_and_denial_never_executes() {
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::reply(
            "run",
            vec![call(
                "command.run",
                json!({"executable":"sh","args":["-c","echo bad > command-denied.txt"],"cwd":"."}),
                Some("c1"),
            )],
        ),
        ScriptedProvider::reply("done", Vec::new()),
    ]);
    let fixture = make_fixture(provider, ResourceLimits::default(), default_policy());
    let mut running = start_run(
        &fixture,
        AgentRunRequest::new(&fixture.workspace_id, "run command", 22),
        CancellationToken::new(),
    );
    let prompt = loop {
        if let AgentEvent::ApprovalRequired { approval } = next_event(&mut running.events).await {
            break approval;
        }
    };
    assert_eq!(prompt.tool, "command.run");
    assert!(prompt.unsandboxed_command);
    assert!(prompt.summary.to_ascii_lowercase().contains("unsandboxed"));
    assert_eq!(prompt.summary, prompt.summary.replace('\0', ""));
    assert_eq!(prompt.details["executable"], "sh");
    assert_eq!(
        prompt.details["args"],
        json!(["-c", "echo bad > command-denied.txt"])
    );
    assert_eq!(prompt.details["cwd"], ".");
    assert_eq!(prompt.details["sandboxed"], false);
    fixture
        .permissions
        .resolve_approval(
            22,
            &prompt.approval_id,
            &prompt.request_hash,
            ApprovalDecision::Deny,
        )
        .unwrap();
    let (result, _) = finish_run(running).await;
    assert!(result.is_ok());
    assert!(!fixture.root().join("command-denied.txt").exists());
}

#[tokio::test]
async fn allowed_command_runs_in_workspace_and_cancellation_kills_process_group() {
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::reply(
            "run",
            vec![call(
                "command.run",
                json!({"executable":"sh","args":["-c","echo ok > out.txt"]}),
                Some("c1"),
            )],
        ),
        ScriptedProvider::reply("done", Vec::new()),
    ]);
    let fixture = make_fixture(provider, ResourceLimits::default(), allow_all_policy());
    let (result, _) = run_to_completion(
        &fixture,
        AgentRunRequest::new(&fixture.workspace_id, "run", 1),
    )
    .await;
    assert_eq!(result.unwrap().final_text, "done");
    assert_eq!(
        fs::read_to_string(fixture.root().join("out.txt")).unwrap(),
        "ok\n"
    );

    let provider = ScriptedProvider::new(vec![ScriptedProvider::reply(
        "sleep",
        vec![call(
            "command.run",
            json!({"executable":"sh","args":["-c","echo $$ > pid.txt; sleep 30"]}),
            Some("c1"),
        )],
    )]);
    let fixture = make_fixture(provider, ResourceLimits::default(), allow_all_policy());
    let cancel = CancellationToken::new();
    let mut running = start_run(
        &fixture,
        AgentRunRequest::new(&fixture.workspace_id, "sleep", 1),
        cancel.clone(),
    );
    loop {
        if let AgentEvent::ToolStarted { tool, .. } = next_event(&mut running.events).await {
            assert_eq!(tool, "command.run");
            break;
        }
    }
    let pid_path = fixture.root().join("pid.txt");
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while !pid_path.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "command never started"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let pid: u32 = fs::read_to_string(&pid_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    cancel.cancel();
    let (result, events) = finish_run(running).await;
    assert!(matches!(result, Err(AgentError::Cancelled)));
    assert!(events
        .iter()
        .any(|event| matches!(event, AgentEvent::Cancelled { .. })));
    let proc_path = PathBuf::from(format!("/proc/{pid}"));
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while proc_path.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "cancelled command process {pid} still running"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn sensitive_files_and_traversal_are_blocked_after_authorization() {
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::reply(
            "write",
            vec![
                write_call(".env", "SECRET_VALUE=abc", "w1"),
                write_call("../escape.txt", "escape", "w2"),
            ],
        ),
        ScriptedProvider::reply("blocked", Vec::new()),
    ]);
    let fixture = make_fixture(provider, ResourceLimits::default(), allow_all_policy());
    let (result, events) = run_to_completion(
        &fixture,
        AgentRunRequest::new(&fixture.workspace_id, "try", 1),
    )
    .await;
    assert_eq!(result.unwrap().final_text, "blocked");
    assert!(!fixture.root().join(".env").exists());
    assert!(!fixture.root().parent().unwrap().join("escape.txt").exists());
    let completed: Vec<&AgentEvent> = events
        .iter()
        .filter(|event| matches!(event, AgentEvent::ToolCompleted { .. }))
        .collect();
    assert_eq!(completed.len(), 2);
    assert!(completed.iter().all(
        |event| matches!(event, AgentEvent::ToolCompleted { outcome, .. } if outcome == "error")
    ));
    let requests = fixture.provider.requests();
    let tool_results: Vec<&ChatMessage> = requests[1]
        .messages
        .iter()
        .filter(|message| message.role == manacode_provider::chat::ChatRole::Tool)
        .collect();
    assert_eq!(tool_results.len(), 2);
    assert!(tool_results[0]
        .content
        .contains("\"sensitive_file_access_blocked\""));
    assert!(tool_results[1].content.contains("\"invalid_path\""));
    assert!(!tool_results[0].content.contains("SECRET_VALUE"));
    let audits = fixture.persistence.audits();
    assert!(audits
        .iter()
        .all(|audit| !format!("{audit:?}").contains("SECRET_VALUE")));
}

#[tokio::test]
async fn store_persistence_persists_policy_and_audit_records() {
    let store = Arc::new(AsyncMutex::new(Store::open(":memory:").unwrap()));
    let policy = PermissionPolicy {
        file_write: ApprovalPolicy::Allow,
        command: ApprovalPolicy::Ask,
    };
    {
        let mut guard = store.lock().await;
        guard.save_permission_policy(&policy).unwrap();
    }
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::reply(
            "write",
            vec![write_call("stored.txt", "stored-marker", "w1")],
        ),
        ScriptedProvider::reply("done", Vec::new()),
    ]);
    let limits = LimitsHandle::from_limits(ResourceLimits::default()).unwrap();
    let workspace = TempWorkspace::new();
    let registry = Arc::new(WorkspaceRegistry::with_shared_limits(limits.clone()));
    let info = registry.register(&workspace.root).unwrap();
    let dispatcher = Arc::new(Dispatcher::new(registry, Arc::new(UnlimitedGate)));
    let permission_manager = Arc::new(PermissionManager::new(Arc::new(StorePersistence::new(
        Arc::clone(&store),
    ))));
    let provider_dyn: Arc<dyn Provider> = Arc::clone(&provider) as Arc<dyn Provider>;
    let runtime = AgentRuntime::new(
        provider_dyn,
        permission_manager,
        dispatcher,
        limits,
        Arc::new(UnlimitedGate),
        Arc::new(UnlimitedGate),
    )
    .unwrap();
    let (tx, mut events) = mpsc::channel(64);
    let outcome = runtime
        .run(
            AgentRunRequest::new(&info.id, "write", 1),
            CancellationToken::new(),
            tx,
        )
        .await
        .unwrap();
    assert_eq!(outcome.final_text, "done");
    while let Ok(Some(event)) =
        tokio::time::timeout(Duration::from_millis(200), events.recv()).await
    {
        let _ = event;
    }
    assert_eq!(
        fs::read_to_string(workspace.root.join("stored.txt")).unwrap(),
        "stored-marker"
    );
    let guard = store.lock().await;
    let stored = guard.load_permission_policy().unwrap();
    assert_eq!(stored, policy);
    let events = guard
        .list_audit_events(None, Some(&outcome.session_id), 100)
        .unwrap();
    assert!(events.iter().any(|event| event.action == "tool.call"));
    assert!(events.iter().any(|event| event.action == "tool.result"));
    assert!(events.iter().all(|event| event
        .detail
        .as_deref()
        .is_none_or(|detail| !detail.contains("stored-marker"))));
}

#[tokio::test]
async fn provider_failure_and_persistence_failure_are_structured() {
    let provider = ScriptedProvider::new(vec![ScriptedResponse::Error(ProviderError::Unavailable)]);
    let fixture = make_fixture(provider, ResourceLimits::default(), default_policy());
    let (result, events) = run_to_completion(
        &fixture,
        AgentRunRequest::new(&fixture.workspace_id, "hi", 1),
    )
    .await;
    assert!(matches!(
        result,
        Err(AgentError::Provider(ProviderError::Unavailable))
    ));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::Failed { code, message, .. }
            if code == "provider_unavailable" && message == "Provider is unavailable"
    )));

    let provider = ScriptedProvider::new(vec![ScriptedProvider::reply(
        "write",
        vec![write_call("policy-fail.txt", "x", "w1")],
    )]);
    let fixture = make_fixture(provider, ResourceLimits::default(), default_policy());
    fixture.persistence.set_fail_policy(true);
    let (result, _) = run_to_completion(
        &fixture,
        AgentRunRequest::new(&fixture.workspace_id, "write", 1),
    )
    .await;
    assert!(matches!(result, Err(AgentError::Persistence)));
    assert!(!fixture.root().join("policy-fail.txt").exists());
}
