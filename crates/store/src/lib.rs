//! SQLite storage for MANACODE, including persistent user settings.

use std::path::Path;

use manacode_core::{
    is_reserved_setting_key, validate_setting_key, AuditEvent, AuditEventError, AuditEventInput,
    LimitsConfig, LimitsConfigError, PermissionPolicy, Setting, SettingError, LIMITS_SETTING_KEY,
    MAX_AUDIT_LIST_LIMIT, PERMISSIONS_SETTING_KEY,
};
use rusqlite::{params, Connection, OptionalExtension};
use thiserror::Error;

/// Default database file name used by the daemon.
pub const DATABASE_FILE_NAME: &str = "manacode.sqlite3";
/// SQLite journal mode selected for MANACODE databases.
pub const JOURNAL_MODE: &str = "WAL";

/// Storage errors for database operations.
#[derive(Debug, Error)]
pub enum StoreError {
    /// SQLite operation failed.
    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),
    /// A persisted JSON value could not be decoded.
    #[error("stored setting is invalid JSON: {0}")]
    InvalidStoredValue(#[from] serde_json::Error),
    /// A setting domain validation error.
    #[error(transparent)]
    Setting(#[from] SettingError),
    /// A limits configuration validation error.
    #[error(transparent)]
    Limits(#[from] LimitsConfigError),
    /// An audit event validation error.
    #[error(transparent)]
    Audit(#[from] AuditEventError),
}

/// Open SQLite database with the MANACODE schema initialized.
pub struct Store {
    connection: Connection,
}

impl Store {
    /// Opens or creates a database at `path`, enabling WAL and initializing schema.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let connection = Connection::open(path)?;
        connection.pragma_update(None, "journal_mode", JOURNAL_MODE)?;
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS settings (
                 key TEXT PRIMARY KEY NOT NULL,
                 value TEXT NOT NULL,
                 updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
             );
             CREATE TABLE IF NOT EXISTS audit_events (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 timestamp TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                 session_id TEXT,
                 workspace_id TEXT,
                 actor TEXT NOT NULL,
                 action TEXT NOT NULL,
                 tool TEXT,
                 decision TEXT,
                 outcome TEXT,
                 detail TEXT,
                 duration_ms INTEGER
             );
             CREATE INDEX IF NOT EXISTS audit_events_session_idx
                 ON audit_events (session_id, id);",
        )?;
        Ok(Self { connection })
    }

    /// Reads a setting, returning `None` when the key is absent.
    pub fn get_setting(&self, key: &str) -> Result<Option<Setting>, StoreError> {
        validate_setting_key(key)?;
        let raw: Option<String> = self
            .connection
            .query_row("SELECT value FROM settings WHERE key = ?1", [key], |row| {
                row.get(0)
            })
            .optional()?;
        raw.map(|value| {
            Ok(Setting {
                key: key.to_owned(),
                value: serde_json::from_str(&value)?,
            })
        })
        .transpose()
    }

    /// Inserts or atomically replaces a non-reserved setting value.
    pub fn set_setting(&mut self, key: &str, value: &serde_json::Value) -> Result<(), StoreError> {
        validate_mutable_setting_key(key)?;
        self.set_setting_unchecked(key, value)
    }

    fn set_setting_unchecked(
        &mut self,
        key: &str,
        value: &serde_json::Value,
    ) -> Result<(), StoreError> {
        let encoded = serde_json::to_string(value)?;
        let transaction = self.connection.transaction()?;
        transaction.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = CURRENT_TIMESTAMP",
            params![key, encoded],
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// Deletes a non-reserved setting and returns whether it existed.
    pub fn delete_setting(&self, key: &str) -> Result<bool, StoreError> {
        validate_mutable_setting_key(key)?;
        Ok(self
            .connection
            .execute("DELETE FROM settings WHERE key = ?1", [key])?
            > 0)
    }

    /// Loads the persisted limits configuration, defaulting to balanced limits.
    pub fn load_limits_config(&self) -> Result<LimitsConfig, StoreError> {
        let config = match self.get_setting(LIMITS_SETTING_KEY)? {
            Some(setting) => serde_json::from_value::<LimitsConfig>(setting.value)?,
            None => LimitsConfig::default(),
        };
        config.validate()?;
        Ok(config)
    }

    /// Validates and atomically persists the limits configuration.
    pub fn save_limits_config(&mut self, config: &LimitsConfig) -> Result<(), StoreError> {
        config.validate()?;
        let value = serde_json::to_value(config)?;
        self.set_setting_unchecked(LIMITS_SETTING_KEY, &value)
    }

    /// Loads the persisted permission policy, defaulting to `ask` policies.
    pub fn load_permission_policy(&self) -> Result<PermissionPolicy, StoreError> {
        match self.get_setting(PERMISSIONS_SETTING_KEY)? {
            Some(setting) => Ok(serde_json::from_value::<PermissionPolicy>(setting.value)?),
            None => Ok(PermissionPolicy::default()),
        }
    }

    /// Atomically persists a validated permission policy.
    pub fn save_permission_policy(&mut self, policy: &PermissionPolicy) -> Result<(), StoreError> {
        let value = serde_json::to_value(policy)?;
        // Round-trip validation guarantees the persisted shape matches what
        // startup will accept before replacing the stored value.
        let validated = serde_json::from_value::<PermissionPolicy>(value.clone())?;
        let value = serde_json::to_value(validated)?;
        self.set_setting_unchecked(PERMISSIONS_SETTING_KEY, &value)
    }

    /// Appends one validated audit event and returns its row identifier.
    pub fn append_audit_event(&mut self, input: &AuditEventInput) -> Result<i64, StoreError> {
        input.validate()?;
        let transaction = self.connection.transaction()?;
        transaction.execute(
            "INSERT INTO audit_events
             (session_id, workspace_id, actor, action, tool, decision, outcome, detail, duration_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                input.session_id,
                input.workspace_id,
                input.actor,
                input.action,
                input.tool,
                input.decision,
                input.outcome,
                input.detail,
                input.duration_ms.map(|value| value as i64),
            ],
        )?;
        let id = transaction.last_insert_rowid();
        transaction.commit()?;
        Ok(id)
    }

    /// Lists audit events after `after_id`, optionally filtered by session.
    ///
    /// The limit is clamped to `1..=MAX_AUDIT_LIST_LIMIT`.
    pub fn list_audit_events(
        &self,
        after_id: Option<i64>,
        session_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<AuditEvent>, StoreError> {
        let limit = limit.clamp(1, MAX_AUDIT_LIST_LIMIT) as i64;
        let after_id = after_id.unwrap_or(0);
        let mut statement = self.connection.prepare(
            "SELECT id, timestamp, session_id, workspace_id, actor, action, tool,
                    decision, outcome, detail, duration_ms
             FROM audit_events
             WHERE id > ?1 AND (?2 IS NULL OR session_id = ?2)
             ORDER BY id ASC
             LIMIT ?3",
        )?;
        let rows = statement.query_map(params![after_id, session_id, limit], |row| {
            Ok(AuditEvent {
                id: row.get(0)?,
                timestamp: row.get(1)?,
                session_id: row.get(2)?,
                workspace_id: row.get(3)?,
                actor: row.get(4)?,
                action: row.get(5)?,
                tool: row.get(6)?,
                decision: row.get(7)?,
                outcome: row.get(8)?,
                detail: row.get(9)?,
                duration_ms: row.get::<_, Option<i64>>(10)?.map(|value| value as u64),
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::Database)
    }

    /// Returns all settings in key order.
    pub fn list_settings(&self) -> Result<Vec<Setting>, StoreError> {
        let mut statement = self
            .connection
            .prepare("SELECT key, value FROM settings ORDER BY key")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.map(|row| {
            let (key, raw) = row?;
            validate_setting_key(&key)?;
            Ok(Setting {
                key,
                value: serde_json::from_str(&raw)?,
            })
        })
        .collect()
    }
}

fn validate_mutable_setting_key(key: &str) -> Result<(), SettingError> {
    validate_setting_key(key)?;
    if is_reserved_setting_key(key) {
        Err(SettingError::ReservedKey(key.to_owned()))
    } else {
        Ok(())
    }
}

/// Returns the version of SQLite linked through `rusqlite`.
#[must_use]
pub fn sqlite_version() -> &'static str {
    rusqlite::version()
}

#[cfg(test)]
mod tests {
    use super::*;
    use manacode_core::MAX_AUDIT_DETAIL_BYTES;
    use serde_json::json;

    #[test]
    fn settings_crud_missing_validation_and_reopen() {
        let path = std::env::temp_dir().join(format!(
            "manacode-settings-{}-{}.sqlite3",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let _ = std::fs::remove_file(&path);
        {
            let mut store = Store::open(&path).unwrap();
            assert_eq!(store.get_setting("theme").unwrap(), None);
            assert!(matches!(
                store.get_setting("bad key"),
                Err(StoreError::Setting(SettingError::InvalidKey(_)))
            ));
            store.set_setting("theme", &json!({"mode":"dark"})).unwrap();
            store.set_setting("theme", &json!("light")).unwrap();
            assert_eq!(
                store.get_setting("theme").unwrap().unwrap().value,
                json!("light")
            );
            assert_eq!(store.list_settings().unwrap().len(), 1);
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(
            store.get_setting("theme").unwrap().unwrap().value,
            json!("light")
        );
        assert!(store.delete_setting("theme").unwrap());
        assert!(!store.delete_setting("theme").unwrap());
        drop(store);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("sqlite3-wal"));
        let _ = std::fs::remove_file(path.with_extension("sqlite3-shm"));
    }

    #[test]
    fn generic_setting_mutations_reject_reserved_keys() {
        use manacode_core::{ApprovalPolicy, LimitProfile, PermissionPolicy};

        let mut store = Store::open(":memory:").unwrap();
        let limits = LimitsConfig {
            profile: LimitProfile::Low,
            custom: None,
        };
        let permissions = PermissionPolicy {
            file_write: ApprovalPolicy::AllowSession,
            command: ApprovalPolicy::Deny,
        };
        store.save_limits_config(&limits).unwrap();
        store.save_permission_policy(&permissions).unwrap();

        for key in [LIMITS_SETTING_KEY, PERMISSIONS_SETTING_KEY] {
            assert!(matches!(
                store.set_setting(key, &json!({"tampered": true})),
                Err(StoreError::Setting(SettingError::ReservedKey(rejected))) if rejected == key
            ));
            assert!(matches!(
                store.delete_setting(key),
                Err(StoreError::Setting(SettingError::ReservedKey(rejected))) if rejected == key
            ));
        }
        assert_eq!(store.load_limits_config().unwrap(), limits);
        assert_eq!(store.load_permission_policy().unwrap(), permissions);
    }

    #[test]
    fn limits_config_persists_and_invalid_updates_do_not_replace_it() {
        use manacode_core::{LimitProfile, ResourceLimits};

        let path = std::env::temp_dir().join(format!(
            "manacode-limits-{}-{}.sqlite3",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let _ = std::fs::remove_file(&path);
        let custom = ResourceLimits {
            max_connections: 7,
            ..ResourceLimits::default()
        };
        let config = LimitsConfig {
            profile: LimitProfile::Custom,
            custom: Some(custom),
        };
        {
            let mut store = Store::open(&path).unwrap();
            assert_eq!(store.load_limits_config().unwrap(), LimitsConfig::default());
            store.save_limits_config(&config).unwrap();
            let invalid = LimitsConfig {
                profile: LimitProfile::Custom,
                custom: None,
            };
            assert!(store.save_limits_config(&invalid).is_err());
            assert_eq!(store.load_limits_config().unwrap(), config);
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(store.load_limits_config().unwrap(), config);
        drop(store);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("sqlite3-wal"));
        let _ = std::fs::remove_file(path.with_extension("sqlite3-shm"));
    }

    #[test]
    fn limits_config_accepts_legacy_snapshots_without_new_fields() {
        use manacode_core::ResourceLimits;

        let path = std::env::temp_dir().join(format!(
            "manacode-limits-legacy-{}-{}.sqlite3",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let _ = std::fs::remove_file(&path);
        {
            let mut store = Store::open(&path).unwrap();
            let mut legacy = serde_json::to_value(ResourceLimits::default()).unwrap();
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
            store
                .set_setting_unchecked(
                    LIMITS_SETTING_KEY,
                    &json!({"profile":"custom","custom":legacy}),
                )
                .unwrap();
            let config = store.load_limits_config().unwrap();
            assert_eq!(
                config.effective_limits().unwrap(),
                ResourceLimits::default()
            );
        }
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("sqlite3-wal"));
        let _ = std::fs::remove_file(path.with_extension("sqlite3-shm"));
    }

    #[test]
    fn permission_policy_persists_and_invalid_values_fail_closed() {
        use manacode_core::{ApprovalPolicy, PermissionPolicy};

        let path = std::env::temp_dir().join(format!(
            "manacode-permissions-{}-{}.sqlite3",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let _ = std::fs::remove_file(&path);
        let custom = PermissionPolicy {
            file_write: ApprovalPolicy::AllowSession,
            command: ApprovalPolicy::Deny,
        };
        {
            let mut store = Store::open(&path).unwrap();
            assert_eq!(
                store.load_permission_policy().unwrap(),
                PermissionPolicy::default()
            );
            assert_eq!(PermissionPolicy::default().file_write, ApprovalPolicy::Ask);
            assert_eq!(PermissionPolicy::default().command, ApprovalPolicy::Ask);
            store.save_permission_policy(&custom).unwrap();
            assert_eq!(store.load_permission_policy().unwrap(), custom);
        }
        let mut store = Store::open(&path).unwrap();
        assert_eq!(store.load_permission_policy().unwrap(), custom);
        store
            .set_setting_unchecked(
                PERMISSIONS_SETTING_KEY,
                &json!({"file_write":"invalid","command":"ask"}),
            )
            .unwrap();
        assert!(matches!(
            store.load_permission_policy(),
            Err(StoreError::InvalidStoredValue(_))
        ));
        store.save_permission_policy(&custom).unwrap();
        assert_eq!(store.load_permission_policy().unwrap(), custom);
        drop(store);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("sqlite3-wal"));
        let _ = std::fs::remove_file(path.with_extension("sqlite3-shm"));
    }

    #[test]
    fn audit_events_append_list_filter_reopen_and_validate() {
        let path = std::env::temp_dir().join(format!(
            "manacode-audit-{}-{}.sqlite3",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let _ = std::fs::remove_file(&path);
        let first = AuditEventInput {
            session_id: Some("session-1".into()),
            workspace_id: Some("workspace-1".into()),
            actor: "model".into(),
            action: "tool.call".into(),
            tool: Some("filesystem.read".into()),
            decision: Some("allowed".into()),
            outcome: Some("ok".into()),
            detail: Some("path=src/lib.rs".into()),
            duration_ms: Some(12),
        };
        let second = AuditEventInput {
            session_id: Some("session-2".into()),
            actor: "local".into(),
            action: "permissions.set".into(),
            tool: None,
            workspace_id: None,
            decision: None,
            outcome: Some("ok".into()),
            detail: Some("file_write=ask".into()),
            duration_ms: None,
        };
        {
            let mut store = Store::open(&path).unwrap();
            let first_id = store.append_audit_event(&first).unwrap();
            let second_id = store.append_audit_event(&second).unwrap();
            assert_eq!(first_id, 1);
            assert_eq!(second_id, 2);
            let all = store.list_audit_events(None, None, 10).unwrap();
            assert_eq!(all.len(), 2);
            assert_eq!(all[0].id, 1);
            assert_eq!(all[0].session_id.as_deref(), Some("session-1"));
            assert_eq!(all[0].duration_ms, Some(12));
            assert_eq!(all[1].actor, "local");
            assert!(!all[0].timestamp.is_empty());
            let after = store.list_audit_events(Some(1), None, 10).unwrap();
            assert_eq!(after.len(), 1);
            assert_eq!(after[0].id, 2);
            let filtered = store
                .list_audit_events(None, Some("session-1"), 10)
                .unwrap();
            assert_eq!(filtered.len(), 1);
            assert_eq!(filtered[0].action, "tool.call");
            assert!(store
                .list_audit_events(None, Some("missing"), 10)
                .unwrap()
                .is_empty());
            let clamped = store.list_audit_events(None, None, 0).unwrap();
            assert_eq!(clamped.len(), 1);

            let mut invalid = first.clone();
            invalid.actor.clear();
            assert!(matches!(
                store.append_audit_event(&invalid),
                Err(StoreError::Audit(AuditEventError::InvalidField {
                    field: "actor",
                    ..
                }))
            ));
            let mut too_long = first.clone();
            too_long.detail = Some("x".repeat(MAX_AUDIT_DETAIL_BYTES + 1));
            assert!(matches!(
                store.append_audit_event(&too_long),
                Err(StoreError::Audit(AuditEventError::DetailTooLong(_)))
            ));
            assert_eq!(store.list_audit_events(None, None, 10).unwrap().len(), 2);
        }
        let store = Store::open(&path).unwrap();
        let persisted = store.list_audit_events(None, None, 10).unwrap();
        assert_eq!(persisted.len(), 2);
        assert_eq!(persisted[0].detail.as_deref(), Some("path=src/lib.rs"));
        drop(store);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("sqlite3-wal"));
        let _ = std::fs::remove_file(path.with_extension("sqlite3-shm"));
    }
}
