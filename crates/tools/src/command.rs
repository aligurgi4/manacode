//! Bounded, cancellable command execution for one registered workspace.
//!
//! # Security boundary
//!
//! Commands run directly as the daemon user with that user's full filesystem,
//! network, and process privileges. They are **not sandboxed**. The pinned
//! workspace cwd, scrubbed environment, bounded combined output, timeout, and
//! process-group termination are resource and hygiene controls, not isolation:
//! a command can read or modify files the daemon user can access, spawn
//! detached descendants, or execute arbitrary binaries. Callers must require
//! explicit local approval before invoking this module through the agent
//! permission manager.

use super::{open_directory, parse_relative, sensitive_path, ToolError, WorkspaceRegistry};
use manacode_core::LimitsHandle;
use nix::{
    fcntl::OFlag,
    sys::signal::{killpg, Signal},
    unistd::{pipe2, Pid},
};
use serde::Serialize;
use std::{
    ffi::OsStr,
    fs::File,
    future::Future,
    io,
    path::Path,
    process::Stdio,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex, PoisonError,
    },
    time::Duration,
};
use tokio::{io::AsyncReadExt, net::unix::pipe, process::Command, sync::Notify};

/// Maximum number of explicit command arguments.
const MAX_COMMAND_ARGS: usize = 256;
/// Maximum byte length of one command argument.
const MAX_COMMAND_ARG_BYTES: usize = 16 * 1024;
/// Maximum combined byte length of all command arguments.
const MAX_COMMAND_TOTAL_ARG_BYTES: usize = 128 * 1024;
/// Maximum byte length of an executable name or path.
const MAX_EXECUTABLE_BYTES: usize = 4096;
/// Fallback PATH used when the daemon environment has no usable PATH.
const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// Explicit privilege-escalation helpers rejected as direct executables.
const BLOCKED_EXECUTABLES: [&str; 5] = ["sudo", "su", "doas", "pkexec", "runuser"];
/// Environment variables retained from the daemon after scrubbing.
const SAFE_ENV_KEYS: [&str; 12] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "TZ",
    "TMPDIR",
    "RUSTUP_HOME",
    "CARGO_HOME",
];

/// Result of one bounded command execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommandResult {
    /// Exit code when the process exited normally.
    pub exit_code: Option<i32>,
    /// True only when the process exited normally with status zero.
    pub success: bool,
    /// Bounded combined stdout and stderr decoded as lossy UTF-8.
    pub output: String,
    /// True when additional combined output was discarded at the byte cap.
    pub truncated: bool,
    /// True when the command timeout stopped the process group.
    pub timed_out: bool,
    /// True when external cancellation stopped the process group.
    pub cancelled: bool,
    /// Wall-clock duration in milliseconds.
    pub duration_ms: u64,
}

pub(super) struct CommandGate {
    limits: LimitsHandle,
    active: AtomicUsize,
    changed: Notify,
}

impl CommandGate {
    pub(super) fn new(limits: LimitsHandle) -> Self {
        Self {
            limits,
            active: AtomicUsize::new(0),
            changed: Notify::new(),
        }
    }

    pub(super) fn notify_limits_changed(&self) {
        self.changed.notify_waiters();
    }

    fn try_acquire(self: &Arc<Self>) -> Option<CommandPermit> {
        loop {
            let active = self.active.load(Ordering::Acquire);
            if active >= self.limits.limits().command_workers as usize {
                return None;
            }
            if self
                .active
                .compare_exchange_weak(active, active + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Some(CommandPermit {
                    gate: Arc::clone(self),
                });
            }
        }
    }

    async fn acquire(self: &Arc<Self>) -> CommandPermit {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            // Register before re-checking capacity so a permit release or
            // limit increase cannot be missed between the check and await.
            notified.as_mut().enable();
            if let Some(permit) = self.try_acquire() {
                return permit;
            }
            notified.await;
        }
    }
}

pub(super) struct CommandPermit {
    gate: Arc<CommandGate>,
}

impl Drop for CommandPermit {
    fn drop(&mut self) {
        self.gate.active.fetch_sub(1, Ordering::AcqRel);
        self.gate.changed.notify_waiters();
    }
}

struct ProcessGroupGuard {
    pgid: Pid,
    armed: bool,
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = killpg(self.pgid, Signal::SIGKILL);
        }
    }
}

struct BoundedBuffer {
    bytes: Vec<u8>,
    limit: usize,
    truncated: bool,
}

impl BoundedBuffer {
    fn push(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        if self.bytes.len() >= self.limit {
            self.truncated = true;
            return;
        }
        let available = self.limit - self.bytes.len();
        if chunk.len() > available {
            self.bytes.extend_from_slice(&chunk[..available]);
            self.truncated = true;
        } else {
            self.bytes.extend_from_slice(chunk);
        }
    }
}

impl WorkspaceRegistry {
    /// Runs an explicit executable and argument array inside a workspace.
    ///
    /// The child is started directly (never through an implicit shell), with a
    /// workspace-relative descriptor-pinned cwd, a scrubbed environment, a
    /// bounded combined output buffer, and the configured command timeout.
    ///
    /// Commands execute with the daemon user's full privileges and are **not
    /// sandboxed**. A process group is used for timeout termination, but a
    /// command can deliberately escape that group or access anything the
    /// daemon user can access. This method must only be reached after explicit
    /// permission approval in a later runtime integration.
    pub async fn run_command(
        &self,
        workspace_id: &str,
        executable: &str,
        args: &[String],
        cwd: &str,
    ) -> Result<CommandResult, ToolError> {
        self.run_command_cancellable(workspace_id, executable, args, cwd, std::future::pending())
            .await
    }

    /// Runs a command with a cancellation future that stops its process group.
    ///
    /// Cancellation during startup or execution kills the child process group
    /// and returns a structured result with `cancelled: true`. Dropping the
    /// future also kills the process group through its drop guard.
    pub async fn run_command_cancellable<C: Future<Output = ()>>(
        &self,
        workspace_id: &str,
        executable: &str,
        args: &[String],
        cwd: &str,
        cancel: C,
    ) -> Result<CommandResult, ToolError> {
        validate_command(executable, args)?;
        let cwd_components = parse_relative(cwd, true)?;
        if sensitive_path(&cwd_components) {
            return Err(ToolError::Sensitive);
        }
        let root = self.pinned_root(workspace_id)?;
        let cwd_fd = open_directory(root.0, &cwd_components)?;
        let cwd_path = format!("/proc/self/fd/{}", cwd_fd.0);
        let started = std::time::Instant::now();
        tokio::pin!(cancel);
        let _permit = tokio::select! {
            biased;
            _ = &mut cancel => {
                return Ok(cancelled_command_result(started));
            }
            permit = self.command_gate.acquire() => permit,
        };
        let limits = self.snapshot_limits();
        let output_limit = limits.command_output_bytes as usize;
        let timeout_duration = Duration::from_millis(limits.command_timeout_ms as u64);

        let (read_end, write_end) = pipe2(OFlag::O_CLOEXEC).map_err(|_| ToolError::Io)?;
        let write_end_clone = write_end.try_clone().map_err(|_| ToolError::Io)?;
        let read_file = File::from(read_end);

        let shared = Arc::new(Mutex::new(BoundedBuffer {
            bytes: Vec::new(),
            limit: output_limit,
            truncated: false,
        }));
        let mut child = {
            let mut command = Command::new(executable);
            command
                .args(args)
                .current_dir(&cwd_path)
                .stdin(Stdio::null())
                .stdout(Stdio::from(write_end))
                .stderr(Stdio::from(write_end_clone))
                .process_group(0)
                .kill_on_drop(true);
            apply_scrubbed_environment(&mut command);
            command.spawn().map_err(|_| ToolError::CommandSpawn)?
        };
        drop(cwd_fd);
        let pid = child.id().ok_or(ToolError::Io)?;
        let pgid = Pid::from_raw(i32::try_from(pid).map_err(|_| ToolError::Io)?);
        let mut guard = ProcessGroupGuard { pgid, armed: true };
        let mut reader = tokio::spawn(read_combined_output(read_file, Arc::clone(&shared)));

        let deadline = tokio::time::Instant::now() + timeout_duration;
        let mut timed_out = false;
        let mut cancelled = false;
        let mut exit_code = None;
        let mut success = false;
        let status = tokio::select! {
            biased;
            _ = &mut cancel => {
                cancelled = true;
                None
            }
            result = tokio::time::timeout_at(deadline, child.wait()) => {
                match result {
                    Ok(Ok(status)) => Some(status),
                    Ok(Err(_)) => {
                        let _ = killpg(pgid, Signal::SIGKILL);
                        let _ = child.start_kill();
                        let reaped =
                            tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                        if matches!(reaped, Ok(Ok(_))) {
                            guard.armed = false;
                        }
                        finish_reader(&mut reader, Duration::from_millis(200)).await;
                        return Err(ToolError::Io);
                    }
                    Err(_) => {
                        timed_out = true;
                        None
                    }
                }
            }
        };
        if let Some(status) = status {
            // The child is already reaped; never signal the process group by
            // numeric id after this point because the id could be reused.
            guard.armed = false;
            success = status.success();
            exit_code = status.code();
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let drain_grace = remaining.min(Duration::from_millis(500));
            finish_reader(&mut reader, drain_grace).await;
        } else {
            // Kill the process group while the child is still unreaped so the
            // numeric pgid cannot have been recycled.
            let _ = killpg(pgid, Signal::SIGKILL);
            let _ = child.start_kill();
            let reaped = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            if matches!(reaped, Ok(Ok(_))) {
                guard.armed = false;
            }
            finish_reader(&mut reader, Duration::from_millis(500)).await;
        }

        let (bytes, truncated) = {
            let state = shared.lock().unwrap_or_else(PoisonError::into_inner);
            (state.bytes.clone(), state.truncated)
        };
        let duration_ms = elapsed_ms(started);
        Ok(CommandResult {
            exit_code,
            success,
            output: String::from_utf8_lossy(&bytes).into_owned(),
            truncated,
            timed_out,
            cancelled,
            duration_ms,
        })
    }
}

async fn finish_reader(reader: &mut tokio::task::JoinHandle<()>, grace: Duration) {
    if tokio::time::timeout(grace, &mut *reader).await.is_err() {
        reader.abort();
        let _ = (&mut *reader).await;
    }
}

fn elapsed_ms(started: std::time::Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn cancelled_command_result(started: std::time::Instant) -> CommandResult {
    CommandResult {
        exit_code: None,
        success: false,
        output: String::new(),
        truncated: false,
        timed_out: false,
        cancelled: true,
        duration_ms: elapsed_ms(started),
    }
}

fn validate_command(executable: &str, args: &[String]) -> Result<(), ToolError> {
    if executable.is_empty()
        || executable.len() > MAX_EXECUTABLE_BYTES
        || executable != executable.trim()
        || executable.chars().any(char::is_control)
    {
        return Err(ToolError::InvalidCommand);
    }
    let Some(name) = Path::new(executable).file_name().and_then(OsStr::to_str) else {
        return Err(ToolError::InvalidCommand);
    };
    if BLOCKED_EXECUTABLES
        .iter()
        .any(|blocked| name.eq_ignore_ascii_case(blocked))
    {
        return Err(ToolError::InvalidCommand);
    }
    if args.len() > MAX_COMMAND_ARGS {
        return Err(ToolError::InvalidCommand);
    }
    let mut total = 0usize;
    for arg in args {
        if arg.len() > MAX_COMMAND_ARG_BYTES || arg.contains('\0') {
            return Err(ToolError::InvalidCommand);
        }
        total = total
            .checked_add(arg.len())
            .ok_or(ToolError::InvalidCommand)?;
        if total > MAX_COMMAND_TOTAL_ARG_BYTES {
            return Err(ToolError::InvalidCommand);
        }
    }
    Ok(())
}

fn apply_scrubbed_environment(command: &mut Command) {
    command.env_clear();
    let mut has_path = false;
    for key in SAFE_ENV_KEYS {
        let Some(value) = std::env::var_os(key) else {
            continue;
        };
        if value.is_empty() || value.len() > 4096 {
            continue;
        }
        if key == "PATH" {
            has_path = true;
        }
        command.env(key, value);
    }
    if !has_path {
        command.env("PATH", DEFAULT_PATH);
    }
}

async fn read_combined_output(read_file: File, shared: Arc<Mutex<BoundedBuffer>>) {
    let Ok(mut receiver) = pipe::Receiver::from_file(read_file) else {
        return;
    };
    let mut buffer = [0u8; 8192];
    loop {
        match receiver.read(&mut buffer).await {
            Ok(0) => break,
            Ok(count) => {
                let mut state = shared.lock().unwrap_or_else(PoisonError::into_inner);
                state.push(&buffer[..count]);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use manacode_core::{LimitProfile, LimitsConfig, ResourceLimits};
    use nix::errno::Errno;
    use std::{
        fs,
        path::{Path, PathBuf},
        sync::atomic::{AtomicU64, Ordering},
        time::Instant,
    };

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("manacode-command-{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    fn fixture_with_limits(
        limits: ResourceLimits,
    ) -> (TempDir, WorkspaceRegistry, String, PathBuf) {
        let temp = TempDir::new();
        let root = temp.path().join("project");
        fs::create_dir_all(root.join("src/nested")).unwrap();
        fs::write(root.join("src/marker.txt"), "marker\n").unwrap();
        let registry = WorkspaceRegistry::with_limits(limits).unwrap();
        let id = registry.register(&root).unwrap().id;
        (temp, registry, id, root)
    }

    fn fixture() -> (TempDir, WorkspaceRegistry, String, PathBuf) {
        fixture_with_limits(ResourceLimits::default())
    }

    async fn wait_for_file(path: &Path) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while !path.exists() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {}",
                path.display()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn wait_until(condition: impl Fn() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while !condition() {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn process_gone(pid: Pid) -> bool {
        matches!(
            nix::sys::signal::kill(pid, Option::<Signal>::None),
            Err(Errno::ESRCH)
        )
    }

    #[tokio::test]
    async fn runs_explicit_program_in_pinned_cwd_with_scrubbed_environment() {
        let (_temp, registry, id, root) = fixture();

        let cwd_result = registry.run_command(&id, "pwd", &[], "src").await.unwrap();
        assert!(cwd_result.success);
        assert_eq!(cwd_result.exit_code, Some(0));
        assert!(!cwd_result.timed_out);
        assert!(!cwd_result.truncated);
        let printed = cwd_result.output.trim();
        let expected = fs::canonicalize(root.join("src")).unwrap();
        assert_eq!(Path::new(printed), expected);

        let echo = registry
            .run_command(
                &id,
                "echo",
                &args(&["literal;", "$(touch pwned)", "a b"]),
                ".",
            )
            .await
            .unwrap();
        assert_eq!(echo.output, "literal; $(touch pwned) a b\n");
        assert!(!root.join("pwned").exists());
        assert!(!root.join("src/pwned").exists());

        let env_output = registry.run_command(&id, "env", &[], ".").await.unwrap();
        assert!(env_output.success);
        let mut saw_path = false;
        for line in env_output.output.lines() {
            let Some((key, _)) = line.split_once('=') else {
                continue;
            };
            assert!(
                SAFE_ENV_KEYS.contains(&key),
                "unexpected environment variable leaked: {key}"
            );
            if key == "PATH" {
                saw_path = true;
            }
        }
        assert!(saw_path, "PATH must be present in scrubbed environment");
    }

    #[tokio::test]
    async fn combines_stdout_and_stderr_and_bounds_output_at_exact_limit() {
        let limits = ResourceLimits {
            command_output_bytes: 1024,
            ..ResourceLimits::default()
        };
        let (_temp, registry, id, _root) = fixture_with_limits(limits);

        let exact = registry
            .run_command(&id, "sh", &args(&["-c", "printf '%01024d' 0"]), ".")
            .await
            .unwrap();
        assert_eq!(exact.output.len(), 1024);
        assert!(!exact.truncated);
        assert!(exact.success);

        let over = registry
            .run_command(&id, "sh", &args(&["-c", "printf '%01025d' 0"]), ".")
            .await
            .unwrap();
        assert_eq!(over.output.len(), 1024);
        assert!(over.truncated);
        assert!(over.success);

        let combined = registry
            .run_command(&id, "sh", &args(&["-c", "printf out; printf err >&2"]), ".")
            .await
            .unwrap();
        assert!(combined.output.contains("out"));
        assert!(combined.output.contains("err"));
        assert!(!combined.truncated);

        let huge = registry
            .run_command(&id, "sh", &args(&["-c", "yes x | head -c 100000"]), ".")
            .await
            .unwrap();
        assert!(huge.success);
        assert_eq!(huge.output.len(), 1024);
        assert!(huge.truncated);
    }

    #[tokio::test]
    async fn bounds_post_exit_drain_when_descendant_keeps_pipe_open() {
        let (_temp, registry, id, _root) = fixture();
        let started = Instant::now();
        let result = registry
            .run_command(&id, "sh", &args(&["-c", "sleep 2 & echo leader-done"]), ".")
            .await
            .unwrap();
        let elapsed = started.elapsed();
        assert!(result.success);
        assert!(!result.timed_out);
        assert!(!result.cancelled);
        assert!(result.output.contains("leader-done"));
        assert!(elapsed >= Duration::from_millis(450));
        assert!(
            elapsed < Duration::from_millis(1500),
            "post-exit drain must not wait for a descendant holding the pipe: {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn reports_nonzero_exit_codes_without_treating_them_as_spawn_errors() {
        let (_temp, registry, id, _root) = fixture();
        let result = registry
            .run_command(&id, "sh", &args(&["-c", "exit 7"]), ".")
            .await
            .unwrap();
        assert_eq!(result.exit_code, Some(7));
        assert!(!result.success);
        assert!(!result.timed_out);
        assert!(!result.cancelled);
    }

    #[tokio::test]
    async fn rejects_invalid_commands_arguments_cwd_and_escalation() {
        let (temp, registry, id, _root) = fixture();
        let root = temp.path().join("project");
        for executable in [
            "",
            " ",
            "sudo",
            "/usr/bin/sudo",
            "su",
            "/bin/su",
            "doas",
            "pkexec",
            "runuser",
            "echo\n",
            "bad\0exe",
            "/",
        ] {
            assert!(
                matches!(
                    registry.run_command(&id, executable, &[], ".").await,
                    Err(ToolError::InvalidCommand)
                ),
                "executable {executable:?} must be rejected"
            );
        }
        assert!(matches!(
            registry
                .run_command(&id, "echo", &args(&["ok\0bad"]), ".")
                .await,
            Err(ToolError::InvalidCommand)
        ));
        assert!(matches!(
            registry
                .run_command(&id, "echo", &vec![String::new(); 257], ".")
                .await,
            Err(ToolError::InvalidCommand)
        ));
        assert!(matches!(
            registry
                .run_command(&id, "echo", &args(&[&"x".repeat(16 * 1024 + 1)]), ".")
                .await,
            Err(ToolError::InvalidCommand)
        ));
        assert!(matches!(
            registry.run_command(&id, &"x".repeat(4097), &[], ".").await,
            Err(ToolError::InvalidCommand)
        ));
        assert!(matches!(
            registry
                .run_command(&id, "manacode-command-does-not-exist", &[], ".")
                .await,
            Err(ToolError::CommandSpawn)
        ));
        for cwd in ["../outside", "/", "../", "src/../.."] {
            assert!(
                matches!(
                    registry.run_command(&id, "echo", &args(&["x"]), cwd).await,
                    Err(ToolError::InvalidPath)
                ),
                "cwd {cwd} must be rejected"
            );
        }
        assert!(matches!(
            registry
                .run_command(&id, "echo", &args(&["x"]), "missing-dir")
                .await,
            Err(ToolError::NotFound)
        ));
        assert!(matches!(
            registry
                .run_command(&id, "echo", &args(&["x"]), "src/marker.txt")
                .await,
            Err(ToolError::NotFound)
        ));
        assert!(matches!(
            registry
                .run_command(&id, "echo", &args(&["x"]), ".ssh")
                .await,
            Err(ToolError::Sensitive)
        ));
        assert!(matches!(
            registry
                .run_command("workspace-404", "echo", &args(&["x"]), ".")
                .await,
            Err(ToolError::InvalidWorkspace)
        ));

        let outside = temp.path().join("outside-dir");
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("escape-dir")).unwrap();
        assert!(matches!(
            registry
                .run_command(&id, "echo", &args(&["x"]), "escape-dir")
                .await,
            Err(ToolError::NotFound)
        ));
    }

    #[tokio::test]
    async fn times_out_and_kills_the_entire_process_group() {
        let limits = ResourceLimits {
            command_timeout_ms: 1000,
            ..ResourceLimits::default()
        };
        let (_temp, registry, id, _root) = fixture_with_limits(limits);
        let started = Instant::now();
        let result = registry
            .run_command(
                &id,
                "sh",
                &args(&["-c", "echo $$; sleep 30 & echo $!; wait"]),
                ".",
            )
            .await
            .unwrap();
        let elapsed = started.elapsed();
        assert!(result.timed_out);
        assert!(!result.cancelled);
        assert!(!result.success);
        assert_eq!(result.exit_code, None);
        assert!(elapsed >= Duration::from_millis(900));
        assert!(elapsed < Duration::from_secs(4));
        let pids: Vec<i32> = result
            .output
            .lines()
            .filter_map(|line| line.trim().parse::<i32>().ok())
            .collect();
        assert_eq!(pids.len(), 2, "missing pids in output: {:?}", result.output);
        for pid in pids {
            wait_until(|| process_gone(Pid::from_raw(pid))).await;
        }
    }

    #[tokio::test]
    async fn cancellation_kills_process_group_and_releases_worker_capacity() {
        let limits = ResourceLimits {
            command_workers: 1,
            ..ResourceLimits::default()
        };
        let (_temp, registry, id, root) = fixture_with_limits(limits);
        let registry = Arc::new(registry);
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
        let worker = Arc::clone(&registry);
        let workspace_id = id.clone();
        let command = tokio::spawn(async move {
            worker
                .run_command_cancellable(
                    &workspace_id,
                    "sh",
                    &args(&[
                        "-c",
                        "echo $$ > started.pid; sleep 30 & echo $! >> started.pid; wait",
                    ]),
                    ".",
                    async move {
                        let _ = cancel_rx.await;
                    },
                )
                .await
        });
        wait_for_file(&root.join("started.pid")).await;
        let pid_file = root.join("started.pid");
        wait_until(|| {
            fs::read_to_string(&pid_file)
                .map(|content| content.lines().count() >= 2)
                .unwrap_or(false)
        })
        .await;
        let pid_output = fs::read_to_string(&pid_file).unwrap();
        let pids: Vec<i32> = pid_output
            .lines()
            .filter_map(|line| line.trim().parse::<i32>().ok())
            .collect();
        assert_eq!(pids.len(), 2);

        cancel_tx.send(()).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(3), command)
            .await
            .expect("cancellation should complete promptly")
            .unwrap()
            .unwrap();
        assert!(result.cancelled);
        assert!(!result.timed_out);
        assert!(!result.success);
        for pid in pids {
            wait_until(|| process_gone(Pid::from_raw(pid))).await;
        }

        let follow_up = registry
            .run_command(&id, "echo", &args(&["released"]), ".")
            .await
            .unwrap();
        assert!(follow_up.success);
        assert_eq!(follow_up.output, "released\n");
    }

    #[tokio::test]
    async fn cancellation_while_queued_skips_spawn_and_releases_waiter() {
        let limits = ResourceLimits {
            command_workers: 1,
            ..ResourceLimits::default()
        };
        let (_temp, registry, id, root) = fixture_with_limits(limits);
        let registry = Arc::new(registry);
        let worker = Arc::clone(&registry);
        let first_id = id.clone();
        let first = tokio::spawn(async move {
            worker
                .run_command(
                    &first_id,
                    "sh",
                    &args(&[
                        "-c",
                        "touch active; while [ ! -e release ]; do sleep 0.02; done",
                    ]),
                    ".",
                )
                .await
        });
        wait_for_file(&root.join("active")).await;

        let started = Instant::now();
        let result = tokio::time::timeout(
            Duration::from_millis(500),
            registry.run_command_cancellable(
                &id,
                "sh",
                &args(&["-c", "touch skipped"]),
                ".",
                async {},
            ),
        )
        .await
        .expect("queued cancellation must not wait for a worker permit")
        .unwrap();
        assert!(result.cancelled);
        assert!(!result.timed_out);
        assert!(!result.success);
        assert_eq!(result.exit_code, None);
        assert!(result.output.is_empty());
        assert!(started.elapsed() < Duration::from_millis(500));
        assert!(!root.join("skipped").exists());

        fs::write(root.join("release"), "go").unwrap();
        assert!(first.await.unwrap().unwrap().success);
        let follow_up = registry
            .run_command(&id, "echo", &args(&["ok"]), ".")
            .await
            .unwrap();
        assert!(follow_up.success);
    }

    #[tokio::test]
    async fn command_worker_limit_bounds_concurrency_and_wakes_on_increase() {
        let limits = ResourceLimits {
            command_workers: 1,
            ..ResourceLimits::default()
        };
        let handle = LimitsHandle::from_limits(limits).unwrap();
        let temp = TempDir::new();
        let root = temp.path().join("project");
        fs::create_dir_all(&root).unwrap();
        let registry = Arc::new(WorkspaceRegistry::with_shared_limits(handle.clone()));
        let id = registry.register(&root).unwrap().id;

        let worker = Arc::clone(&registry);
        let first_id = id.clone();
        let first = tokio::spawn(async move {
            worker
                .run_command(
                    &first_id,
                    "sh",
                    &args(&[
                        "-c",
                        "touch started1; while [ ! -e go1 ]; do sleep 0.02; done",
                    ]),
                    ".",
                )
                .await
        });
        wait_for_file(&root.join("started1")).await;

        let worker = Arc::clone(&registry);
        let second_id = id.clone();
        let second = tokio::spawn(async move {
            worker
                .run_command(&second_id, "sh", &args(&["-c", "touch started2"]), ".")
                .await
        });
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            !root.join("started2").exists(),
            "second command must wait while the single worker is occupied"
        );

        let increased = ResourceLimits {
            command_workers: 2,
            ..limits
        };
        handle
            .replace(&LimitsConfig {
                profile: LimitProfile::Custom,
                custom: Some(increased),
            })
            .unwrap();
        registry.notify_limits_changed();
        wait_for_file(&root.join("started2")).await;
        assert!(root.join("started1").exists());

        fs::write(root.join("go1"), "go").unwrap();
        let first_result = first.await.unwrap().unwrap();
        let second_result = second.await.unwrap().unwrap();
        assert!(first_result.success);
        assert!(second_result.success);
    }

    #[tokio::test]
    async fn lowered_command_worker_limit_waits_until_active_work_drops() {
        let limits = ResourceLimits {
            command_workers: 2,
            ..ResourceLimits::default()
        };
        let handle = LimitsHandle::from_limits(limits).unwrap();
        let temp = TempDir::new();
        let root = temp.path().join("project");
        fs::create_dir_all(&root).unwrap();
        let registry = Arc::new(WorkspaceRegistry::with_shared_limits(handle.clone()));
        let id = registry.register(&root).unwrap().id;

        let spawn_waiter = |_name: &'static str, marker: &'static str, gate: &'static str| {
            let worker = Arc::clone(&registry);
            let workspace_id = id.clone();
            tokio::spawn(async move {
                worker
                    .run_command(
                        &workspace_id,
                        "sh",
                        &args(&[
                            "-c",
                            &format!("touch {marker}; while [ ! -e {gate} ]; do sleep 0.02; done"),
                        ]),
                        ".",
                    )
                    .await
            })
        };
        let first = spawn_waiter("first", "started1", "go1");
        let second = spawn_waiter("second", "started2", "go2");
        wait_for_file(&root.join("started1")).await;
        wait_for_file(&root.join("started2")).await;

        let lowered = ResourceLimits {
            command_workers: 1,
            ..limits
        };
        handle
            .replace(&LimitsConfig {
                profile: LimitProfile::Custom,
                custom: Some(lowered),
            })
            .unwrap();
        registry.notify_limits_changed();
        let third = spawn_waiter("third", "started3", "go3");
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(!root.join("started3").exists());

        fs::write(root.join("go1"), "go").unwrap();
        assert!(first.await.unwrap().unwrap().success);
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(
            !root.join("started3").exists(),
            "lowered limit still allows only one active command"
        );

        fs::write(root.join("go2"), "go").unwrap();
        assert!(second.await.unwrap().unwrap().success);
        wait_for_file(&root.join("started3")).await;
        fs::write(root.join("go3"), "go").unwrap();
        assert!(third.await.unwrap().unwrap().success);
    }
}
