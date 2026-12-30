#![cfg(unix)]

//! End-to-end tests for CLI communication over a temporary Unix socket.

use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

static NEXT_SOCKET_ID: AtomicU64 = AtomicU64::new(0);
const TEST_TIMEOUT: Duration = Duration::from_secs(15);

struct TestSocket {
    directory: PathBuf,
    path: PathBuf,
}

impl TestSocket {
    fn new() -> Self {
        let id = NEXT_SOCKET_ID.fetch_add(1, Ordering::Relaxed);
        let directory =
            std::env::temp_dir().join(format!("manacode-cli-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).expect("create temporary socket directory");
        Self {
            path: directory.join("daemon.sock"),
            directory,
        }
    }

    fn bind(&self) -> UnixListener {
        let listener = UnixListener::bind(&self.path).expect("bind temporary Unix socket");
        listener
            .set_nonblocking(true)
            .expect("make temporary listener nonblocking");
        listener
    }
}

impl Drop for TestSocket {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

fn run_cli(socket: &Path, arguments: &[&str]) -> Output {
    run_cli_with_input(socket, arguments, None)
}

fn run_cli_with_input(socket: &Path, arguments: &[&str], input: Option<&str>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_manacode-cli"));
    command
        .arg("--socket")
        .arg(socket)
        .args(arguments)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if input.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command.spawn().expect("start manacode-cli");
    if let Some(input) = input {
        let mut stdin = child.stdin.take().expect("piped stdin");
        stdin.write_all(input.as_bytes()).expect("write CLI stdin");
    }
    let deadline = Instant::now() + TEST_TIMEOUT;

    loop {
        if child.try_wait().expect("poll manacode-cli").is_some() {
            return child
                .wait_with_output()
                .expect("collect manacode-cli output");
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let output = child
                .wait_with_output()
                .expect("collect timed-out manacode-cli output");
            panic!(
                "manacode-cli exceeded test deadline; status: {}; stderr: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn spawn_server<F>(listener: UnixListener, handler: F) -> JoinHandle<()>
where
    F: FnOnce(&mut UnixStream) + Send + 'static,
{
    thread::spawn(move || {
        let mut stream = accept_with_timeout(&listener);
        let mut request = String::new();
        BufReader::new(stream.try_clone().expect("clone server stream"))
            .read_line(&mut request)
            .expect("read CLI request");
        let request: Value = serde_json::from_str(request.trim_end()).expect("parse CLI request");
        assert_eq!(request["jsonrpc"], "2.0");
        assert_eq!(request["id"], json!(1));
        assert_eq!(request["method"], "settings.list");
        handler(&mut stream);
    })
}

fn spawn_checked_server<F>(listener: UnixListener, check: F, response: Value) -> JoinHandle<()>
where
    F: FnOnce(&Value) + Send + 'static,
{
    thread::spawn(move || {
        let mut stream = accept_with_timeout(&listener);
        let mut request = String::new();
        BufReader::new(stream.try_clone().expect("clone server stream"))
            .read_line(&mut request)
            .expect("read CLI request");
        let request: Value = serde_json::from_str(request.trim_end()).expect("parse CLI request");
        assert_eq!(request["id"], json!(1));
        check(&request);
        let envelope = json!({"jsonrpc":"2.0","id":1,"result":response});
        stream
            .write_all(format!("{envelope}\n").as_bytes())
            .expect("write CLI response");
    })
}

fn accept_with_timeout(listener: &UnixListener) -> UnixStream {
    let deadline = Instant::now() + TEST_TIMEOUT;
    loop {
        match listener.accept() {
            Ok((stream, _)) => return stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    panic!("test server timed out waiting for CLI connection");
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("test server failed to accept CLI connection: {error}"),
        }
    }
}

fn assert_failure(output: &Output, message: &str) {
    assert!(
        !output.status.success(),
        "CLI unexpectedly succeeded; stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(message), "stderr: {stderr}");
}

#[test]
fn limits_show_and_profile_commands_send_expected_requests() {
    let defaults = serde_json::to_value(manacode_core::ResourceLimits::default()).unwrap();
    let balanced = json!({"profile":"balanced","limits":defaults,"custom":null});

    let socket = TestSocket::new();
    let listener = socket.bind();
    let response = balanced.clone();
    let server = spawn_checked_server(
        listener,
        |request| {
            assert_eq!(request["method"], "limits.get");
            assert_eq!(request["params"], json!({}));
        },
        response,
    );
    let output = run_cli(&socket.path, &["limits"]);
    server.join().expect("server thread");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("\"profile\": \"balanced\""));

    let socket = TestSocket::new();
    let listener = socket.bind();
    let low = json!({
        "profile":"low",
        "limits":serde_json::to_value(manacode_core::ResourceLimits::low()).unwrap(),
        "custom":null
    });
    let server = spawn_checked_server(
        listener,
        |request| {
            assert_eq!(request["method"], "limits.set");
            assert_eq!(request["params"], json!({"profile":"low"}));
        },
        low,
    );
    let output = run_cli(&socket.path, &["limits", "low"]);
    server.join().expect("server thread");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("\"profile\": \"low\""));

    let socket = TestSocket::new();
    let listener = socket.bind();
    let server = spawn_checked_server(
        listener,
        |request| {
            assert_eq!(request["method"], "limits.set");
            assert_eq!(request["params"], json!({"profile":"balanced"}));
        },
        balanced,
    );
    let output = run_cli(&socket.path, &["limits", "reset"]);
    server.join().expect("server thread");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("\"profile\": \"balanced\""));
}

#[test]
fn limits_custom_command_fetches_base_and_sends_full_custom_config() {
    let socket = TestSocket::new();
    let listener = socket.bind();
    let defaults = serde_json::to_value(manacode_core::ResourceLimits::default()).unwrap();
    let server = thread::spawn(move || {
        let mut first = accept_with_timeout(&listener);
        let mut request = String::new();
        BufReader::new(first.try_clone().unwrap())
            .read_line(&mut request)
            .unwrap();
        let request: Value = serde_json::from_str(request.trim_end()).unwrap();
        assert_eq!(request["method"], "limits.get");
        let status = json!({"jsonrpc":"2.0","id":1,"result":{"profile":"balanced","limits":defaults,"custom":null}});
        first.write_all(format!("{status}\n").as_bytes()).unwrap();

        let mut second = accept_with_timeout(&listener);
        let mut request = String::new();
        BufReader::new(second.try_clone().unwrap())
            .read_line(&mut request)
            .unwrap();
        let request: Value = serde_json::from_str(request.trim_end()).unwrap();
        assert_eq!(request["method"], "limits.set");
        assert_eq!(request["params"]["profile"], "custom");
        assert_eq!(request["params"]["custom"]["max_connections"], 7);
        assert_eq!(
            request["params"]["custom"]["max_file_bytes"],
            manacode_core::ResourceLimits::default().max_file_bytes
        );
        let result = json!({"jsonrpc":"2.0","id":1,"result":{"profile":"custom","limits":request["params"]["custom"],"custom":request["params"]["custom"]}});
        second.write_all(format!("{result}\n").as_bytes()).unwrap();
    });
    let output = run_cli(&socket.path, &["limits", "custom", "max_connections=7"]);
    server.join().expect("server thread");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("\"profile\": \"custom\""),
        "stdout: {stdout}"
    );
    assert!(
        stdout.contains("\"max_connections\": 7"),
        "stdout: {stdout}"
    );
}

#[test]
fn successful_settings_request_and_response() {
    let socket = TestSocket::new();
    let listener = socket.bind();
    let server = spawn_server(listener, |stream| {
        let _ = stream.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n");
    });

    let output = run_cli(&socket.path, &["settings", "list"]);
    server.join().expect("server thread");
    assert!(
        output.status.success(),
        "stdout: {}; stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("\"ok\""));
}

#[test]
fn daemon_json_rpc_error_is_reported() {
    let socket = TestSocket::new();
    let listener = socket.bind();
    let server = spawn_server(listener, |stream| {
        let _ = stream.write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":-32601,\"message\":\"Method not found\"}}\n",
        );
    });

    let output = run_cli(&socket.path, &["settings", "list"]);
    server.join().expect("server thread");
    assert_failure(&output, "daemon error -32601: Method not found");
}

#[test]
fn invalid_json_response_is_rejected() {
    let socket = TestSocket::new();
    let listener = socket.bind();
    let server = spawn_server(listener, |stream| {
        let _ = stream.write_all(b"not-json\n");
    });

    let output = run_cli(&socket.path, &["settings", "list"]);
    server.join().expect("server thread");
    assert_failure(&output, "malformed daemon response");
}

#[test]
fn wrong_response_id_is_rejected() {
    let socket = TestSocket::new();
    let listener = socket.bind();
    let server = spawn_server(listener, |stream| {
        let _ = stream.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":null}\n");
    });

    let output = run_cli(&socket.path, &["settings", "list"]);
    server.join().expect("server thread");
    assert_failure(&output, "id does not match");
}

#[test]
fn response_without_newline_is_rejected() {
    let socket = TestSocket::new();
    let listener = socket.bind();
    let server = spawn_server(listener, |stream| {
        let _ = stream.write_all(br#"{"jsonrpc":"2.0","id":1,"result":true}"#);
    });

    let output = run_cli(&socket.path, &["settings", "list"]);
    server.join().expect("server thread");
    assert_failure(&output, "not newline-terminated");
}

#[test]
fn oversized_response_is_rejected() {
    let socket = TestSocket::new();
    let listener = socket.bind();
    let server = spawn_server(listener, |stream| {
        let mut response = vec![b'x'; 1024 * 1024 + 1];
        response.push(b'\n');
        let _ = stream.write_all(&response);
    });

    let output = run_cli(&socket.path, &["settings", "list"]);
    server.join().expect("server thread");
    assert_failure(&output, "size limit");
}

#[test]
fn disconnect_before_response_is_rejected() {
    let socket = TestSocket::new();
    let listener = socket.bind();
    let server = spawn_server(listener, |_stream| {});

    let output = run_cli(&socket.path, &["settings", "list"]);
    server.join().expect("server thread");
    assert_failure(&output, "closed the connection");
}

#[test]
fn response_timeout_is_reported() {
    let socket = TestSocket::new();
    let listener = socket.bind();
    let (release_tx, release_rx) = mpsc::channel();
    let server = spawn_server(listener, move |_stream| {
        release_rx
            .recv_timeout(TEST_TIMEOUT)
            .expect("release server stream");
    });

    let started = Instant::now();
    let output = run_cli(&socket.path, &["settings", "list"]);
    release_tx.send(()).expect("release server stream");
    server.join().expect("server thread");
    assert_failure(&output, "timed out waiting for daemon response");
    assert!(started.elapsed() >= Duration::from_secs(10));
}

#[test]
fn permissions_and_audit_commands_send_expected_requests() {
    let socket = TestSocket::new();
    let listener = socket.bind();
    let server = spawn_checked_server(
        listener,
        |request| {
            assert_eq!(request["method"], "permissions.get");
            assert_eq!(request["params"], json!({}));
        },
        json!({"file_write":"ask","command":"deny"}),
    );
    let output = run_cli(&socket.path, &["permissions", "show"]);
    server.join().expect("server thread");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("\"command\": \"deny\""));

    let socket = TestSocket::new();
    let listener = socket.bind();
    let server = spawn_checked_server(
        listener,
        |request| {
            assert_eq!(request["method"], "permissions.set");
            assert_eq!(
                request["params"],
                json!({"file_write":"allow_session","command":"deny"})
            );
        },
        json!({"file_write":"allow_session","command":"deny"}),
    );
    let output = run_cli(
        &socket.path,
        &[
            "permissions",
            "set",
            "--file-write",
            "allow_session",
            "--command",
            "deny",
        ],
    );
    server.join().expect("server thread");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("allow_session"));

    let output = run_cli(
        &socket.path,
        &[
            "permissions",
            "set",
            "--file-write",
            "always",
            "--command",
            "deny",
        ],
    );
    assert_failure(&output, "invalid value");

    let socket = TestSocket::new();
    let listener = socket.bind();
    let server = spawn_checked_server(
        listener,
        |request| {
            assert_eq!(request["method"], "audit.list");
            assert_eq!(
                request["params"],
                json!({"session_id":"session-1","after_id":4,"limit":25})
            );
        },
        json!({"events":[],"next_after_id":4}),
    );
    let output = run_cli(
        &socket.path,
        &[
            "audit",
            "list",
            "--session-id",
            "session-1",
            "--after-id",
            "4",
            "--limit",
            "25",
        ],
    );
    server.join().expect("server thread");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("\"next_after_id\": 4"));
}

fn approval_test_prompt() -> Value {
    json!({
        "approval_id": "approval-cli",
        "session_id": "session-cli",
        "call_id": "call-cli",
        "tool": "filesystem.write",
        "category": "file_write",
        "workspace_id": "workspace-1",
        "request_hash": "hash-cli",
        "summary": "Write new.txt",
        "details": {"path": "new.txt", "content_bytes": 7},
        "unsandboxed_command": false,
        "timeout_ms": 5000
    })
}

#[test]
fn agent_run_streams_events_and_resolves_approval_on_same_connection() {
    let socket = TestSocket::new();
    let listener = socket.bind();
    let server = thread::spawn(move || {
        let mut stream = accept_with_timeout(&listener);
        let mut reader = BufReader::new(stream.try_clone().expect("clone server stream"));
        let mut line = String::new();
        reader.read_line(&mut line).expect("read agent request");
        let request: Value = serde_json::from_str(line.trim_end()).expect("parse request");
        assert_eq!(request["id"], 1);
        assert_eq!(request["method"], "agent.run");
        assert_eq!(
            request["params"],
            json!({
                "workspace_id":"workspace-1",
                "prompt":"write new.txt",
                "session_id":"session-cli"
            })
        );
        let prompt = approval_test_prompt();
        let send = |stream: &mut UnixStream, frame: Value| {
            stream
                .write_all(format!("{frame}\n").as_bytes())
                .expect("write agent frame");
            stream.flush().expect("flush agent frame");
        };
        send(
            &mut stream,
            json!({
                "jsonrpc":"2.0","method":"agent.event",
                "params":{"request_id":1,"event":{
                    "type":"session_started","session_id":"session-cli","workspace_id":"workspace-1"
                }}
            }),
        );
        send(
            &mut stream,
            json!({
                "jsonrpc":"2.0","method":"agent.event",
                "params":{"request_id":1,"event":{
                    "type":"approval_required","approval":prompt
                }}
            }),
        );
        let mut approval_line = String::new();
        reader
            .read_line(&mut approval_line)
            .expect("read approval response");
        let approval_response: Value =
            serde_json::from_str(approval_line.trim_end()).expect("parse approval response");
        assert_eq!(approval_response["id"], 2);
        assert_eq!(approval_response["method"], "approval.respond");
        assert_eq!(
            approval_response["params"],
            json!({
                "approval_id":"approval-cli",
                "request_hash":"hash-cli",
                "decision":"approve"
            })
        );
        send(
            &mut stream,
            json!({
                "jsonrpc":"2.0","id":2,
                "result":{"approval_id":"approval-cli","decision":"approve"}
            }),
        );
        for event in [
            json!({"type":"approval_resolved","approval_id":"approval-cli","decision":"approved"}),
            json!({"type":"tool_started","call_id":"call-cli","tool":"filesystem.write","category":"file_write"}),
            json!({"type":"tool_completed","call_id":"call-cli","tool":"filesystem.write","outcome":"ok","duration_ms":3}),
            json!({"type":"text_delta","content":"file written"}),
            json!({"type":"completed","session_id":"session-cli","steps":2}),
        ] {
            send(
                &mut stream,
                json!({
                    "jsonrpc":"2.0","method":"agent.event",
                    "params":{"request_id":1,"event":event}
                }),
            );
        }
        send(
            &mut stream,
            json!({
                "jsonrpc":"2.0","id":1,
                "result":{"done":true,"session_id":"session-cli","steps":2,"state":"completed"}
            }),
        );
    });
    let output = run_cli_with_input(
        &socket.path,
        &[
            "agent",
            "run",
            "--workspace-id",
            "workspace-1",
            "--prompt",
            "write new.txt",
            "--session-id",
            "session-cli",
        ],
        Some("y\n"),
    );
    server.join().expect("server thread");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Session session-cli started in workspace workspace-1"));
    assert!(stdout.contains("Approval required: Write new.txt"));
    assert!(stdout.contains("Tool filesystem.write started"));
    assert!(stdout.contains("Tool filesystem.write finished: ok"));
    assert!(stdout.contains("file written"));
    assert!(stdout.contains("Agent session-cli completed (2 step(s))"));
}

#[test]
fn agent_run_without_approval_input_defaults_to_deny_on_eof() {
    let socket = TestSocket::new();
    let listener = socket.bind();
    let server = thread::spawn(move || {
        let mut stream = accept_with_timeout(&listener);
        let mut reader = BufReader::new(stream.try_clone().expect("clone server stream"));
        let mut line = String::new();
        reader.read_line(&mut line).expect("read agent request");
        let send = |stream: &mut UnixStream, frame: Value| {
            stream
                .write_all(format!("{frame}\n").as_bytes())
                .expect("write agent frame");
            stream.flush().expect("flush agent frame");
        };
        send(
            &mut stream,
            json!({
                "jsonrpc":"2.0","method":"agent.event",
                "params":{"request_id":1,"event":{
                    "type":"approval_required","approval":approval_test_prompt()
                }}
            }),
        );
        let mut approval_line = String::new();
        reader
            .read_line(&mut approval_line)
            .expect("read approval response");
        let approval_response: Value =
            serde_json::from_str(approval_line.trim_end()).expect("parse approval response");
        assert_eq!(approval_response["params"]["decision"], "deny");
        send(
            &mut stream,
            json!({
                "jsonrpc":"2.0","id":2,
                "result":{"approval_id":"approval-cli","decision":"deny"}
            }),
        );
        send(
            &mut stream,
            json!({
                "jsonrpc":"2.0","method":"agent.event",
                "params":{"request_id":1,"event":{
                    "type":"tool_denied","call_id":"call-cli",
                    "tool":"filesystem.write","reason":"approval_denied"
                }}
            }),
        );
        send(
            &mut stream,
            json!({
                "jsonrpc":"2.0","id":1,
                "result":{"done":true,"session_id":"session-cli","steps":2,"state":"completed"}
            }),
        );
    });
    let output = run_cli_with_input(
        &socket.path,
        &[
            "agent",
            "run",
            "--workspace-id",
            "workspace-1",
            "--prompt",
            "write new.txt",
            "--approval",
            "deny",
        ],
        None,
    );
    server.join().expect("server thread");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("denied: approval_denied"));
    assert!(stdout.contains("Agent session-cli completed (2 step(s))"));

    // Without --approval and with EOF on stdin, the prompt must deny closed.
    let socket = TestSocket::new();
    let listener = socket.bind();
    let server = thread::spawn(move || {
        let mut stream = accept_with_timeout(&listener);
        let mut reader = BufReader::new(stream.try_clone().expect("clone server stream"));
        let mut line = String::new();
        reader.read_line(&mut line).expect("read agent request");
        let send = |stream: &mut UnixStream, frame: Value| {
            stream
                .write_all(format!("{frame}\n").as_bytes())
                .expect("write agent frame");
            stream.flush().expect("flush agent frame");
        };
        send(
            &mut stream,
            json!({
                "jsonrpc":"2.0","method":"agent.event",
                "params":{"request_id":1,"event":{
                    "type":"approval_required","approval":approval_test_prompt()
                }}
            }),
        );
        let mut approval_line = String::new();
        reader
            .read_line(&mut approval_line)
            .expect("read approval response");
        let approval_response: Value =
            serde_json::from_str(approval_line.trim_end()).expect("parse approval response");
        assert_eq!(approval_response["params"]["decision"], "deny");
        send(
            &mut stream,
            json!({
                "jsonrpc":"2.0","id":2,
                "result":{"approval_id":"approval-cli","decision":"deny"}
            }),
        );
        send(
            &mut stream,
            json!({
                "jsonrpc":"2.0","id":1,
                "result":{"done":true,"session_id":"session-cli","steps":1,"state":"completed"}
            }),
        );
    });
    let output = run_cli_with_input(
        &socket.path,
        &[
            "agent",
            "run",
            "--workspace-id",
            "workspace-1",
            "--prompt",
            "write new.txt",
        ],
        Some(""),
    );
    server.join().expect("server thread");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
