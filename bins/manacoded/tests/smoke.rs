//! Smoke tests for the `manacoded` daemon executable.

use std::process::Command;

#[test]
fn daemon_skeleton_exits_successfully() {
    let output = Command::new(env!("CARGO_BIN_EXE_manacoded"))
        .output()
        .expect("failed to run manacoded");

    assert!(
        output.status.success(),
        "manacoded failed with status {}; stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("manacoded"), "stdout: {stdout}");
    assert!(
        stdout.contains("IPC server not implemented"),
        "stdout: {stdout}"
    );
}
