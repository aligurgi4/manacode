//! Smoke tests for the `manacoded` daemon executable.

use manacode_core::ResourceLimits;
use nix::{
    sys::signal::{kill, Signal::SIGTERM},
    unistd::Pid,
};
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::Duration,
};

fn rpc(socket: &Path, request: &Value) -> Value {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    serde_json::to_writer(&mut stream, request).unwrap();
    stream.write_all(b"\n").unwrap();
    let mut response = String::new();
    BufReader::new(stream).read_line(&mut response).unwrap();
    serde_json::from_str(&response).unwrap()
}

fn wait_for_daemon(socket: &Path) {
    for _ in 0..100 {
        if UnixStream::connect(socket).is_ok() {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("daemon did not create its socket");
}

fn test_root(prefix: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("manacoded-{prefix}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn start_daemon(socket: &Path, database: &Path, endpoint: Option<&str>) -> Child {
    let mut command = Command::new(env!("CARGO_BIN_EXE_manacoded"));
    command
        .env("MANACODE_SOCKET", socket)
        .env("MANACODE_DATABASE", database)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(endpoint) = endpoint {
        command.env("MANACODE_OLLAMA_ENDPOINT", endpoint);
    }
    let child = command.spawn().expect("failed to start manacoded");
    wait_for_daemon(socket);
    child
}

fn stop_daemon(mut child: Child) {
    kill(Pid::from_raw(child.id() as i32), SIGTERM).unwrap();
    child.wait().unwrap();
}

fn limits_request(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
}

fn read_mock_http_request(stream: &mut TcpStream) -> (String, Value) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut request_line = String::new();
    reader.read_line(&mut request_line).unwrap();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line).unwrap();
        assert!(read > 0, "HTTP request headers ended unexpectedly");
        if line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap();
            }
        }
    }
    let mut body = vec![0_u8; content_length];
    reader.read_exact(&mut body).unwrap();
    let body = serde_json::from_slice(&body).unwrap();
    (request_line, body)
}

fn start_chunked_stream(stream: &mut TcpStream) {
    stream
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
        )
        .unwrap();
    stream.flush().unwrap();
}

fn write_http_chunk(stream: &mut TcpStream, data: &[u8]) {
    write!(stream, "{:x}\r\n", data.len()).unwrap();
    stream.write_all(data).unwrap();
    stream.write_all(b"\r\n").unwrap();
    stream.flush().unwrap();
}

fn finish_chunked_stream(stream: &mut TcpStream) {
    let _ = stream.write_all(b"0\r\n\r\n");
    let _ = stream.flush();
}

fn ndjson_body(lines: &[Value]) -> String {
    let mut body = String::new();
    for line in lines {
        body.push_str(&serde_json::to_string(line).unwrap());
        body.push('\n');
    }
    body
}

fn send_json_frame(stream: &mut UnixStream, frame: &Value) {
    serde_json::to_writer(&mut *stream, frame).unwrap();
    stream.write_all(b"\n").unwrap();
    stream.flush().unwrap();
}

fn read_json_frame(reader: &mut BufReader<UnixStream>) -> Value {
    let mut line = String::new();
    let read = reader.read_line(&mut line).unwrap();
    assert!(
        read > 0,
        "daemon closed the connection before a frame arrived"
    );
    serde_json::from_str(&line).unwrap()
}

#[test]
fn daemon_persists_settings_through_its_socket() {
    let root = std::env::temp_dir().join(format!("manacoded-smoke-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let socket = root.join("daemon.sock");
    let database = root.join("settings.sqlite3");
    let mut child = Command::new(env!("CARGO_BIN_EXE_manacoded"))
        .env("MANACODE_SOCKET", &socket)
        .env("MANACODE_DATABASE", &database)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to start manacoded");
    let mut stream = None;
    for _ in 0..100 {
        if let Ok(connection) = UnixStream::connect(&socket) {
            stream = Some(connection);
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    drop(stream.expect("daemon did not create its socket"));
    assert_eq!(
        std::fs::metadata(&root).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let second = Command::new(env!("CARGO_BIN_EXE_manacoded"))
        .env("MANACODE_SOCKET", &socket)
        .env("MANACODE_DATABASE", &database)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("failed to start second daemon");
    assert!(
        !second.success(),
        "second daemon must not replace the active socket"
    );

    let mut oversized = UnixStream::connect(&socket).unwrap();
    oversized.write_all(&vec![b'x'; 1024 * 1024 + 1]).unwrap();
    oversized.write_all(b"\n").unwrap();
    let mut oversized_response = String::new();
    BufReader::new(oversized)
        .read_line(&mut oversized_response)
        .unwrap();
    assert!(oversized_response.contains("Request line too large"));

    let mut stream = UnixStream::connect(&socket).unwrap();
    stream.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"settings.set\",\"params\":{\"key\":\"smoke\",\"value\":true}}\n").unwrap();
    let mut response = String::new();
    BufReader::new(stream).read_line(&mut response).unwrap();
    assert!(response.contains("\"result\""), "response: {response}");
    kill(Pid::from_raw(child.id() as i32), SIGTERM).unwrap();
    child.wait().unwrap();
    assert!(
        !socket.exists(),
        "daemon should remove its socket on graceful shutdown"
    );

    // Simulate a process crash that left the filesystem socket behind.
    drop(UnixListener::bind(&socket).unwrap());
    let mut restarted = Command::new(env!("CARGO_BIN_EXE_manacoded"))
        .env("MANACODE_SOCKET", &socket)
        .env("MANACODE_DATABASE", &database)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to restart manacoded");
    let restarted_socket = (0..100).find_map(|_| {
        UnixStream::connect(&socket).ok().or_else(|| {
            thread::sleep(Duration::from_millis(20));
            None
        })
    });
    assert!(
        restarted_socket.is_some(),
        "daemon did not recover the stale socket"
    );
    drop(restarted_socket);
    kill(Pid::from_raw(restarted.id() as i32), SIGTERM).unwrap();
    restarted.wait().unwrap();
    assert!(
        !socket.exists(),
        "restarted daemon should clean up its socket"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn slow_ollama_chat_does_not_block_settings_requests() {
    let root = std::env::temp_dir().join(format!("manacoded-concurrency-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let socket = root.join("daemon.sock");
    let database = root.join("settings.sqlite3");

    let http = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", http.local_addr().unwrap());
    let (request_tx, request_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let mock = thread::spawn(move || {
        let (mut stream, _) = http.accept().unwrap();
        let mut first_line = String::new();
        BufReader::new(stream.try_clone().unwrap())
            .read_line(&mut first_line)
            .unwrap();
        request_tx.send(first_line).unwrap();
        release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let body = br#"{"message":{"role":"assistant","content":"done"},"done":true}"#;
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
        stream.write_all(body).unwrap();
    });

    let mut child = Command::new(env!("CARGO_BIN_EXE_manacoded"))
        .env("MANACODE_SOCKET", &socket)
        .env("MANACODE_DATABASE", &database)
        .env("MANACODE_OLLAMA_ENDPOINT", endpoint)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start manacoded");
    for _ in 0..100 {
        if UnixStream::connect(&socket).is_ok() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(socket.exists(), "daemon did not create its socket");

    let selected = rpc(
        &socket,
        &serde_json::json!({"jsonrpc":"2.0","id":1,"method":"ollama.select_model","params":{"model":"test-model"}}),
    );
    assert_eq!(selected["result"]["model"], "test-model");
    let mut stream = UnixStream::connect(&socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    serde_json::to_writer(
        &mut stream,
        &serde_json::json!({"jsonrpc":"2.0","id":2,"method":"ollama.chat","params":{"messages":[{"role":"user","content":"wait"}]}}),
    )
    .unwrap();
    stream.write_all(b"\n").unwrap();
    assert!(request_rx
        .recv_timeout(Duration::from_secs(3))
        .unwrap()
        .starts_with("POST /api/chat "));

    serde_json::to_writer(
        &mut stream,
        &serde_json::json!({"jsonrpc":"2.0","id":3,"method":"settings.list","params":{}}),
    )
    .unwrap();
    stream.write_all(b"\n").unwrap();
    let started = std::time::Instant::now();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut settings_line = String::new();
    reader.read_line(&mut settings_line).unwrap();
    let settings: Value = serde_json::from_str(&settings_line).unwrap();
    assert!(
        settings.get("result").is_some(),
        "settings response: {settings}"
    );
    assert_eq!(
        settings["id"], 3,
        "Settings should complete while chat is pending"
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "settings was delayed by Ollama chat"
    );

    release_tx.send(()).unwrap();
    let mut chat_line = String::new();
    reader.read_line(&mut chat_line).unwrap();
    let chat: Value = serde_json::from_str(&chat_line).unwrap();
    assert_eq!(chat["id"], 2);
    assert_eq!(chat["result"]["content"], "done");
    mock.join().unwrap();
    kill(Pid::from_raw(child.id() as i32), SIGTERM).unwrap();
    child.wait().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn daemon_exposes_read_only_workspace_tools_over_ipc() {
    let root = std::env::temp_dir().join(format!("manacoded-tools-{}", std::process::id()));
    let workspace = root.join("workspace");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(workspace.join("src/nested")).unwrap();
    std::fs::create_dir_all(workspace.join("target")).unwrap();
    std::fs::write(
        workspace.join("Cargo.toml"),
        "[package]\nname='ipc-fixture'\n",
    )
    .unwrap();
    std::fs::write(
        workspace.join("src/lib.rs"),
        "pub fn searched_marker() {}\n",
    )
    .unwrap();
    std::fs::write(workspace.join("src/nested/data.txt"), "searched_marker\n").unwrap();
    std::fs::write(workspace.join("target/ignored.rs"), "searched_marker\n").unwrap();
    std::fs::write(workspace.join(".env"), "API_TOKEN=not-for-display\n").unwrap();
    std::fs::write(root.join("outside.txt"), "not-for-display\n").unwrap();
    std::os::unix::fs::symlink(root.join("outside.txt"), workspace.join("escape.txt")).unwrap();
    let socket = root.join("daemon.sock");
    let database = root.join("settings.sqlite3");
    let mut child = Command::new(env!("CARGO_BIN_EXE_manacoded"))
        .env("MANACODE_SOCKET", &socket)
        .env("MANACODE_DATABASE", &database)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start manacoded");
    for _ in 0..100 {
        if UnixStream::connect(&socket).is_ok() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(socket.exists(), "daemon did not create its socket");

    let registered = rpc(
        &socket,
        &serde_json::json!({
            "jsonrpc":"2.0", "id":1, "method":"workspace.register", "params":{"root":workspace}
        }),
    );
    let workspace_id = registered["result"]["id"].as_str().expect("workspace id");
    let listed = rpc(
        &socket,
        &serde_json::json!({
            "jsonrpc":"2.0", "id":2, "method":"filesystem.list",
            "params":{"workspace_id":workspace_id,"recursive":true,"max_depth":4,"max_entries":100}
        }),
    );
    assert!(listed["result"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| entry["path"] == "src/nested/data.txt"));
    assert!(!listed["result"]["entries"].to_string().contains("target/"));
    assert!(listed["result"]["metadata"].is_object());
    assert_eq!(listed["result"]["metadata"]["complete"], true);
    let read = rpc(
        &socket,
        &serde_json::json!({
            "jsonrpc":"2.0", "id":3, "method":"filesystem.read",
            "params":{"workspace_id":workspace_id,"path":"src/lib.rs"}
        }),
    );
    assert!(read["result"]["content"]
        .as_str()
        .unwrap()
        .contains("searched_marker"));
    for (id, path, expected_code) in [
        (6, "../outside.txt", -32012),
        (7, "escape.txt", -32013),
        (8, ".env", -32017),
    ] {
        let rejected = rpc(
            &socket,
            &serde_json::json!({
                "jsonrpc":"2.0", "id":id, "method":"filesystem.read",
                "params":{"workspace_id":workspace_id,"path":path}
            }),
        );
        assert_eq!(
            rejected["error"]["code"], expected_code,
            "unexpected error for {path}: {rejected}"
        );
    }
    let searched = rpc(
        &socket,
        &serde_json::json!({
            "jsonrpc":"2.0", "id":4, "method":"filesystem.search",
            "params":{"workspace_id":workspace_id,"query":"searched_marker","max_results":10}
        }),
    );
    assert!(searched["result"]["matches"]
        .as_array()
        .unwrap()
        .iter()
        .all(|item| !item["path"].as_str().unwrap().starts_with("target/")));
    assert!(searched["result"]["metadata"].is_object());
    let hidden = rpc(
        &socket,
        &serde_json::json!({
            "jsonrpc":"2.0", "id":9, "method":"filesystem.search",
            "params":{"workspace_id":workspace_id,"query":"not-for-display","max_results":10}
        }),
    );
    assert!(hidden["result"]["matches"].as_array().unwrap().is_empty());
    assert!(!hidden.to_string().contains("API_TOKEN"));
    let detected = rpc(
        &socket,
        &serde_json::json!({
            "jsonrpc":"2.0", "id":5, "method":"project.detect", "params":{"workspace_id":workspace_id}
        }),
    );
    assert_eq!(detected["result"]["project_types"][0], "rust-cargo");
    assert!(detected["result"]["metadata"].is_object());

    kill(Pid::from_raw(child.id() as i32), SIGTERM).unwrap();
    child.wait().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn daemon_enforces_connection_capacity() {
    let root = std::env::temp_dir().join(format!("manacoded-connections-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let socket = root.join("daemon.sock");
    let database = root.join("settings.sqlite3");
    let mut child = Command::new(env!("CARGO_BIN_EXE_manacoded"))
        .env("MANACODE_SOCKET", &socket)
        .env("MANACODE_DATABASE", &database)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start manacoded");
    wait_for_daemon(&socket);
    thread::sleep(Duration::from_millis(100));

    let mut connections = Vec::new();
    for id in 0..16 {
        let mut stream = UnixStream::connect(&socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .write_all(
                format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":{},\"method\":\"settings.list\",\"params\":{{}}}}\n",
                    id + 1
                )
                .as_bytes(),
            )
            .unwrap();
        let mut response = String::new();
        BufReader::new(stream.try_clone().unwrap())
            .read_line(&mut response)
            .unwrap();
        let response: Value = serde_json::from_str(&response).unwrap();
        assert!(response["result"].is_array(), "response: {response}");
        connections.push(stream);
    }
    let overflow = UnixStream::connect(&socket).unwrap();
    overflow
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut rejection = String::new();
    BufReader::new(overflow).read_line(&mut rejection).unwrap();
    let rejection: Value = serde_json::from_str(&rejection).unwrap();
    assert_eq!(rejection["error"]["code"], -32097);

    drop(connections);
    kill(Pid::from_raw(child.id() as i32), SIGTERM).unwrap();
    child.wait().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn daemon_enforces_per_client_in_flight_request_limit() {
    let root = std::env::temp_dir().join(format!("manacoded-inflight-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let socket = root.join("daemon.sock");
    let database = root.join("settings.sqlite3");
    let stalled = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", stalled.local_addr().unwrap());
    let mut child = Command::new(env!("CARGO_BIN_EXE_manacoded"))
        .env("MANACODE_SOCKET", &socket)
        .env("MANACODE_DATABASE", &database)
        .env("MANACODE_OLLAMA_ENDPOINT", endpoint)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start manacoded");
    wait_for_daemon(&socket);
    let selected = rpc(
        &socket,
        &serde_json::json!({
            "jsonrpc":"2.0","id":1,"method":"ollama.select_model","params":{"model":"test-model"}
        }),
    );
    assert_eq!(selected["result"]["model"], "test-model");

    let mut stream = UnixStream::connect(&socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    for id in 2..=10 {
        serde_json::to_writer(
            &mut stream,
            &serde_json::json!({
                "jsonrpc":"2.0","id":id,"method":"ollama.chat",
                "params":{"messages":[{"role":"user","content":"wait"}]}
            }),
        )
        .unwrap();
        stream.write_all(b"\n").unwrap();
    }
    let mut response = String::new();
    BufReader::new(stream.try_clone().unwrap())
        .read_line(&mut response)
        .unwrap();
    let response: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(response["error"]["code"], -32096, "response: {response}");
    assert_eq!(response["error"]["data"]["kind"], "client_in_flight_limit");

    drop(stream);
    drop(stalled);
    kill(Pid::from_raw(child.id() as i32), SIGTERM).unwrap();
    child.wait().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn daemon_enforces_global_request_capacity() {
    let root = std::env::temp_dir().join(format!("manacoded-capacity-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let socket = root.join("daemon.sock");
    let database = root.join("settings.sqlite3");
    let stalled = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", stalled.local_addr().unwrap());
    let mut child = Command::new(env!("CARGO_BIN_EXE_manacoded"))
        .env("MANACODE_SOCKET", &socket)
        .env("MANACODE_DATABASE", &database)
        .env("MANACODE_OLLAMA_ENDPOINT", endpoint)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start manacoded");
    wait_for_daemon(&socket);
    let selected = rpc(
        &socket,
        &serde_json::json!({
            "jsonrpc":"2.0","id":1,"method":"ollama.select_model","params":{"model":"test-model"}
        }),
    );
    assert_eq!(selected["result"]["model"], "test-model");

    let mut first = UnixStream::connect(&socket).unwrap();
    first
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    for id in 2..=9 {
        serde_json::to_writer(
            &mut first,
            &serde_json::json!({
                "jsonrpc":"2.0","id":id,"method":"ollama.chat",
                "params":{"messages":[{"role":"user","content":"wait"}]}
            }),
        )
        .unwrap();
        first.write_all(b"\n").unwrap();
    }
    thread::sleep(Duration::from_millis(300));

    let mut second = UnixStream::connect(&socket).unwrap();
    second
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    for id in 10..=13 {
        serde_json::to_writer(
            &mut second,
            &serde_json::json!({
                "jsonrpc":"2.0","id":id,"method":"ollama.chat",
                "params":{"messages":[{"role":"user","content":"wait"}]}
            }),
        )
        .unwrap();
        second.write_all(b"\n").unwrap();
    }
    thread::sleep(Duration::from_millis(300));
    serde_json::to_writer(
        &mut second,
        &serde_json::json!({
            "jsonrpc":"2.0","id":14,"method":"settings.list","params":{}
        }),
    )
    .unwrap();
    second.write_all(b"\n").unwrap();
    let mut response = String::new();
    BufReader::new(second.try_clone().unwrap())
        .read_line(&mut response)
        .unwrap();
    let response: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(response["id"], 14, "response: {response}");
    assert_eq!(response["error"]["code"], -32096, "response: {response}");
    assert_eq!(response["error"]["data"]["kind"], "daemon_request_capacity");

    drop(first);
    drop(second);
    drop(stalled);
    kill(Pid::from_raw(child.id() as i32), SIGTERM).unwrap();
    child.wait().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn daemon_bounds_response_size() {
    let root = std::env::temp_dir().join(format!("manacoded-response-{}", std::process::id()));
    let workspace = root.join("workspace");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("big.txt"), vec![b'"'; 1024 * 1024]).unwrap();
    let socket = root.join("daemon.sock");
    let database = root.join("settings.sqlite3");
    let mut child = Command::new(env!("CARGO_BIN_EXE_manacoded"))
        .env("MANACODE_SOCKET", &socket)
        .env("MANACODE_DATABASE", &database)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start manacoded");
    wait_for_daemon(&socket);
    let registered = rpc(
        &socket,
        &serde_json::json!({
            "jsonrpc":"2.0","id":1,"method":"workspace.register","params":{"root":workspace}
        }),
    );
    let workspace_id = registered["result"]["id"].as_str().expect("workspace id");
    let response = rpc(
        &socket,
        &serde_json::json!({
            "jsonrpc":"2.0","id":2,"method":"filesystem.read",
            "params":{"workspace_id":workspace_id,"path":"big.txt"}
        }),
    );
    assert_eq!(response["error"]["code"], -32099, "response: {response}");
    assert_eq!(
        response["error"]["message"],
        "Response exceeded configured size limit"
    );

    kill(Pid::from_raw(child.id() as i32), SIGTERM).unwrap();
    child.wait().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn daemon_persists_limits_profiles_and_rejects_invalid_updates() {
    let root = test_root("limits-persist");
    let socket = root.join("daemon.sock");
    let database = root.join("settings.sqlite3");
    let child = start_daemon(&socket, &database, None);

    let initial = rpc(&socket, &limits_request(1, "limits.get", json!({})));
    assert_eq!(initial["result"]["profile"], "balanced");
    assert_eq!(
        initial["result"]["limits"],
        json!(ResourceLimits::default())
    );
    assert_eq!(initial["result"]["custom"], Value::Null);

    let low = rpc(
        &socket,
        &limits_request(2, "limits.set", json!({"profile":"low"})),
    );
    assert_eq!(low["result"]["profile"], "low");
    assert_eq!(low["result"]["limits"], json!(ResourceLimits::low()));
    assert_eq!(low["result"]["custom"], Value::Null);

    let invalid_custom = ResourceLimits {
        max_connections: 65,
        ..ResourceLimits::low()
    };
    for (id, params, expected) in [
        (3, json!({"profile":"custom"}), "custom profile requires"),
        (
            4,
            json!({"profile":"custom","custom":invalid_custom}),
            "Invalid limits",
        ),
        (
            5,
            json!({"profile":"custom","custom":{"max_connections":4}}),
            "Invalid custom limits",
        ),
        (6, json!({"profile":"unknown"}), "profile must be"),
        (
            7,
            json!({"profile":"high","custom":ResourceLimits::default()}),
            "custom values are only valid",
        ),
    ] {
        let response = rpc(&socket, &limits_request(id, "limits.set", params));
        assert_eq!(
            response["error"]["code"], -32602,
            "unexpected response: {response}"
        );
        let message = response["error"]["message"].as_str().unwrap_or_default();
        assert!(
            message.contains(expected),
            "expected {expected:?} in {message:?}"
        );
    }
    let still_low = rpc(&socket, &limits_request(8, "limits.get", json!({})));
    assert_eq!(still_low["result"]["profile"], "low");
    assert_eq!(still_low["result"]["limits"], json!(ResourceLimits::low()));

    let custom = ResourceLimits {
        max_connections: 6,
        max_file_bytes: 512 * 1024,
        ordinary_workers: 2,
        ordinary_queue: 4,
        ..ResourceLimits::low()
    };
    let set_custom = rpc(
        &socket,
        &limits_request(9, "limits.set", json!({"profile":"custom","custom":custom})),
    );
    assert_eq!(set_custom["result"]["profile"], "custom");
    assert_eq!(set_custom["result"]["limits"], json!(custom));
    assert_eq!(set_custom["result"]["custom"], json!(custom));

    stop_daemon(child);
    assert!(!socket.exists());

    let child = start_daemon(&socket, &database, None);
    let persisted = rpc(&socket, &limits_request(10, "limits.get", json!({})));
    assert_eq!(persisted["result"]["profile"], "custom");
    assert_eq!(persisted["result"]["limits"], json!(custom));
    assert_eq!(persisted["result"]["custom"], json!(custom));

    let high = rpc(
        &socket,
        &limits_request(11, "limits.set", json!({"profile":"high"})),
    );
    assert_eq!(high["result"]["profile"], "high");
    assert_eq!(high["result"]["limits"], json!(ResourceLimits::high()));
    assert_eq!(high["result"]["custom"], Value::Null);

    let balanced = rpc(
        &socket,
        &limits_request(12, "limits.set", json!({"profile":"balanced"})),
    );
    assert_eq!(balanced["result"]["profile"], "balanced");
    assert_eq!(
        balanced["result"]["limits"],
        json!(ResourceLimits::default())
    );

    stop_daemon(child);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn daemon_runtime_limit_updates_keep_inflight_requests_and_apply_to_new_work() {
    let root = test_root("limits-runtime");
    let socket = root.join("daemon.sock");
    let database = root.join("settings.sqlite3");

    let http = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", http.local_addr().unwrap());
    let (request_tx, request_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let mock = thread::spawn(move || {
        let (mut stream, _) = http.accept().unwrap();
        let mut first_line = String::new();
        BufReader::new(stream.try_clone().unwrap())
            .read_line(&mut first_line)
            .unwrap();
        request_tx.send(first_line).unwrap();
        release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let body = br#"{"message":{"role":"assistant","content":"done"},"done":true}"#;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .unwrap();
        stream.write_all(body).unwrap();
    });

    let child = start_daemon(&socket, &database, Some(&endpoint));
    let selected = rpc(
        &socket,
        &json!({"jsonrpc":"2.0","id":1,"method":"ollama.select_model","params":{"model":"test-model"}}),
    );
    assert_eq!(selected["result"]["model"], "test-model");

    let mut stream = UnixStream::connect(&socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    serde_json::to_writer(
        &mut stream,
        &json!({"jsonrpc":"2.0","id":2,"method":"ollama.chat","params":{"messages":[{"role":"user","content":"wait"}]}}),
    )
    .unwrap();
    stream.write_all(b"\n").unwrap();
    assert!(request_rx
        .recv_timeout(Duration::from_secs(3))
        .unwrap()
        .starts_with("POST /api/chat "));

    let custom = ResourceLimits {
        max_requests_per_client: 1,
        ordinary_workers: 1,
        ordinary_queue: 0,
        ..ResourceLimits::default()
    };
    let updated = rpc(
        &socket,
        &limits_request(3, "limits.set", json!({"profile":"custom","custom":custom})),
    );
    assert_eq!(updated["result"]["profile"], "custom");
    assert_eq!(updated["result"]["limits"], json!(custom));

    let overloaded = rpc(&socket, &limits_request(4, "limits.get", json!({})));
    assert_eq!(
        overloaded["error"]["code"], -32096,
        "response: {overloaded}"
    );
    assert_eq!(
        overloaded["error"]["data"]["kind"],
        "daemon_request_capacity"
    );
    let settings_overloaded = rpc(&socket, &limits_request(5, "settings.list", json!({})));
    assert_eq!(
        settings_overloaded["error"]["code"], -32096,
        "response: {settings_overloaded}"
    );
    assert_eq!(
        settings_overloaded["error"]["data"]["kind"],
        "daemon_request_capacity"
    );

    release_tx.send(()).unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut chat_line = String::new();
    reader.read_line(&mut chat_line).unwrap();
    let chat: Value = serde_json::from_str(&chat_line).unwrap();
    assert_eq!(chat["id"], 2);
    assert_eq!(chat["result"]["content"], "done");
    mock.join().unwrap();

    let status = rpc(&socket, &limits_request(6, "limits.get", json!({})));
    assert_eq!(status["result"]["profile"], "custom");
    assert_eq!(status["result"]["limits"], json!(custom));
    let after = rpc(&socket, &limits_request(7, "settings.list", json!({})));
    assert!(after["result"].is_array(), "response: {after}");

    stop_daemon(child);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn daemon_runtime_limit_updates_apply_to_tools_without_weakening_checks() {
    let root = test_root("limits-tools");
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("bounded.txt"), "a".repeat(5000)).unwrap();
    std::fs::write(workspace.join(".env"), "API_TOKEN=not-for-display\n").unwrap();
    std::fs::write(root.join("outside.txt"), "not-for-display\n").unwrap();
    std::os::unix::fs::symlink(root.join("outside.txt"), workspace.join("escape.txt")).unwrap();
    let socket = root.join("daemon.sock");
    let database = root.join("settings.sqlite3");
    let child = start_daemon(&socket, &database, None);

    let registered = rpc(
        &socket,
        &json!({"jsonrpc":"2.0","id":1,"method":"workspace.register","params":{"root":workspace}}),
    );
    let workspace_id = registered["result"]["id"].as_str().expect("workspace id");
    let initial = rpc(
        &socket,
        &json!({"jsonrpc":"2.0","id":2,"method":"filesystem.read","params":{"workspace_id":workspace_id,"path":"bounded.txt"}}),
    );
    assert_eq!(initial["result"]["content"].as_str().unwrap().len(), 5000);

    let smaller = ResourceLimits {
        max_file_bytes: 4096,
        ..ResourceLimits::default()
    };
    let updated = rpc(
        &socket,
        &limits_request(
            3,
            "limits.set",
            json!({"profile":"custom","custom":smaller}),
        ),
    );
    assert_eq!(updated["result"]["limits"], json!(smaller));
    let limited = rpc(
        &socket,
        &json!({"jsonrpc":"2.0","id":4,"method":"filesystem.read","params":{"workspace_id":workspace_id,"path":"bounded.txt"}}),
    );
    assert_eq!(limited["error"]["code"], -32015, "response: {limited}");
    assert!(limited["error"]["message"]
        .as_str()
        .unwrap()
        .contains("4096"));

    for (id, path, code) in [
        (5, ".env", -32017),
        (6, "../outside.txt", -32012),
        (7, "escape.txt", -32013),
    ] {
        let rejected = rpc(
            &socket,
            &json!({"jsonrpc":"2.0","id":id,"method":"filesystem.read","params":{"workspace_id":workspace_id,"path":path}}),
        );
        assert_eq!(rejected["error"]["code"], code, "path {path}: {rejected}");
    }

    let larger = ResourceLimits {
        max_file_bytes: 8192,
        ..smaller
    };
    let updated = rpc(
        &socket,
        &limits_request(8, "limits.set", json!({"profile":"custom","custom":larger})),
    );
    assert_eq!(updated["result"]["limits"], json!(larger));
    let allowed = rpc(
        &socket,
        &json!({"jsonrpc":"2.0","id":9,"method":"filesystem.read","params":{"workspace_id":workspace_id,"path":"bounded.txt"}}),
    );
    assert_eq!(allowed["result"]["content"].as_str().unwrap().len(), 5000);

    stop_daemon(child);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn daemon_handles_concurrent_requests_during_limit_updates() {
    let root = test_root("limits-concurrent");
    let socket = root.join("daemon.sock");
    let database = root.join("settings.sqlite3");
    let child = start_daemon(&socket, &database, None);

    let config_a = ResourceLimits {
        max_connections: 64,
        max_requests_per_client: 32,
        ordinary_workers: 16,
        ordinary_queue: 64,
        max_file_bytes: 4096,
        max_list_entries: 100,
        ..ResourceLimits::default()
    };
    let config_b = ResourceLimits {
        max_file_bytes: 8192,
        max_list_entries: 200,
        filesystem_workers: 8,
        ..config_a
    };
    let initial = rpc(
        &socket,
        &limits_request(
            1,
            "limits.set",
            json!({"profile":"custom","custom":config_a}),
        ),
    );
    assert_eq!(initial["result"]["limits"], json!(config_a));

    let config_socket = socket.clone();
    let config_thread = thread::spawn(move || {
        for iteration in 0..10u64 {
            let config = if iteration % 2 == 0 {
                config_b
            } else {
                config_a
            };
            let response = rpc(
                &config_socket,
                &limits_request(
                    iteration + 10,
                    "limits.set",
                    json!({"profile":"custom","custom":config}),
                ),
            );
            assert_eq!(
                response["result"]["profile"], "custom",
                "response: {response}"
            );
            assert_eq!(response["result"]["limits"], json!(config));
            let status = rpc(
                &config_socket,
                &limits_request(iteration + 100, "limits.get", json!({})),
            );
            let effective = status["result"]["limits"].clone();
            assert!(
                effective == json!(config_a) || effective == json!(config_b),
                "torn limits snapshot: {effective}"
            );
            assert_eq!(status["result"]["custom"], effective);
        }
    });
    let workers: Vec<_> = (0..4u64)
        .map(|worker| {
            let socket = socket.clone();
            thread::spawn(move || {
                for iteration in 0..10u64 {
                    let settings = rpc(
                        &socket,
                        &limits_request(1000 + iteration, "settings.list", json!({})),
                    );
                    assert!(
                        settings["result"].is_array(),
                        "settings response: {settings}"
                    );
                    let status = rpc(
                        &socket,
                        &limits_request(2000 + iteration, "limits.get", json!({})),
                    );
                    assert_eq!(
                        status["result"]["profile"], "custom",
                        "worker {worker}: {status}"
                    );
                    let effective = status["result"]["limits"].clone();
                    assert!(
                        effective == json!(config_a) || effective == json!(config_b),
                        "inconsistent snapshot: {effective}"
                    );
                    assert_eq!(status["result"]["custom"], effective);
                }
            })
        })
        .collect();

    config_thread.join().unwrap();
    for worker in workers {
        worker.join().unwrap();
    }

    let balanced = rpc(
        &socket,
        &limits_request(9000, "limits.set", json!({"profile":"balanced"})),
    );
    assert_eq!(balanced["result"]["profile"], "balanced");
    assert_eq!(
        balanced["result"]["limits"],
        json!(ResourceLimits::default())
    );

    stop_daemon(child);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn streaming_chat_forwards_deltas_before_model_completion() {
    let root = test_root("stream-before-done");
    let socket = root.join("daemon.sock");
    let database = root.join("settings.sqlite3");
    let http = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", http.local_addr().unwrap());
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let mock = thread::spawn(move || {
        let (mut stream, _) = http.accept().unwrap();
        let (request_line, body) = read_mock_http_request(&mut stream);
        assert!(
            request_line.starts_with("POST /api/chat "),
            "{request_line}"
        );
        assert_eq!(body["model"], "test-model");
        assert_eq!(body["stream"], true);
        start_chunked_stream(&mut stream);
        write_http_chunk(
            &mut stream,
            b"{\"message\":{\"role\":\"assistant\",\"content\":\"Hel\"},\"done\":false}\n",
        );
        let released = release_rx.recv_timeout(Duration::from_secs(5)).is_ok();
        if released {
            write_http_chunk(
                &mut stream,
                b"{\"message\":{\"role\":\"assistant\",\"content\":\"lo \"},\"done\":false}\n{\"message\":{\"role\":\"assistant\",\"content\":\"world\"},\"done\":true}\n",
            );
        }
        finish_chunked_stream(&mut stream);
        released
    });

    let child = start_daemon(&socket, &database, Some(&endpoint));
    let selected = rpc(
        &socket,
        &limits_request(1, "ollama.select_model", json!({"model":"test-model"})),
    );
    assert_eq!(selected["result"]["model"], "test-model");

    let mut client = UnixStream::connect(&socket).unwrap();
    client
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    send_json_frame(
        &mut client,
        &json!({
            "jsonrpc":"2.0","id":7,"method":"ollama.chat.stream",
            "params":{"messages":[{"role":"user","content":"hi"}]}
        }),
    );
    let mut reader = BufReader::new(client.try_clone().unwrap());
    reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let first = read_json_frame(&mut reader);
    assert_eq!(
        first["method"],
        manacode_ipc::CHAT_STREAM_DELTA_METHOD,
        "frame: {first}"
    );
    assert_eq!(first["params"]["request_id"], 7);
    assert_eq!(first["params"]["content"], "Hel");
    // The mock Ollama server is still gated on `release_rx` here, so
    // receiving this delta proves forwarding happens before completion.
    release_tx.send(()).unwrap();
    let second = read_json_frame(&mut reader);
    assert_eq!(second["method"], manacode_ipc::CHAT_STREAM_DELTA_METHOD);
    assert_eq!(second["params"]["content"], "lo ");
    let third = read_json_frame(&mut reader);
    assert_eq!(third["method"], manacode_ipc::CHAT_STREAM_DELTA_METHOD);
    assert_eq!(third["params"]["content"], "world");
    let final_frame = read_json_frame(&mut reader);
    assert_eq!(final_frame["jsonrpc"], "2.0");
    assert_eq!(final_frame["id"], 7);
    assert_eq!(final_frame["result"], json!({"done":true}));
    assert!(final_frame.get("error").is_none());

    // The stream shares the connection with ordinary multiplexed requests.
    send_json_frame(&mut client, &limits_request(8, "settings.list", json!({})));
    let settings = read_json_frame(&mut reader);
    assert_eq!(settings["id"], 8);
    assert!(settings["result"].is_array(), "settings: {settings}");

    let released = mock.join().unwrap();
    drop(reader);
    drop(client);
    stop_daemon(child);
    assert!(
        released,
        "daemon did not deliver the first delta before model completion"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn streaming_chat_forwards_tool_call_notifications() {
    let root = test_root("stream-tools");
    let socket = root.join("daemon.sock");
    let database = root.join("settings.sqlite3");
    let http = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", http.local_addr().unwrap());
    let mock = thread::spawn(move || {
        let (mut stream, _) = http.accept().unwrap();
        let (_, body) = read_mock_http_request(&mut stream);
        assert_eq!(body["stream"], true);
        assert_eq!(body["tools"][0]["function"]["name"], "filesystem.read");
        let body = ndjson_body(&[
            json!({"message":{"role":"assistant","content":"checking "},"done":false}),
            json!({
                "message":{
                    "role":"assistant",
                    "content":"",
                    "tool_calls":[{
                        "id":"call_1",
                        "function":{
                            "name":"filesystem.read",
                            "arguments":"{\"workspace_id\":\"w\",\"path\":\"a\"}"
                        }
                    }]
                },
                "done":true
            }),
        ]);
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .unwrap();
        stream.write_all(body.as_bytes()).unwrap();
        stream.flush().unwrap();
    });

    let child = start_daemon(&socket, &database, Some(&endpoint));
    assert_eq!(
        rpc(
            &socket,
            &limits_request(1, "ollama.select_model", json!({"model":"test-model"})),
        )["result"]["model"],
        "test-model"
    );
    let mut client = UnixStream::connect(&socket).unwrap();
    send_json_frame(
        &mut client,
        &json!({
            "jsonrpc":"2.0","id":11,"method":"ollama.chat.stream",
            "params":{
                "messages":[{"role":"user","content":"inspect"}],
                "tools":[{
                    "name":"filesystem.read",
                    "description":"Read a file.",
                    "parameters":{"type":"object"}
                }]
            }
        }),
    );
    let mut reader = BufReader::new(client.try_clone().unwrap());
    reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let delta = read_json_frame(&mut reader);
    assert_eq!(delta["method"], manacode_ipc::CHAT_STREAM_DELTA_METHOD);
    assert_eq!(delta["params"]["content"], "checking ");
    let tool_calls = read_json_frame(&mut reader);
    assert_eq!(
        tool_calls["method"],
        manacode_ipc::CHAT_STREAM_TOOL_CALLS_METHOD,
        "frame: {tool_calls}"
    );
    assert_eq!(tool_calls["params"]["request_id"], 11);
    assert_eq!(tool_calls["params"]["tool_calls"][0]["id"], "call_1");
    assert_eq!(
        tool_calls["params"]["tool_calls"][0]["name"],
        "filesystem.read"
    );
    assert_eq!(
        tool_calls["params"]["tool_calls"][0]["arguments"],
        json!({"workspace_id":"w","path":"a"})
    );
    let final_frame = read_json_frame(&mut reader);
    assert_eq!(final_frame["id"], 11);
    assert_eq!(final_frame["result"], json!({"done":true}));

    mock.join().unwrap();
    stop_daemon(child);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn streaming_chat_reports_incomplete_provider_streams_after_partial_output() {
    let root = test_root("stream-incomplete");
    let socket = root.join("daemon.sock");
    let database = root.join("settings.sqlite3");
    let http = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", http.local_addr().unwrap());
    let mock = thread::spawn(move || {
        let (mut stream, _) = http.accept().unwrap();
        let (_, body) = read_mock_http_request(&mut stream);
        assert_eq!(body["stream"], true);
        let body = ndjson_body(&[json!({
            "message":{"role":"assistant","content":"partial"},
            "done":false
        })]);
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .unwrap();
        stream.write_all(body.as_bytes()).unwrap();
        stream.flush().unwrap();
    });

    let child = start_daemon(&socket, &database, Some(&endpoint));
    assert_eq!(
        rpc(
            &socket,
            &limits_request(1, "ollama.select_model", json!({"model":"test-model"})),
        )["result"]["model"],
        "test-model"
    );
    let mut client = UnixStream::connect(&socket).unwrap();
    send_json_frame(
        &mut client,
        &json!({
            "jsonrpc":"2.0","id":13,"method":"ollama.chat.stream",
            "params":{"messages":[{"role":"user","content":"hi"}]}
        }),
    );
    let mut reader = BufReader::new(client.try_clone().unwrap());
    reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let delta = read_json_frame(&mut reader);
    assert_eq!(delta["method"], manacode_ipc::CHAT_STREAM_DELTA_METHOD);
    assert_eq!(delta["params"]["content"], "partial");
    let error = read_json_frame(&mut reader);
    assert_eq!(error["id"], 13);
    assert_eq!(error["error"]["code"], -32004);
    assert_eq!(error["error"]["message"], "Ollama returned invalid data");
    assert!(error.get("result").is_none());

    mock.join().unwrap();
    stop_daemon(child);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn streaming_chat_client_disconnect_closes_the_provider_stream() {
    let root = test_root("stream-disconnect");
    let socket = root.join("daemon.sock");
    let database = root.join("settings.sqlite3");
    let http = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", http.local_addr().unwrap());
    let mock = thread::spawn(move || {
        let (mut stream, _) = http.accept().unwrap();
        let (_, body) = read_mock_http_request(&mut stream);
        assert_eq!(body["stream"], true);
        start_chunked_stream(&mut stream);
        write_http_chunk(
            &mut stream,
            b"{\"message\":{\"role\":\"assistant\",\"content\":\"Hel\"},\"done\":false}\n",
        );
        stream
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
        let mut buffer = [0_u8; 64];
        match stream.read(&mut buffer) {
            Ok(0) => true,
            Ok(_) => false,
            Err(error) => !matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ),
        }
    });

    let child = start_daemon(&socket, &database, Some(&endpoint));
    assert_eq!(
        rpc(
            &socket,
            &limits_request(1, "ollama.select_model", json!({"model":"test-model"})),
        )["result"]["model"],
        "test-model"
    );
    let mut client = UnixStream::connect(&socket).unwrap();
    send_json_frame(
        &mut client,
        &json!({
            "jsonrpc":"2.0","id":15,"method":"ollama.chat.stream",
            "params":{"messages":[{"role":"user","content":"hi"}]}
        }),
    );
    let mut reader = BufReader::new(client.try_clone().unwrap());
    reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let delta = read_json_frame(&mut reader);
    assert_eq!(delta["params"]["content"], "Hel");

    drop(reader);
    drop(client);
    let closed = mock.join().unwrap();
    stop_daemon(child);
    assert!(
        closed,
        "client disconnect did not close the provider HTTP stream"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn streaming_chat_client_disconnect_before_first_event_closes_the_provider_stream() {
    let root = test_root("stream-disconnect-before-event");
    let socket = root.join("daemon.sock");
    let database = root.join("settings.sqlite3");
    let http = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", http.local_addr().unwrap());
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let mock = thread::spawn(move || {
        let (mut stream, _) = http.accept().unwrap();
        let (_, body) = read_mock_http_request(&mut stream);
        assert_eq!(body["stream"], true);
        start_chunked_stream(&mut stream);
        started_tx.send(()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
        let mut buffer = [0_u8; 64];
        match stream.read(&mut buffer) {
            Ok(0) => true,
            Ok(_) => false,
            Err(error) => !matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ),
        }
    });

    let child = start_daemon(&socket, &database, Some(&endpoint));
    assert_eq!(
        rpc(
            &socket,
            &limits_request(1, "ollama.select_model", json!({"model":"test-model"})),
        )["result"]["model"],
        "test-model"
    );
    let mut client = UnixStream::connect(&socket).unwrap();
    send_json_frame(
        &mut client,
        &json!({
            "jsonrpc":"2.0","id":16,"method":"ollama.chat.stream",
            "params":{"messages":[{"role":"user","content":"hi"}]}
        }),
    );
    started_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("provider stream did not start");
    drop(client);

    let closed = mock.join().unwrap();
    stop_daemon(child);
    assert!(
        closed,
        "client disconnect did not close the provider HTTP stream before the first event"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn streaming_chat_enforces_the_cumulative_response_size_limit() {
    let root = test_root("stream-size-limit");
    let socket = root.join("daemon.sock");
    let database = root.join("settings.sqlite3");
    let http = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", http.local_addr().unwrap());
    let mock = thread::spawn(move || {
        let (mut stream, _) = http.accept().unwrap();
        let (_, body) = read_mock_http_request(&mut stream);
        assert_eq!(body["stream"], true);
        let mut lines: Vec<Value> = (0..10)
            .map(|_| {
                json!({
                    "message":{"role":"assistant","content":"a".repeat(1000)},
                    "done":false
                })
            })
            .collect();
        lines.push(json!({"message":{"role":"assistant","content":""},"done":true}));
        let body = ndjson_body(&lines);
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(header.as_bytes());
        let _ = stream.write_all(body.as_bytes());
        let _ = stream.flush();
    });

    let child = start_daemon(&socket, &database, Some(&endpoint));
    let custom = ResourceLimits {
        max_response_bytes: 4096,
        ..ResourceLimits::default()
    };
    let updated = rpc(
        &socket,
        &limits_request(2, "limits.set", json!({"profile":"custom","custom":custom})),
    );
    assert_eq!(
        updated["result"]["limits"]["max_response_bytes"],
        json!(4096),
        "limits response: {updated}"
    );
    assert_eq!(
        rpc(
            &socket,
            &limits_request(1, "ollama.select_model", json!({"model":"test-model"})),
        )["result"]["model"],
        "test-model"
    );

    let mut client = UnixStream::connect(&socket).unwrap();
    send_json_frame(
        &mut client,
        &json!({
            "jsonrpc":"2.0","id":21,"method":"ollama.chat.stream",
            "params":{"messages":[{"role":"user","content":"hi"}]}
        }),
    );
    let mut reader = BufReader::new(client.try_clone().unwrap());
    reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut total_bytes = 0usize;
    let mut delta_count = 0usize;
    let final_frame = loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line).unwrap();
        assert!(read > 0, "stream ended without a terminal frame");
        total_bytes += read;
        let frame: Value = serde_json::from_str(&line).unwrap();
        if frame.get("method").is_some() {
            assert_eq!(frame["method"], manacode_ipc::CHAT_STREAM_DELTA_METHOD);
            delta_count += 1;
        } else {
            break frame;
        }
    };
    assert!(
        (1..10).contains(&delta_count),
        "unexpected delta count: {delta_count}"
    );
    assert_eq!(final_frame["id"], 21);
    assert_eq!(final_frame["error"]["code"], -32099);
    assert!(final_frame["error"]["message"]
        .as_str()
        .unwrap()
        .contains("size limit"));
    assert!(final_frame.get("result").is_none());
    assert!(
        total_bytes <= 4096,
        "stream wrote {total_bytes} bytes past the configured 4096-byte limit"
    );

    mock.join().unwrap();
    stop_daemon(child);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn streaming_chat_timeout_aborts_the_provider_stream_after_partial_output() {
    let root = test_root("stream-timeout");
    let socket = root.join("daemon.sock");
    let database = root.join("settings.sqlite3");
    let http = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", http.local_addr().unwrap());
    let mock = thread::spawn(move || {
        let (mut stream, _) = http.accept().unwrap();
        let (_, body) = read_mock_http_request(&mut stream);
        assert_eq!(body["stream"], true);
        start_chunked_stream(&mut stream);
        write_http_chunk(
            &mut stream,
            b"{\"message\":{\"role\":\"assistant\",\"content\":\"partial\"},\"done\":false}\n",
        );
        stream
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
        let mut buffer = [0_u8; 64];
        match stream.read(&mut buffer) {
            Ok(0) => true,
            Ok(_) => false,
            Err(error) => !matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ),
        }
    });

    let child = start_daemon(&socket, &database, Some(&endpoint));
    let custom = ResourceLimits {
        request_timeout_ms: 1_000,
        ..ResourceLimits::default()
    };
    let updated = rpc(
        &socket,
        &limits_request(2, "limits.set", json!({"profile":"custom","custom":custom})),
    );
    assert_eq!(updated["result"]["limits"]["request_timeout_ms"], 1_000);
    assert_eq!(
        rpc(
            &socket,
            &limits_request(1, "ollama.select_model", json!({"model":"test-model"})),
        )["result"]["model"],
        "test-model"
    );

    let mut client = UnixStream::connect(&socket).unwrap();
    send_json_frame(
        &mut client,
        &json!({
            "jsonrpc":"2.0","id":31,"method":"ollama.chat.stream",
            "params":{"messages":[{"role":"user","content":"hi"}]}
        }),
    );
    let mut reader = BufReader::new(client.try_clone().unwrap());
    reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let delta = read_json_frame(&mut reader);
    assert_eq!(delta["method"], manacode_ipc::CHAT_STREAM_DELTA_METHOD);
    assert_eq!(delta["params"]["content"], "partial");
    let timeout = read_json_frame(&mut reader);
    assert_eq!(timeout["id"], 31);
    assert_eq!(timeout["error"]["code"], -32098);
    assert_eq!(timeout["error"]["message"], "Request execution timed out");
    assert!(timeout.get("result").is_none());

    let closed = mock.join().unwrap();
    stop_daemon(child);
    assert!(
        closed,
        "daemon request timeout did not close the provider HTTP stream"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn agent_runtime_streams_tools_enforces_approvals_and_audits_over_ipc() {
    let root = test_root("agent-ipc");
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("hello.txt"), "smoke hello\n").unwrap();
    let socket = root.join("daemon.sock");
    let database = root.join("settings.sqlite3");

    let http = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", http.local_addr().unwrap());
    let responses = vec![
        json!({
            "message":{
                "role":"assistant",
                "content":"",
                "tool_calls":[{
                    "id":"read-1",
                    "function":{"name":"filesystem.read","arguments":{"path":"hello.txt"}}
                }]
            },
            "done":true
        }),
        json!({
            "message":{"role":"assistant","content":"Read hello.txt successfully"},
            "done":true
        }),
        json!({
            "message":{
                "role":"assistant",
                "content":"",
                "tool_calls":[{
                    "id":"write-1",
                    "function":{
                        "name":"filesystem.write",
                        "arguments":{"path":"approved.txt","content":"approved-content-marker"}
                    }
                }]
            },
            "done":true
        }),
        json!({
            "message":{"role":"assistant","content":"Write complete"},
            "done":true
        }),
        json!({
            "message":{
                "role":"assistant",
                "content":"",
                "tool_calls":[{
                    "id":"forged-1",
                    "function":{
                        "name":"filesystem.read",
                        "arguments":{"path":"hello.txt","workspace_id":"workspace-forged"}
                    }
                }]
            },
            "done":true
        }),
    ];
    let mock = thread::spawn(move || {
        let mut observed = Vec::new();
        for response in responses {
            let (mut stream, _) = http.accept().unwrap();
            let (request_line, body) = read_mock_http_request(&mut stream);
            assert!(
                request_line.starts_with("POST /api/chat "),
                "{request_line}"
            );
            assert_eq!(body["stream"], false, "agent planner must be non-streaming");
            observed.push(body);
            let payload = response.to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            )
            .unwrap();
            stream.write_all(payload.as_bytes()).unwrap();
            stream.flush().unwrap();
        }
        observed
    });

    let child = start_daemon(&socket, &database, Some(&endpoint));
    let selected = rpc(
        &socket,
        &limits_request(1, "ollama.select_model", json!({"model":"test-model"})),
    );
    assert_eq!(selected["result"]["model"], "test-model");
    let registered = rpc(
        &socket,
        &limits_request(2, "workspace.register", json!({"root":workspace})),
    );
    let workspace_id = registered["result"]["id"]
        .as_str()
        .expect("workspace identifier")
        .to_owned();

    // Read-only tool loop: streamed events, tool result, and terminal summary.
    let mut read_client = UnixStream::connect(&socket).unwrap();
    read_client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    read_client
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    send_json_frame(
        &mut read_client,
        &json!({
            "jsonrpc":"2.0","id":11,"method":"agent.run",
            "params":{
                "workspace_id":workspace_id,
                "prompt":"read hello.txt",
                "session_id":"smoke-read"
            }
        }),
    );
    let mut read_reader = BufReader::new(read_client.try_clone().unwrap());
    read_reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut read_events = Vec::new();
    let read_terminal = loop {
        let frame = read_json_frame(&mut read_reader);
        if frame.get("method") == Some(&json!("agent.event")) {
            assert_eq!(frame["params"]["request_id"], 11);
            read_events.push(frame["params"]["event"].clone());
        } else {
            break frame;
        }
    };
    assert_eq!(read_terminal["id"], 11, "terminal: {read_terminal}");
    assert_eq!(
        read_terminal["result"],
        json!({
            "done":true,"session_id":"smoke-read","steps":2,"state":"completed"
        })
    );
    assert!(read_events.iter().any(|event| {
        event["type"] == "tool_completed"
            && event["tool"] == "filesystem.read"
            && event["outcome"] == "ok"
    }));
    assert!(read_events.iter().any(|event| {
        event["type"] == "text_delta" && event["content"] == "Read hello.txt successfully"
    }));
    let read_audit = rpc(
        &socket,
        &limits_request(3, "audit.list", json!({"session_id":"smoke-read"})),
    );
    let read_audit_events = read_audit["result"]["events"].as_array().unwrap();
    assert!(read_audit_events
        .iter()
        .any(|event| { event["action"] == "tool.call" && event["outcome"] == "authorized" }));
    assert!(read_audit_events
        .iter()
        .any(|event| { event["action"] == "tool.result" && event["outcome"] == "ok" }));
    assert!(!read_audit_events
        .iter()
        .any(|event| event["action"] == "approval.request"));

    let permissions = rpc(&socket, &limits_request(4, "permissions.get", json!({})));
    assert_eq!(
        permissions["result"],
        json!({"file_write":"ask","command":"ask"})
    );

    // Mutating tool: local approval is bound to the exact prompt and connection.
    let marker = "approved-content-marker";
    let mut write_client = UnixStream::connect(&socket).unwrap();
    write_client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write_client
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    send_json_frame(
        &mut write_client,
        &json!({
            "jsonrpc":"2.0","id":12,"method":"agent.run",
            "params":{
                "workspace_id":workspace_id,
                "prompt":"write approved.txt",
                "session_id":"smoke-write"
            }
        }),
    );
    let mut write_reader = BufReader::new(write_client.try_clone().unwrap());
    write_reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut write_events = Vec::new();
    let prompt = loop {
        let frame = read_json_frame(&mut write_reader);
        let Some(event) = frame
            .get("method")
            .filter(|method| *method == &json!("agent.event"))
            .map(|_| frame["params"]["event"].clone())
        else {
            panic!("agent run ended before approval prompt: {frame}");
        };
        write_events.push(event.clone());
        if event["type"] == "approval_required" {
            break event["approval"].clone();
        }
    };
    assert_eq!(prompt["tool"], "filesystem.write");
    assert_eq!(prompt["category"], "file_write");
    assert_eq!(prompt["workspace_id"], workspace_id);
    assert!(!prompt.to_string().contains(marker));
    assert!(!workspace.join("approved.txt").exists());

    let cross_connection = rpc(
        &socket,
        &json!({
            "jsonrpc":"2.0","id":20,"method":"approval.respond",
            "params":{
                "approval_id":prompt["approval_id"],
                "request_hash":prompt["request_hash"],
                "decision":"approve"
            }
        }),
    );
    assert_eq!(cross_connection["error"]["code"], -32063);
    assert_eq!(
        cross_connection["error"]["data"]["kind"],
        "approval_owner_mismatch"
    );
    assert!(!workspace.join("approved.txt").exists());

    send_json_frame(
        &mut write_client,
        &json!({
            "jsonrpc":"2.0","id":21,"method":"approval.respond",
            "params":{
                "approval_id":prompt["approval_id"],
                "request_hash":prompt["request_hash"],
                "decision":"approve"
            }
        }),
    );
    let mut approval_response = None;
    let write_terminal = loop {
        let frame = read_json_frame(&mut write_reader);
        if frame.get("method") == Some(&json!("agent.event")) {
            assert_eq!(frame["params"]["request_id"], 12);
            write_events.push(frame["params"]["event"].clone());
        } else if frame["id"] == 21 {
            approval_response = Some(frame);
        } else {
            break frame;
        }
    };
    assert_eq!(
        approval_response.unwrap()["result"],
        json!({
            "approval_id":prompt["approval_id"],
            "decision":"approve"
        })
    );
    assert_eq!(write_terminal["id"], 12, "terminal: {write_terminal}");
    assert_eq!(
        write_terminal["result"],
        json!({
            "done":true,"session_id":"smoke-write","steps":2,"state":"completed"
        })
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("approved.txt")).unwrap(),
        marker
    );
    assert!(write_events
        .iter()
        .any(|event| { event["type"] == "approval_resolved" && event["decision"] == "approved" }));
    assert!(write_events.iter().any(|event| {
        event["type"] == "tool_completed"
            && event["tool"] == "filesystem.write"
            && event["outcome"] == "ok"
    }));
    let write_audit = rpc(
        &socket,
        &limits_request(5, "audit.list", json!({"session_id":"smoke-write"})),
    );
    let write_audit_events = write_audit["result"]["events"].as_array().unwrap();
    assert!(write_audit_events
        .iter()
        .any(|event| { event["action"] == "approval.request" && event["outcome"] == "pending" }));
    assert!(write_audit_events.iter().any(|event| {
        event["action"] == "approval.decision"
            && event["decision"] == "approved"
            && event["outcome"] == "approved"
    }));
    assert!(!write_audit.to_string().contains(marker));

    // Model-supplied workspace_id is rejected before any tool executes.
    let mut invalid_client = UnixStream::connect(&socket).unwrap();
    invalid_client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    send_json_frame(
        &mut invalid_client,
        &json!({
            "jsonrpc":"2.0","id":13,"method":"agent.run",
            "params":{
                "workspace_id":workspace_id,
                "prompt":"forge workspace",
                "session_id":"smoke-invalid"
            }
        }),
    );
    let mut invalid_reader = BufReader::new(invalid_client.try_clone().unwrap());
    invalid_reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut invalid_events = Vec::new();
    let invalid_terminal = loop {
        let frame = read_json_frame(&mut invalid_reader);
        if frame.get("method") == Some(&json!("agent.event")) {
            invalid_events.push(frame["params"]["event"].clone());
        } else {
            break frame;
        }
    };
    assert_eq!(invalid_terminal["error"]["code"], -32602);
    assert_eq!(
        invalid_terminal["error"]["data"]["kind"],
        "invalid_tool_call"
    );
    assert!(!invalid_events
        .iter()
        .any(|event| event["type"] == "tool_started"));

    let observed = mock.join().unwrap();
    assert_eq!(observed.len(), 5);
    for request in &observed {
        for tool in request["tools"].as_array().unwrap() {
            assert!(
                tool["function"]["parameters"]["properties"]
                    .get("workspace_id")
                    .is_none(),
                "model-visible tool schema leaked workspace_id: {tool}"
            );
        }
    }
    assert!(observed[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|message| message["content"].as_str())
        .any(|content| content.contains("smoke hello")));
    stop_daemon(child);
    let _ = std::fs::remove_dir_all(root);
}
