//! Core types and error definitions shared by MANACODE components.
//!
//! This crate intentionally contains no IPC, storage, provider, or agent
//! implementation. It provides the small set of common building blocks that
//! later phases can depend on.

use serde::{Deserialize, Serialize};
use std::sync::{Arc, RwLock};
use thiserror::Error;

/// The version of the `manacode-core` crate.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// A serializable description of a MANACODE component build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildInfo {
    /// Component name, for example `manacode-core` or `manacoded`.
    pub name: String,
    /// Semantic version of the component.
    pub version: String,
}

/// A persisted user setting.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Setting {
    /// Validated setting key.
    pub key: String,
    /// JSON value associated with the key.
    pub value: serde_json::Value,
}

/// Validated daemon-wide resource limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceLimits {
    /// Maximum accepted Unix socket clients (1..=64).
    pub max_connections: u16,
    /// Maximum concurrent provider/chat calls (1..=16).
    pub active_streams: u8,
    /// Concurrent ordinary request workers (1..=16).
    pub ordinary_workers: u8,
    /// Waiting ordinary requests (0..=64).
    pub ordinary_queue: u16,
    /// Outbound messages retained per connection (1..=64).
    pub outbound_queue_per_connection: u8,
    /// Maximum inbound JSON line size in bytes (4096..=1048576).
    pub max_request_bytes: u32,
    /// Maximum in-flight requests accepted from one client (1..=32).
    pub max_requests_per_client: u8,
    /// Maximum response bytes written for one request (4096..=4194304).
    pub max_response_bytes: u32,
    /// Maximum time allowed to execute one request, in milliseconds (1000..=240000).
    pub request_timeout_ms: u32,
    /// Maximum time allowed to read a request line, in milliseconds (1000..=300000).
    pub request_read_timeout_ms: u32,
    /// Idle client timeout, in milliseconds (1000..=60000).
    pub idle_timeout_ms: u32,
    /// Maximum time allowed to write one response, in milliseconds (1000..=60000).
    pub response_timeout_ms: u32,
    /// Maximum bytes accepted for one filesystem read (4096..=4194304).
    pub max_file_bytes: u32,
    /// Maximum directory entries returned per listing (1..=2000).
    pub max_list_entries: u16,
    /// Maximum depth of recursive listings (0..=16).
    pub max_list_depth: u8,
    /// Maximum search matches returned (1..=500).
    pub max_search_results: u16,
    /// Maximum files inspected by one search (1..=10000).
    pub max_search_files: u32,
    /// Maximum directory entries inspected by one scan (1..=50000).
    pub max_scan_entries: u32,
    /// Maximum bytes inspected by one search (4096..=268435456).
    pub max_search_bytes: u32,
    /// Maximum excerpt bytes returned by one search (4096..=4194304).
    pub max_search_text_bytes: u32,
    /// Maximum concurrent filesystem operations (1..=16).
    pub filesystem_workers: u8,
    /// Maximum concurrent agent sessions (1..=16).
    #[serde(default = "default_agent_sessions")]
    pub agent_sessions: u8,
    /// Maximum model-tool loop iterations per agent session (1..=512).
    #[serde(default = "default_agent_max_steps")]
    pub agent_max_steps: u16,
    /// Maximum duration of one agent session in milliseconds (1000..=86400000).
    #[serde(default = "default_agent_max_duration_ms")]
    pub agent_max_duration_ms: u32,
    /// Maximum context history messages retained per agent session (2..=2048).
    #[serde(default = "default_agent_context_messages")]
    pub agent_context_messages: u16,
    /// Maximum serialized context bytes retained per agent session (4096..=67108864).
    #[serde(default = "default_agent_context_bytes")]
    pub agent_context_bytes: u32,
    /// Maximum bytes returned to the model for one tool result (1024..=8388608).
    #[serde(default = "default_agent_tool_result_bytes")]
    pub agent_tool_result_bytes: u32,
    /// Maximum tool calls accepted from one model turn (1..=64).
    #[serde(default = "default_max_tool_calls_per_turn")]
    pub max_tool_calls_per_turn: u8,
    /// Maximum time to wait for local approval in milliseconds (1000..=3600000).
    #[serde(default = "default_approval_timeout_ms")]
    pub approval_timeout_ms: u32,
    /// Maximum bytes accepted for one file write or edit result (4096..=67108864).
    #[serde(default = "default_max_file_write_bytes")]
    pub max_file_write_bytes: u32,
    /// Maximum concurrent command executions (1..=16).
    #[serde(default = "default_command_workers")]
    pub command_workers: u8,
    /// Maximum time allowed for one command in milliseconds (1000..=3600000).
    #[serde(default = "default_command_timeout_ms")]
    pub command_timeout_ms: u32,
    /// Maximum combined stdout/stderr bytes captured per command (1024..=16777216).
    #[serde(default = "default_command_output_bytes")]
    pub command_output_bytes: u32,
}

fn default_agent_sessions() -> u8 {
    4
}

fn default_agent_max_steps() -> u16 {
    128
}

fn default_agent_max_duration_ms() -> u32 {
    1_800_000
}

fn default_agent_context_messages() -> u16 {
    256
}

fn default_agent_context_bytes() -> u32 {
    4 * 1024 * 1024
}

fn default_agent_tool_result_bytes() -> u32 {
    1024 * 1024
}

fn default_max_tool_calls_per_turn() -> u8 {
    16
}

fn default_approval_timeout_ms() -> u32 {
    300_000
}

fn default_max_file_write_bytes() -> u32 {
    8 * 1024 * 1024
}

fn default_command_workers() -> u8 {
    4
}

fn default_command_timeout_ms() -> u32 {
    300_000
}

fn default_command_output_bytes() -> u32 {
    2 * 1024 * 1024
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            max_connections: 16,
            active_streams: 4,
            ordinary_workers: 4,
            ordinary_queue: 8,
            outbound_queue_per_connection: 8,
            max_request_bytes: 1024 * 1024,
            max_requests_per_client: 8,
            max_response_bytes: 2 * 1024 * 1024,
            request_timeout_ms: 210_000,
            request_read_timeout_ms: 240_000,
            idle_timeout_ms: 10_000,
            response_timeout_ms: 10_000,
            max_file_bytes: 1024 * 1024,
            max_list_entries: 500,
            max_list_depth: 8,
            max_search_results: 100,
            max_search_files: 1_000,
            max_scan_entries: 5_000,
            max_search_bytes: 32 * 1024 * 1024,
            max_search_text_bytes: 256 * 1024,
            filesystem_workers: 4,
            agent_sessions: 4,
            agent_max_steps: 128,
            agent_max_duration_ms: 1_800_000,
            agent_context_messages: 256,
            agent_context_bytes: 4 * 1024 * 1024,
            agent_tool_result_bytes: 1024 * 1024,
            max_tool_calls_per_turn: 16,
            approval_timeout_ms: 300_000,
            max_file_write_bytes: 8 * 1024 * 1024,
            command_workers: 4,
            command_timeout_ms: 300_000,
            command_output_bytes: 2 * 1024 * 1024,
        }
    }
}

/// Invalid resource-limit update.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ResourceLimitsError {
    /// A value is outside its inclusive range.
    #[error("{key} must be in {min}..={max}")]
    OutOfRange {
        /// Name of the limit field that failed validation.
        key: &'static str,
        /// Minimum accepted value.
        min: u64,
        /// Maximum accepted value.
        max: u64,
    },
    /// Worker and queue totals exceed the daemon's bounded capacity.
    #[error("ordinary_workers + ordinary_queue must not exceed 80")]
    OrdinaryCapacity,
}

impl ResourceLimits {
    /// Validates all configured fields, including total ordinary capacity.
    pub fn validate(self) -> Result<Self, ResourceLimitsError> {
        for (key, value, min, max) in [
            ("max_connections", self.max_connections as u64, 1, 64),
            ("active_streams", self.active_streams as u64, 1, 16),
            ("ordinary_workers", self.ordinary_workers as u64, 1, 16),
            ("ordinary_queue", self.ordinary_queue as u64, 0, 64),
            (
                "outbound_queue_per_connection",
                self.outbound_queue_per_connection as u64,
                1,
                64,
            ),
            (
                "max_request_bytes",
                self.max_request_bytes as u64,
                4096,
                1048576,
            ),
            (
                "max_requests_per_client",
                self.max_requests_per_client as u64,
                1,
                32,
            ),
            (
                "max_response_bytes",
                self.max_response_bytes as u64,
                4096,
                4194304,
            ),
            (
                "request_timeout_ms",
                self.request_timeout_ms as u64,
                1000,
                240000,
            ),
            (
                "request_read_timeout_ms",
                self.request_read_timeout_ms as u64,
                1000,
                300000,
            ),
            ("idle_timeout_ms", self.idle_timeout_ms as u64, 1000, 60000),
            (
                "response_timeout_ms",
                self.response_timeout_ms as u64,
                1000,
                60000,
            ),
            ("max_file_bytes", self.max_file_bytes as u64, 4096, 4194304),
            ("max_list_entries", self.max_list_entries as u64, 1, 2000),
            ("max_list_depth", self.max_list_depth as u64, 0, 16),
            ("max_search_results", self.max_search_results as u64, 1, 500),
            ("max_search_files", self.max_search_files as u64, 1, 10000),
            ("max_scan_entries", self.max_scan_entries as u64, 1, 50000),
            (
                "max_search_bytes",
                self.max_search_bytes as u64,
                4096,
                268435456,
            ),
            (
                "max_search_text_bytes",
                self.max_search_text_bytes as u64,
                4096,
                4194304,
            ),
            ("filesystem_workers", self.filesystem_workers as u64, 1, 16),
            ("agent_sessions", self.agent_sessions as u64, 1, 16),
            ("agent_max_steps", self.agent_max_steps as u64, 1, 512),
            (
                "agent_max_duration_ms",
                self.agent_max_duration_ms as u64,
                1_000,
                86_400_000,
            ),
            (
                "agent_context_messages",
                self.agent_context_messages as u64,
                2,
                2048,
            ),
            (
                "agent_context_bytes",
                self.agent_context_bytes as u64,
                4096,
                67_108_864,
            ),
            (
                "agent_tool_result_bytes",
                self.agent_tool_result_bytes as u64,
                1024,
                8_388_608,
            ),
            (
                "max_tool_calls_per_turn",
                self.max_tool_calls_per_turn as u64,
                1,
                64,
            ),
            (
                "approval_timeout_ms",
                self.approval_timeout_ms as u64,
                1_000,
                3_600_000,
            ),
            (
                "max_file_write_bytes",
                self.max_file_write_bytes as u64,
                4096,
                67_108_864,
            ),
            ("command_workers", self.command_workers as u64, 1, 16),
            (
                "command_timeout_ms",
                self.command_timeout_ms as u64,
                1_000,
                3_600_000,
            ),
            (
                "command_output_bytes",
                self.command_output_bytes as u64,
                1024,
                16_777_216,
            ),
        ] {
            if !(min..=max).contains(&value) {
                return Err(ResourceLimitsError::OutOfRange { key, min, max });
            }
        }
        if self.ordinary_workers as u16 + self.ordinary_queue > 80 {
            return Err(ResourceLimitsError::OrdinaryCapacity);
        }
        Ok(self)
    }
}

/// How the daemon handles an operation that requires explicit permission.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalPolicy {
    /// Reject the operation without prompting.
    Deny,
    /// Wait for explicit local-user approval for each operation.
    #[default]
    Ask,
    /// Ask once per agent session and reuse the approval within that session.
    AllowSession,
    /// Permit the operation according to explicitly configured local policy.
    Allow,
}

impl ApprovalPolicy {
    /// All supported policies in display order.
    pub const ALL: [Self; 4] = [Self::Deny, Self::Ask, Self::AllowSession, Self::Allow];

    /// Returns the lowercase protocol name for this policy.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Deny => "deny",
            Self::Ask => "ask",
            Self::AllowSession => "allow_session",
            Self::Allow => "allow",
        }
    }

    /// Parses a lowercase protocol policy name.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "deny" => Some(Self::Deny),
            "ask" => Some(Self::Ask),
            "allow_session" => Some(Self::AllowSession),
            "allow" => Some(Self::Allow),
            _ => None,
        }
    }
}

impl std::fmt::Display for ApprovalPolicy {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Persisted approval policy for mutating tools and command execution.
///
/// Defaults to `ask` for both categories. Policies are configured only through
/// trusted local client APIs and are audited; security boundaries such as
/// workspace confinement and sensitive-file filters are independent of policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PermissionPolicy {
    /// Policy applied to workspace file writes, edits, and deletes.
    pub file_write: ApprovalPolicy,
    /// Policy applied to command execution.
    pub command: ApprovalPolicy,
}

impl Default for PermissionPolicy {
    fn default() -> Self {
        Self {
            file_write: ApprovalPolicy::Ask,
            command: ApprovalPolicy::Ask,
        }
    }
}

/// Invalid audit event input.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AuditEventError {
    /// A required field is empty or exceeds its byte bound.
    #[error("audit {field} must be 1..={max} bytes")]
    InvalidField {
        /// Name of the invalid field.
        field: &'static str,
        /// Maximum accepted byte length.
        max: usize,
    },
    /// Audit detail exceeded its byte bound.
    #[error("audit detail must be at most {0} bytes")]
    DetailTooLong(usize),
}

/// Input used to append one persistent audit event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuditEventInput {
    /// Agent session identifier, when applicable.
    pub session_id: Option<String>,
    /// Workspace identifier, when applicable.
    pub workspace_id: Option<String>,
    /// Origin of the event, such as `local`, `model`, or `system`.
    pub actor: String,
    /// Stable event action, such as `tool.call` or `permissions.set`.
    pub action: String,
    /// Tool name, when the event describes a tool operation.
    pub tool: Option<String>,
    /// Approval or permission decision, when applicable.
    pub decision: Option<String>,
    /// Outcome summary, such as `ok`, `denied`, or `error`.
    pub outcome: Option<String>,
    /// Secret-safe bounded detail text. Never include file contents or secrets.
    pub detail: Option<String>,
    /// Operation duration in milliseconds, when applicable.
    pub duration_ms: Option<u64>,
}

impl AuditEventInput {
    /// Validates field lengths before persisting an audit event.
    pub fn validate(&self) -> Result<(), AuditEventError> {
        validate_audit_text("actor", &self.actor, 64)?;
        validate_audit_text("action", &self.action, 128)?;
        for (field, value, max) in [
            ("session_id", &self.session_id, 128),
            ("workspace_id", &self.workspace_id, 128),
            ("tool", &self.tool, 128),
            ("decision", &self.decision, 64),
            ("outcome", &self.outcome, 64),
        ] {
            if let Some(value) = value {
                if value.len() > max {
                    return Err(AuditEventError::InvalidField { field, max });
                }
            }
        }
        if self
            .detail
            .as_ref()
            .is_some_and(|detail| detail.len() > MAX_AUDIT_DETAIL_BYTES)
        {
            return Err(AuditEventError::DetailTooLong(MAX_AUDIT_DETAIL_BYTES));
        }
        Ok(())
    }
}

fn validate_audit_text(
    field: &'static str,
    value: &str,
    max: usize,
) -> Result<(), AuditEventError> {
    if value.is_empty() || value.len() > max {
        return Err(AuditEventError::InvalidField { field, max });
    }
    Ok(())
}

/// Persisted audit log entry returned by store queries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEvent {
    /// Monotonic SQLite row identifier.
    pub id: i64,
    /// UTC creation timestamp recorded by SQLite.
    pub timestamp: String,
    /// Agent session identifier, when applicable.
    pub session_id: Option<String>,
    /// Workspace identifier, when applicable.
    pub workspace_id: Option<String>,
    /// Origin of the event, such as `local`, `model`, or `system`.
    pub actor: String,
    /// Stable event action, such as `tool.call` or `permissions.set`.
    pub action: String,
    /// Tool name, when the event describes a tool operation.
    pub tool: Option<String>,
    /// Approval or permission decision, when applicable.
    pub decision: Option<String>,
    /// Outcome summary, such as `ok`, `denied`, or `error`.
    pub outcome: Option<String>,
    /// Secret-safe bounded detail text.
    pub detail: Option<String>,
    /// Operation duration in milliseconds, when applicable.
    pub duration_ms: Option<u64>,
}

/// Setting key used to persist the selected limits profile and custom values.
pub const LIMITS_SETTING_KEY: &str = "limits.config";

/// Setting key used to persist local approval policies.
pub const PERMISSIONS_SETTING_KEY: &str = "permissions.config";

/// Maximum byte length accepted for audit event detail text.
pub const MAX_AUDIT_DETAIL_BYTES: usize = 8192;

/// Maximum number of audit events returned by one query.
pub const MAX_AUDIT_LIST_LIMIT: usize = 500;

/// User-selectable daemon resource-limit profile.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LimitProfile {
    /// Conservative resource usage profile.
    Low,
    /// Balanced default profile.
    #[default]
    Balanced,
    /// Higher concurrency and resource capacity profile.
    High,
    /// User-defined limits, validated against the same hard caps.
    Custom,
}

impl LimitProfile {
    /// All supported profiles in display order.
    pub const ALL: [Self; 4] = [Self::Low, Self::Balanced, Self::High, Self::Custom];

    /// Returns the lowercase protocol name for a profile.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Balanced => "balanced",
            Self::High => "high",
            Self::Custom => "custom",
        }
    }

    /// Parses a lowercase protocol name.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "low" => Some(Self::Low),
            "balanced" => Some(Self::Balanced),
            "high" => Some(Self::High),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }

    /// Returns the built-in limits for this profile, or `None` for `custom`.
    #[must_use]
    pub fn limits(self) -> Option<ResourceLimits> {
        match self {
            Self::Low => Some(ResourceLimits::low()),
            Self::Balanced => Some(ResourceLimits::default()),
            Self::High => Some(ResourceLimits::high()),
            Self::Custom => None,
        }
    }
}

impl std::fmt::Display for LimitProfile {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Persisted limits selection, including optional custom values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitsConfig {
    /// Selected profile.
    pub profile: LimitProfile,
    /// Saved custom values, required when `profile` is `custom`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom: Option<ResourceLimits>,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            profile: LimitProfile::Balanced,
            custom: None,
        }
    }
}

/// Invalid limits configuration.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LimitsConfigError {
    /// A resource limit is outside its allowed hard range.
    #[error(transparent)]
    InvalidLimits(#[from] ResourceLimitsError),
    /// The custom profile has no saved values.
    #[error("custom profile requires explicit limits values")]
    MissingCustomLimits,
}

impl LimitsConfig {
    /// Validates the selection and any saved custom values.
    pub fn validate(&self) -> Result<(), LimitsConfigError> {
        if let Some(custom) = self.custom {
            custom.validate()?;
        }
        if self.profile == LimitProfile::Custom && self.custom.is_none() {
            return Err(LimitsConfigError::MissingCustomLimits);
        }
        if let Some(limits) = self.profile.limits() {
            limits.validate()?;
        }
        Ok(())
    }

    /// Returns the effective limits after validating the configuration.
    pub fn effective_limits(&self) -> Result<ResourceLimits, LimitsConfigError> {
        self.validate()?;
        match self.profile {
            LimitProfile::Custom => self.custom.ok_or(LimitsConfigError::MissingCustomLimits),
            profile => profile
                .limits()
                .ok_or(LimitsConfigError::MissingCustomLimits),
        }
    }
}

/// IPC-facing snapshot of the selected profile and effective limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitsStatus {
    /// Selected profile.
    pub profile: LimitProfile,
    /// Effective limits currently enforced by the daemon.
    pub limits: ResourceLimits,
    /// Saved custom values, when present.
    #[serde(default)]
    pub custom: Option<ResourceLimits>,
}

impl LimitsStatus {
    /// Builds a status snapshot from a validated configuration.
    pub fn from_config(config: &LimitsConfig) -> Result<Self, LimitsConfigError> {
        Ok(Self {
            profile: config.profile,
            limits: config.effective_limits()?,
            custom: config.custom,
        })
    }
}

/// Shared, validated resource-limit snapshot used by the daemon and tools.
///
/// Runtime updates replace the whole validated snapshot, so readers never
/// observe a partially applied configuration. Existing in-flight work keeps
/// the limits it already snapshotted; new work reads the latest snapshot.
#[derive(Debug, Clone)]
pub struct LimitsHandle {
    status: Arc<RwLock<LimitsStatus>>,
}

impl LimitsHandle {
    /// Creates a handle from a validated profile/custom configuration.
    pub fn new(config: &LimitsConfig) -> Result<Self, LimitsConfigError> {
        let status = LimitsStatus::from_config(config)?;
        Ok(Self {
            status: Arc::new(RwLock::new(status)),
        })
    }

    /// Creates a handle carrying a validated raw limits snapshot.
    pub fn from_limits(limits: ResourceLimits) -> Result<Self, ResourceLimitsError> {
        let limits = limits.validate()?;
        let status = LimitsStatus {
            profile: LimitProfile::Custom,
            limits,
            custom: Some(limits),
        };
        Ok(Self {
            status: Arc::new(RwLock::new(status)),
        })
    }

    /// Returns the current profile, effective limits, and optional custom values.
    #[must_use]
    pub fn status(&self) -> LimitsStatus {
        self.status
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Returns the current effective limits.
    #[must_use]
    pub fn limits(&self) -> ResourceLimits {
        self.status().limits
    }

    /// Validates and atomically replaces the shared snapshot.
    pub fn replace(&self, config: &LimitsConfig) -> Result<LimitsStatus, LimitsConfigError> {
        let status = LimitsStatus::from_config(config)?;
        *self
            .status
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = status.clone();
        Ok(status)
    }
}

impl ResourceLimits {
    /// Conservative low-resource profile.
    #[must_use]
    pub const fn low() -> Self {
        Self {
            max_connections: 4,
            active_streams: 1,
            ordinary_workers: 1,
            ordinary_queue: 2,
            outbound_queue_per_connection: 4,
            max_request_bytes: 128 * 1024,
            max_requests_per_client: 2,
            max_response_bytes: 512 * 1024,
            request_timeout_ms: 120_000,
            request_read_timeout_ms: 120_000,
            idle_timeout_ms: 10_000,
            response_timeout_ms: 10_000,
            max_file_bytes: 256 * 1024,
            max_list_entries: 200,
            max_list_depth: 4,
            max_search_results: 50,
            max_search_files: 250,
            max_scan_entries: 1_000,
            max_search_bytes: 8 * 1024 * 1024,
            max_search_text_bytes: 64 * 1024,
            filesystem_workers: 1,
            agent_sessions: 1,
            agent_max_steps: 64,
            agent_max_duration_ms: 600_000,
            agent_context_messages: 128,
            agent_context_bytes: 1024 * 1024,
            agent_tool_result_bytes: 256 * 1024,
            max_tool_calls_per_turn: 8,
            approval_timeout_ms: 60_000,
            max_file_write_bytes: 1024 * 1024,
            command_workers: 1,
            command_timeout_ms: 120_000,
            command_output_bytes: 512 * 1024,
        }
    }

    /// Higher-concurrency profile, still within all validated hard caps.
    #[must_use]
    pub const fn high() -> Self {
        Self {
            max_connections: 32,
            active_streams: 8,
            ordinary_workers: 8,
            ordinary_queue: 16,
            outbound_queue_per_connection: 16,
            max_request_bytes: 1024 * 1024,
            max_requests_per_client: 16,
            max_response_bytes: 4 * 1024 * 1024,
            request_timeout_ms: 240_000,
            request_read_timeout_ms: 300_000,
            idle_timeout_ms: 30_000,
            response_timeout_ms: 30_000,
            max_file_bytes: 4 * 1024 * 1024,
            max_list_entries: 1_000,
            max_list_depth: 12,
            max_search_results: 250,
            max_search_files: 5_000,
            max_scan_entries: 20_000,
            max_search_bytes: 128 * 1024 * 1024,
            max_search_text_bytes: 1024 * 1024,
            filesystem_workers: 8,
            agent_sessions: 8,
            agent_max_steps: 256,
            agent_max_duration_ms: 3_600_000,
            agent_context_messages: 512,
            agent_context_bytes: 16 * 1024 * 1024,
            agent_tool_result_bytes: 4 * 1024 * 1024,
            max_tool_calls_per_turn: 32,
            approval_timeout_ms: 600_000,
            max_file_write_bytes: 16 * 1024 * 1024,
            command_workers: 8,
            command_timeout_ms: 600_000,
            command_output_bytes: 8 * 1024 * 1024,
        }
    }
}

/// Errors returned while validating or accessing settings.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum SettingError {
    /// A setting key does not meet the supported format.
    #[error("invalid setting key: {0}")]
    InvalidKey(String),
    /// A setting key is reserved for a dedicated validated subsystem.
    #[error("reserved setting key: {0}")]
    ReservedKey(String),
    /// No setting exists with the requested key.
    #[error("setting not found: {0}")]
    NotFound(String),
}

/// Validates and returns a setting key.
///
/// Keys must be 1–128 ASCII characters, begin with an alphanumeric character,
/// and contain only alphanumerics, `.`, `_`, or `-`.
pub fn validate_setting_key(key: &str) -> Result<(), SettingError> {
    let valid = !key.is_empty()
        && key.len() <= 128
        && key.is_ascii()
        && key.as_bytes()[0].is_ascii_alphanumeric()
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
    if valid {
        Ok(())
    } else {
        Err(SettingError::InvalidKey(key.to_owned()))
    }
}

/// Returns whether `key` is reserved for a dedicated validated subsystem.
///
/// `limits.config` and `permissions.config` are persisted through their
/// dedicated store APIs and must not be modified through generic setting
/// mutations.
#[must_use]
pub fn is_reserved_setting_key(key: &str) -> bool {
    key == LIMITS_SETTING_KEY || key == PERMISSIONS_SETTING_KEY
}

impl BuildInfo {
    /// Creates build information for a component.
    #[must_use]
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
        }
    }

    /// Returns build information for the current crate.
    #[must_use]
    pub fn current() -> Self {
        Self::new(env!("CARGO_PKG_NAME"), VERSION)
    }
}

/// Errors shared by MANACODE libraries and binaries.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum Error {
    /// A configuration value is missing or invalid.
    #[error("configuration error: {0}")]
    Configuration(String),
    /// An I/O operation failed.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[cfg(test)]
mod tests {
    use super::{
        LimitProfile, LimitsConfig, LimitsConfigError, LimitsHandle, LimitsStatus, ResourceLimits,
        ResourceLimitsError,
    };

    #[test]
    fn default_resource_limits_are_valid_and_bounded() {
        let limits = ResourceLimits::default();
        assert_eq!(limits.validate(), Ok(limits));
        assert!(limits.max_connections <= 64);
        assert!(limits.max_requests_per_client <= 32);
        assert!(limits.ordinary_workers as u16 + limits.ordinary_queue <= 80);
        assert!(limits.request_timeout_ms >= 1_000);
        assert!(limits.request_read_timeout_ms >= 1_000);
        assert!(limits.max_response_bytes <= 4 * 1024 * 1024);
    }

    #[test]
    fn rejects_out_of_range_and_excessive_capacity() {
        assert!(matches!(
            ResourceLimits {
                max_connections: 0,
                ..ResourceLimits::default()
            }
            .validate(),
            Err(ResourceLimitsError::OutOfRange {
                key: "max_connections",
                ..
            })
        ));
        assert!(matches!(
            ResourceLimits {
                max_requests_per_client: 33,
                ..ResourceLimits::default()
            }
            .validate(),
            Err(ResourceLimitsError::OutOfRange {
                key: "max_requests_per_client",
                ..
            })
        ));
        assert_eq!(
            ResourceLimits {
                ordinary_queue: 65,
                ..ResourceLimits::default()
            }
            .validate(),
            Err(ResourceLimitsError::OutOfRange {
                key: "ordinary_queue",
                min: 0,
                max: 64
            })
        );
        assert!(ResourceLimits {
            max_file_bytes: 4095,
            ..ResourceLimits::default()
        }
        .validate()
        .is_err());
    }

    #[test]
    fn profile_defaults_are_valid_and_balanced_is_the_default() {
        assert_eq!(
            LimitProfile::Balanced.limits().unwrap(),
            ResourceLimits::default()
        );
        let low = ResourceLimits::low();
        let high = ResourceLimits::high();
        for limits in [low, ResourceLimits::default(), high] {
            assert_eq!(limits.validate(), Ok(limits));
            assert!(limits.ordinary_workers as u16 + limits.ordinary_queue <= 80);
            assert!(limits.max_connections <= 64);
            assert!(limits.max_requests_per_client <= 32);
            assert!(limits.max_response_bytes <= 4 * 1024 * 1024);
            assert!(limits.request_timeout_ms <= 240_000);
            assert!(limits.max_search_bytes <= 256 * 1024 * 1024);
        }
        assert!(low.max_connections < ResourceLimits::default().max_connections);
        assert!(low.ordinary_workers < ResourceLimits::default().ordinary_workers);
        assert!(high.max_connections > ResourceLimits::default().max_connections);
        assert!(high.ordinary_workers > ResourceLimits::default().ordinary_workers);
        assert!(high.filesystem_workers > ResourceLimits::default().filesystem_workers);
        assert!(LimitProfile::Custom.limits().is_none());
        for profile in LimitProfile::ALL {
            assert_eq!(LimitProfile::parse(profile.as_str()), Some(profile));
            assert_eq!(profile.to_string(), profile.as_str());
        }
        assert_eq!(LimitProfile::parse("unknown"), None);
    }

    #[test]
    fn limits_config_validates_custom_values_and_status() {
        assert_eq!(
            LimitsConfig::default().effective_limits(),
            Ok(ResourceLimits::default())
        );
        assert_eq!(
            LimitsConfig {
                profile: LimitProfile::Custom,
                custom: None,
            }
            .validate(),
            Err(LimitsConfigError::MissingCustomLimits)
        );
        let custom = ResourceLimits {
            max_connections: 7,
            ..ResourceLimits::default()
        };
        let config = LimitsConfig {
            profile: LimitProfile::Custom,
            custom: Some(custom),
        };
        let status = LimitsStatus::from_config(&config).unwrap();
        assert_eq!(status.profile, LimitProfile::Custom);
        assert_eq!(status.limits.max_connections, 7);
        assert_eq!(status.custom, Some(custom));

        let invalid = LimitsConfig {
            profile: LimitProfile::Custom,
            custom: Some(ResourceLimits {
                max_connections: 65,
                ..ResourceLimits::default()
            }),
        };
        assert_eq!(
            invalid.validate(),
            Err(LimitsConfigError::InvalidLimits(
                ResourceLimitsError::OutOfRange {
                    key: "max_connections",
                    min: 1,
                    max: 64,
                }
            ))
        );

        let builtin = LimitsConfig {
            profile: LimitProfile::High,
            custom: Some(custom),
        };
        assert_eq!(builtin.effective_limits(), Ok(ResourceLimits::high()));

        let handle = LimitsHandle::new(&LimitsConfig::default()).unwrap();
        assert_eq!(
            handle.status(),
            LimitsStatus::from_config(&LimitsConfig::default()).unwrap()
        );
        assert_eq!(handle.limits(), ResourceLimits::default());
        let replaced = handle.replace(&config).unwrap();
        assert_eq!(replaced.profile, LimitProfile::Custom);
        assert_eq!(handle.limits().max_connections, 7);
        let shared = handle.clone();
        assert_eq!(shared.status(), replaced);
        let invalid = LimitsConfig {
            profile: LimitProfile::Custom,
            custom: None,
        };
        assert!(handle.replace(&invalid).is_err());
        assert_eq!(handle.limits().max_connections, 7);
        assert_eq!(LimitsHandle::from_limits(custom).unwrap().limits(), custom);
        assert!(LimitsHandle::from_limits(ResourceLimits {
            max_connections: 0,
            ..ResourceLimits::default()
        })
        .is_err());

        let serialized = serde_json::to_value(&config).unwrap();
        assert_eq!(serialized["profile"], "custom");
        let round_trip: LimitsConfig = serde_json::from_value(serialized).unwrap();
        assert_eq!(round_trip, config);
        let incomplete = serde_json::from_value::<LimitsConfig>(serde_json::json!({
            "profile":"custom",
            "custom":{"max_connections":1}
        }))
        .unwrap_err()
        .to_string();
        assert!(incomplete.contains("missing field"));
    }

    #[test]
    fn extended_limits_validate_profiles_and_legacy_deserialization() {
        let low = ResourceLimits::low();
        let balanced = ResourceLimits::default();
        let high = ResourceLimits::high();
        for limits in [low, balanced, high] {
            assert_eq!(limits.validate(), Ok(limits));
            assert!(limits.active_streams <= 16);
            assert!(limits.agent_sessions >= 1);
            assert!(limits.agent_max_steps >= 1);
            assert!(limits.agent_max_duration_ms >= 1_000);
            assert!(limits.agent_context_messages >= 2);
            assert!(limits.agent_context_bytes >= 4096);
            assert!(limits.agent_tool_result_bytes >= 1024);
            assert!(limits.max_tool_calls_per_turn >= 1);
            assert!(limits.approval_timeout_ms >= 1_000);
            assert!(limits.max_file_write_bytes >= 4096);
            assert!(limits.command_workers >= 1);
            assert!(limits.command_timeout_ms >= 1_000);
            assert!(limits.command_output_bytes >= 1024);
        }
        assert!(low.active_streams < balanced.active_streams);
        assert!(balanced.active_streams < high.active_streams);
        assert!(low.agent_sessions < balanced.agent_sessions);
        assert!(balanced.agent_sessions < high.agent_sessions);
        assert!(low.agent_max_steps < balanced.agent_max_steps);
        assert!(balanced.agent_max_steps < high.agent_max_steps);
        assert!(low.agent_context_bytes < balanced.agent_context_bytes);
        assert!(balanced.agent_context_bytes < high.agent_context_bytes);
        assert!(low.max_file_write_bytes < balanced.max_file_write_bytes);
        assert!(balanced.max_file_write_bytes < high.max_file_write_bytes);
        assert!(low.command_workers < balanced.command_workers);
        assert!(balanced.command_workers < high.command_workers);

        let mut legacy = serde_json::to_value(balanced).unwrap();
        let object = legacy.as_object_mut().unwrap();
        for key in [
            "agent_sessions",
            "agent_max_steps",
            "agent_max_duration_ms",
            "agent_context_messages",
            "agent_context_bytes",
            "agent_tool_result_bytes",
            "max_tool_calls_per_turn",
            "approval_timeout_ms",
            "max_file_write_bytes",
            "command_workers",
            "command_timeout_ms",
            "command_output_bytes",
        ] {
            assert!(object.remove(key).is_some(), "missing new field {key}");
        }
        let decoded: ResourceLimits = serde_json::from_value(legacy).unwrap();
        assert_eq!(decoded, balanced);
        assert_eq!(decoded.validate(), Ok(balanced));
    }

    #[test]
    fn new_limits_reject_out_of_range_values() {
        let cases: [(&str, ResourceLimits); 12] = [
            (
                "agent_sessions",
                ResourceLimits {
                    agent_sessions: 0,
                    ..ResourceLimits::default()
                },
            ),
            (
                "agent_max_steps",
                ResourceLimits {
                    agent_max_steps: 513,
                    ..ResourceLimits::default()
                },
            ),
            (
                "agent_max_duration_ms",
                ResourceLimits {
                    agent_max_duration_ms: 999,
                    ..ResourceLimits::default()
                },
            ),
            (
                "agent_context_messages",
                ResourceLimits {
                    agent_context_messages: 1,
                    ..ResourceLimits::default()
                },
            ),
            (
                "agent_context_bytes",
                ResourceLimits {
                    agent_context_bytes: 4095,
                    ..ResourceLimits::default()
                },
            ),
            (
                "agent_tool_result_bytes",
                ResourceLimits {
                    agent_tool_result_bytes: 1023,
                    ..ResourceLimits::default()
                },
            ),
            (
                "max_tool_calls_per_turn",
                ResourceLimits {
                    max_tool_calls_per_turn: 65,
                    ..ResourceLimits::default()
                },
            ),
            (
                "approval_timeout_ms",
                ResourceLimits {
                    approval_timeout_ms: 0,
                    ..ResourceLimits::default()
                },
            ),
            (
                "max_file_write_bytes",
                ResourceLimits {
                    max_file_write_bytes: 4095,
                    ..ResourceLimits::default()
                },
            ),
            (
                "command_workers",
                ResourceLimits {
                    command_workers: 17,
                    ..ResourceLimits::default()
                },
            ),
            (
                "command_timeout_ms",
                ResourceLimits {
                    command_timeout_ms: 3_600_001,
                    ..ResourceLimits::default()
                },
            ),
            (
                "command_output_bytes",
                ResourceLimits {
                    command_output_bytes: 16_777_217,
                    ..ResourceLimits::default()
                },
            ),
        ];
        for (key, limits) in cases {
            assert!(
                matches!(
                    limits.validate(),
                    Err(ResourceLimitsError::OutOfRange { key: failed, .. }) if failed == key
                ),
                "expected out-of-range error for {key}"
            );
        }
        assert!(matches!(
            ResourceLimits {
                active_streams: 0,
                ..ResourceLimits::default()
            }
            .validate(),
            Err(ResourceLimitsError::OutOfRange {
                key: "active_streams",
                ..
            })
        ));
    }

    #[test]
    fn approval_policies_and_permission_defaults_round_trip() {
        use super::{ApprovalPolicy, PermissionPolicy};

        let defaults = PermissionPolicy::default();
        assert_eq!(defaults.file_write, ApprovalPolicy::Ask);
        assert_eq!(defaults.command, ApprovalPolicy::Ask);
        for policy in ApprovalPolicy::ALL {
            assert_eq!(ApprovalPolicy::parse(policy.as_str()), Some(policy));
            assert_eq!(policy.to_string(), policy.as_str());
        }
        assert_eq!(ApprovalPolicy::parse("unknown"), None);
        let custom = PermissionPolicy {
            file_write: ApprovalPolicy::AllowSession,
            command: ApprovalPolicy::Deny,
        };
        let encoded = serde_json::to_value(custom).unwrap();
        assert_eq!(encoded["file_write"], "allow_session");
        assert_eq!(encoded["command"], "deny");
        assert_eq!(
            serde_json::from_value::<PermissionPolicy>(encoded).unwrap(),
            custom
        );
        assert!(
            serde_json::from_value::<PermissionPolicy>(serde_json::json!({
                "file_write":"ask",
                "command":"ask",
                "extra":true
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<PermissionPolicy>(serde_json::json!({
                "file_write":"invalid",
                "command":"ask"
            }))
            .is_err()
        );
    }

    #[test]
    fn audit_event_input_validates_bounds() {
        use super::{AuditEventError, AuditEventInput, MAX_AUDIT_DETAIL_BYTES};

        let valid = AuditEventInput {
            session_id: Some("session-1".into()),
            workspace_id: Some("workspace-1".into()),
            actor: "model".into(),
            action: "tool.call".into(),
            tool: Some("filesystem.read".into()),
            decision: Some("allowed".into()),
            outcome: Some("ok".into()),
            detail: Some("path=src/lib.rs".into()),
            duration_ms: Some(4),
        };
        assert_eq!(valid.validate(), Ok(()));
        let encoded = serde_json::to_value(&valid).unwrap();
        assert_eq!(
            serde_json::from_value::<AuditEventInput>(encoded).unwrap(),
            valid
        );

        let mut invalid = valid.clone();
        invalid.actor.clear();
        assert_eq!(
            invalid.validate(),
            Err(AuditEventError::InvalidField {
                field: "actor",
                max: 64
            })
        );
        let mut invalid = valid.clone();
        invalid.action = "x".repeat(129);
        assert_eq!(
            invalid.validate(),
            Err(AuditEventError::InvalidField {
                field: "action",
                max: 128
            })
        );
        let mut invalid = valid.clone();
        invalid.detail = Some("x".repeat(MAX_AUDIT_DETAIL_BYTES + 1));
        assert_eq!(
            invalid.validate(),
            Err(AuditEventError::DetailTooLong(MAX_AUDIT_DETAIL_BYTES))
        );
        let mut invalid = valid;
        invalid.workspace_id = Some("x".repeat(129));
        assert_eq!(
            invalid.validate(),
            Err(AuditEventError::InvalidField {
                field: "workspace_id",
                max: 128
            })
        );
    }
}
