//! Permission policy loading, one-time approval registry, and session grants.

use async_trait::async_trait;
use manacode_core::{AuditEventInput, PermissionPolicy};
use manacode_store::Store;
use std::{
    collections::{HashMap, HashSet},
    hash::{BuildHasher, Hash, Hasher},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, PoisonError,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{oneshot, Mutex as AsyncMutex};

use crate::{catalog::ToolCategory, error::AgentError};

/// Persistence operations required by the agent runtime.
#[async_trait]
pub trait AgentPersistence: Send + Sync {
    /// Loads the current permission policy from durable storage.
    async fn load_permission_policy(&self) -> Result<PermissionPolicy, AgentError>;

    /// Appends one validated audit event.
    async fn append_audit_event(&self, input: &AuditEventInput) -> Result<i64, AgentError>;
}

/// SQLite-backed persistence shared with the daemon.
pub struct StorePersistence {
    store: Arc<AsyncMutex<Store>>,
}

impl StorePersistence {
    /// Creates persistence backed by the daemon's shared store.
    #[must_use]
    pub fn new(store: Arc<AsyncMutex<Store>>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl AgentPersistence for StorePersistence {
    async fn load_permission_policy(&self) -> Result<PermissionPolicy, AgentError> {
        let store = self.store.lock().await;
        store
            .load_permission_policy()
            .map_err(|_| AgentError::Persistence)
    }

    async fn append_audit_event(&self, input: &AuditEventInput) -> Result<i64, AgentError> {
        let mut store = self.store.lock().await;
        store
            .append_audit_event(input)
            .map_err(|_| AgentError::Audit)
    }
}

/// Local decision submitted for one pending approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalDecision {
    /// Approve exactly the frozen validated tool call.
    Approve,
    /// Deny the tool call.
    Deny,
}

impl ApprovalDecision {
    /// Parses a protocol decision string.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "approve" => Some(Self::Approve),
            "deny" => Some(Self::Deny),
            _ => None,
        }
    }

    /// Returns the wire decision name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Deny => "deny",
        }
    }
}

/// Registration data for one single-use pending approval.
#[derive(Debug, Clone)]
pub struct ApprovalRegistration {
    /// Random single-use identifier.
    pub approval_id: String,
    /// Session requesting approval.
    pub session_id: String,
    /// Local connection that owns the run.
    pub owner_id: u64,
    /// Server-owned workspace identifier.
    pub workspace_id: String,
    /// Permission category.
    pub category: ToolCategory,
    /// Requested tool name.
    pub tool: String,
    /// Internal call identifier.
    pub call_id: String,
    /// Frozen validated request binding hash.
    pub request_hash: String,
    /// Maximum time to wait for a decision.
    pub timeout: Duration,
}

#[derive(Debug)]
struct PendingApproval {
    session_id: String,
    owner_id: u64,
    request_hash: String,
    expires_at: Instant,
    sender: oneshot::Sender<ApprovalDecision>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SessionGrant {
    session_id: String,
    workspace_id: String,
    category: ToolCategory,
}

#[derive(Debug, Default)]
struct PermissionState {
    pending: HashMap<String, PendingApproval>,
    completed: HashMap<String, Instant>,
    grants: HashSet<SessionGrant>,
}

/// Owns policy reads, single-use approvals, in-memory session grants, and the
/// audit fail-closed boundary.
pub struct PermissionManager {
    persistence: Arc<dyn AgentPersistence>,
    state: Mutex<PermissionState>,
    counter: AtomicU64,
}

impl PermissionManager {
    /// Creates a permission manager over the supplied persistence provider.
    #[must_use]
    pub fn new(persistence: Arc<dyn AgentPersistence>) -> Self {
        Self {
            persistence,
            state: Mutex::new(PermissionState::default()),
            counter: AtomicU64::new(0),
        }
    }

    /// Loads a fresh permission policy snapshot from persistence.
    pub async fn load_policy(&self) -> Result<PermissionPolicy, AgentError> {
        self.persistence
            .load_permission_policy()
            .await
            .map_err(|_| AgentError::Persistence)
    }

    /// Appends one audit event, mapping every failure to a fail-closed
    /// [`AgentError::Audit`].
    pub async fn audit(&self, input: AuditEventInput) -> Result<i64, AgentError> {
        self.persistence
            .append_audit_event(&input)
            .await
            .map_err(|_| AgentError::Audit)
    }

    /// Generates an unguessable single-use approval identifier.
    #[must_use]
    pub fn generate_approval_id(&self) -> String {
        let sequence = self.counter.fetch_add(1, Ordering::Relaxed);
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let mut first = std::collections::hash_map::RandomState::new().build_hasher();
        std::process::id().hash(&mut first);
        sequence.hash(&mut first);
        timestamp.hash(&mut first);
        let mut second = std::collections::hash_map::RandomState::new().build_hasher();
        timestamp.hash(&mut second);
        sequence.hash(&mut second);
        std::process::id().hash(&mut second);
        format!(
            "approval-{sequence:x}-{:016x}{:016x}",
            first.finish(),
            second.finish()
        )
    }

    /// Registers a pending approval and returns its decision receiver.
    pub fn register_approval(
        &self,
        registration: ApprovalRegistration,
    ) -> Result<oneshot::Receiver<ApprovalDecision>, AgentError> {
        let (sender, receiver) = oneshot::channel();
        let now = Instant::now();
        let expires_at = now
            .checked_add(registration.timeout)
            .ok_or(AgentError::InvalidRequest("approval timeout is invalid"))?;
        let mut state = self.lock_state();
        prune_completed(&mut state, now);
        if state.pending.contains_key(&registration.approval_id)
            || state.completed.contains_key(&registration.approval_id)
        {
            return Err(AgentError::Internal("duplicate approval identifier"));
        }
        state.pending.insert(
            registration.approval_id,
            PendingApproval {
                session_id: registration.session_id,
                owner_id: registration.owner_id,
                request_hash: registration.request_hash,
                expires_at,
                sender,
            },
        );
        Ok(receiver)
    }

    /// Resolves a pending approval after checking connection ownership, exact
    /// request binding, expiry, and single-use semantics.
    pub fn resolve_approval(
        &self,
        owner_id: u64,
        approval_id: &str,
        request_hash: &str,
        decision: ApprovalDecision,
    ) -> Result<ApprovalDecision, AgentError> {
        let mut state = self.lock_state();
        let now = Instant::now();
        prune_completed(&mut state, now);
        let Some(pending) = state.pending.get(approval_id) else {
            if state.completed.contains_key(approval_id) {
                return Err(AgentError::ApprovalDuplicate);
            }
            return Err(AgentError::ApprovalNotFound);
        };
        if pending.owner_id != owner_id {
            return Err(AgentError::ApprovalOwner);
        }
        if pending.request_hash != request_hash {
            return Err(AgentError::ApprovalMismatch);
        }
        let expired = now >= pending.expires_at;
        let pending = state
            .pending
            .remove(approval_id)
            .ok_or(AgentError::Internal("pending approval disappeared"))?;
        state.completed.insert(approval_id.to_owned(), now);
        if expired {
            drop(pending.sender);
            return Err(AgentError::ApprovalExpired);
        }
        pending
            .sender
            .send(decision)
            .map_err(|_| AgentError::ApprovalUnavailable)?;
        Ok(decision)
    }

    /// Removes and invalidates a pending approval (timeout, cancellation, or
    /// client disconnect).
    pub fn cancel_pending(&self, approval_id: &str) -> bool {
        let mut state = self.lock_state();
        let now = Instant::now();
        prune_completed(&mut state, now);
        if state.pending.remove(approval_id).is_some() {
            state.completed.insert(approval_id.to_owned(), now);
            true
        } else {
            false
        }
    }

    /// Removes all pending approvals and session grants for one session.
    ///
    /// Removed approval identifiers are retained as completed so late
    /// responses cannot resolve them as if they were still pending.
    pub fn cleanup_session(&self, session_id: &str) {
        let mut state = self.lock_state();
        let now = Instant::now();
        let removed: Vec<String> = state
            .pending
            .iter()
            .filter(|(_, pending)| pending.session_id == session_id)
            .map(|(approval_id, _)| approval_id.clone())
            .collect();
        for approval_id in removed {
            state.pending.remove(&approval_id);
            state.completed.insert(approval_id, now);
        }
        state.grants.retain(|grant| grant.session_id != session_id);
    }

    /// Returns whether a session-scoped grant exists for the exact session,
    /// workspace, and permission category.
    #[must_use]
    pub fn has_session_grant(
        &self,
        session_id: &str,
        workspace_id: &str,
        category: ToolCategory,
    ) -> bool {
        if category == ToolCategory::ReadOnly {
            return false;
        }
        let state = self.lock_state();
        state.grants.contains(&SessionGrant {
            session_id: session_id.to_owned(),
            workspace_id: workspace_id.to_owned(),
            category,
        })
    }

    /// Adds an in-memory session-scoped grant after explicit approval.
    pub fn add_session_grant(&self, session_id: &str, workspace_id: &str, category: ToolCategory) {
        if category == ToolCategory::ReadOnly {
            return;
        }
        let mut state = self.lock_state();
        state.grants.insert(SessionGrant {
            session_id: session_id.to_owned(),
            workspace_id: workspace_id.to_owned(),
            category,
        });
    }

    /// Returns the number of pending approvals (primarily for tests).
    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.lock_state().pending.len()
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, PermissionState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn prune_completed(state: &mut PermissionState, now: Instant) {
    let cutoff = Duration::from_secs(600);
    state
        .completed
        .retain(|_, completed_at| now.saturating_duration_since(*completed_at) <= cutoff);
    if state.completed.len() > 1024 {
        state.completed.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::{AgentPersistence, ApprovalDecision, ApprovalRegistration, PermissionManager};
    use crate::{catalog::ToolCategory, error::AgentError};
    use async_trait::async_trait;
    use manacode_core::{ApprovalPolicy, AuditEventInput, PermissionPolicy};
    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };

    #[derive(Default)]
    struct MemoryPersistence {
        policy: Mutex<PermissionPolicy>,
        audit: Mutex<Vec<AuditEventInput>>,
        fail_audit: Mutex<bool>,
    }

    #[async_trait]
    impl AgentPersistence for MemoryPersistence {
        async fn load_permission_policy(&self) -> Result<PermissionPolicy, AgentError> {
            Ok(*self.policy.lock().unwrap())
        }

        async fn append_audit_event(&self, input: &AuditEventInput) -> Result<i64, AgentError> {
            if *self.fail_audit.lock().unwrap() {
                return Err(AgentError::Audit);
            }
            let mut audit = self.audit.lock().unwrap();
            audit.push(input.clone());
            Ok(audit.len() as i64)
        }
    }

    fn manager() -> (Arc<MemoryPersistence>, PermissionManager) {
        let persistence = Arc::new(MemoryPersistence::default());
        (
            Arc::clone(&persistence),
            PermissionManager::new(persistence),
        )
    }

    fn registration(approval_id: &str, owner_id: u64) -> ApprovalRegistration {
        ApprovalRegistration {
            approval_id: approval_id.into(),
            session_id: "session-1".into(),
            owner_id,
            workspace_id: "workspace-1".into(),
            category: ToolCategory::FileWrite,
            tool: "filesystem.write".into(),
            call_id: "call-1-0".into(),
            request_hash: "hash-1".into(),
            timeout: Duration::from_secs(5),
        }
    }

    #[tokio::test]
    async fn approvals_are_single_use_owner_bound_and_hash_bound() {
        let permissions = PermissionManager::new(Arc::new(MemoryPersistence::default()));
        let mut receiver = permissions
            .register_approval(registration("a1", 7))
            .unwrap();
        assert!(matches!(
            permissions.resolve_approval(8, "a1", "hash-1", ApprovalDecision::Approve),
            Err(AgentError::ApprovalOwner)
        ));
        assert!(matches!(
            permissions.resolve_approval(7, "a1", "wrong", ApprovalDecision::Approve),
            Err(AgentError::ApprovalMismatch)
        ));
        assert_eq!(permissions.pending_count(), 1);
        assert_eq!(
            permissions
                .resolve_approval(7, "a1", "hash-1", ApprovalDecision::Approve)
                .unwrap(),
            ApprovalDecision::Approve
        );
        assert_eq!(receiver.try_recv(), Ok(ApprovalDecision::Approve));
        assert!(matches!(
            permissions.resolve_approval(7, "a1", "hash-1", ApprovalDecision::Deny),
            Err(AgentError::ApprovalDuplicate)
        ));
        assert!(matches!(
            permissions.resolve_approval(7, "missing", "hash-1", ApprovalDecision::Deny),
            Err(AgentError::ApprovalNotFound)
        ));
    }

    #[tokio::test]
    async fn expired_and_cancelled_approvals_cannot_be_accepted() {
        let permissions = PermissionManager::new(Arc::new(MemoryPersistence::default()));
        let mut expired = registration("expired", 1);
        expired.timeout = Duration::from_millis(1);
        let receiver = permissions.register_approval(expired).unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(matches!(
            permissions.resolve_approval(1, "expired", "hash-1", ApprovalDecision::Approve),
            Err(AgentError::ApprovalExpired)
        ));
        assert!(receiver.await.is_err());

        let _receiver = permissions
            .register_approval(registration("cancelled", 1))
            .unwrap();
        assert!(permissions.cancel_pending("cancelled"));
        assert!(!permissions.cancel_pending("cancelled"));
        assert!(matches!(
            permissions.resolve_approval(1, "cancelled", "hash-1", ApprovalDecision::Approve),
            Err(AgentError::ApprovalDuplicate)
        ));
    }

    #[tokio::test]
    async fn session_grants_are_scoped_and_cleaned_per_session() {
        let persistence = Arc::new(MemoryPersistence::default());
        let permissions = PermissionManager::new(persistence);
        assert!(!permissions.has_session_grant("s1", "w1", ToolCategory::FileWrite));
        permissions.add_session_grant("s1", "w1", ToolCategory::FileWrite);
        assert!(permissions.has_session_grant("s1", "w1", ToolCategory::FileWrite));
        assert!(!permissions.has_session_grant("s1", "w2", ToolCategory::FileWrite));
        assert!(!permissions.has_session_grant("s1", "w1", ToolCategory::Command));
        assert!(!permissions.has_session_grant("s2", "w1", ToolCategory::FileWrite));
        permissions.add_session_grant("s1", "w1", ToolCategory::ReadOnly);
        assert!(!permissions.has_session_grant("s1", "w1", ToolCategory::ReadOnly));
        permissions.cleanup_session("s1");
        assert!(!permissions.has_session_grant("s1", "w1", ToolCategory::FileWrite));
    }

    #[tokio::test]
    async fn audit_failure_is_fail_closed_and_policy_is_fresh() {
        let (persistence, permissions) = manager();
        *persistence.fail_audit.lock().unwrap() = true;
        assert!(matches!(
            permissions
                .audit(AuditEventInput {
                    session_id: Some("s".into()),
                    workspace_id: Some("w".into()),
                    actor: "model".into(),
                    action: "tool.call".into(),
                    tool: None,
                    decision: None,
                    outcome: None,
                    detail: None,
                    duration_ms: None,
                })
                .await,
            Err(AgentError::Audit)
        ));
        *persistence.policy.lock().unwrap() = PermissionPolicy {
            file_write: ApprovalPolicy::Deny,
            command: ApprovalPolicy::Ask,
        };
        let loaded = permissions.load_policy().await.unwrap();
        assert_eq!(loaded.file_write, ApprovalPolicy::Deny);
    }
}
