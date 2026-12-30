//! Integration tests for the CLI version flag and default invocation.

use std::process::Command;

#[test]
fn version_flag_reports_package_version() {
    let output = Command::new(env!("CARGO_BIN_EXE_manacode-cli"))
        .arg("--version")
        .output()
        .expect("failed to run manacode-cli");

    assert!(
        output.status.success(),
        "manacode-cli --version failed with status {}; stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("manacode-cli"), "stdout: {stdout}");
    assert!(
        stdout.contains(env!("CARGO_PKG_VERSION")),
        "stdout: {stdout}"
    );
}

#[test]
fn help_lists_settings_commands() {
    let output = Command::new(env!("CARGO_BIN_EXE_manacode-cli"))
        .arg("settings")
        .arg("--help")
        .output()
        .expect("failed to run manacode-cli");

    assert!(
        output.status.success(),
        "manacode-cli failed with status {}; stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("list")
            && stdout.contains("get")
            && stdout.contains("set")
            && stdout.contains("delete"),
        "stdout: {stdout}"
    );
}

#[test]
fn help_lists_limits_commands() {
    let output = Command::new(env!("CARGO_BIN_EXE_manacode-cli"))
        .arg("limits")
        .arg("--help")
        .output()
        .expect("failed to run manacode-cli");

    assert!(
        output.status.success(),
        "manacode-cli failed with status {}; stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    for expected in ["show", "low", "balanced", "high", "reset", "custom"] {
        assert!(stdout.contains(expected), "missing {expected}: {stdout}");
    }
}

#[test]
fn help_lists_phase_four_agent_commands() {
    for (arguments, expected) in [
        (
            vec!["agent", "run", "--help"],
            vec!["--workspace-id", "--prompt", "--session-id", "--approval"],
        ),
        (vec!["permissions", "--help"], vec!["show", "set"]),
        (
            vec!["permissions", "set", "--help"],
            vec!["--file-write", "--command"],
        ),
        (
            vec!["audit", "list", "--help"],
            vec!["--session-id", "--after-id", "--limit"],
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_manacode-cli"))
            .args(&arguments)
            .output()
            .expect("failed to run manacode-cli");
        assert!(
            output.status.success(),
            "manacode-cli {arguments:?} failed with status {}; stderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        for expected in expected {
            assert!(
                stdout.contains(expected),
                "missing {expected} in {arguments:?} help: {stdout}"
            );
        }
    }
}
