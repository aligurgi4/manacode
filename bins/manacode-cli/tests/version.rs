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
fn skeleton_runs_without_arguments() {
    let output = Command::new(env!("CARGO_BIN_EXE_manacode-cli"))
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
        stdout.contains("no commands implemented"),
        "stdout: {stdout}"
    );
}
