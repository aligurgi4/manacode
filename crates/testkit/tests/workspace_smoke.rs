//! Smoke tests for shared metadata across workspace crates.

use manacode_core::BuildInfo;

#[test]
fn workspace_crates_expose_expected_metadata() -> Result<(), Box<dyn std::error::Error>> {
    let info = BuildInfo::current();

    assert_eq!(info.version, manacode_core::VERSION);
    assert!(!manacode_ipc::PROTOCOL_VERSION.is_empty());
    assert_eq!(manacode_ipc::JSONRPC_VERSION, "2.0");
    assert!(!manacode_store::sqlite_version().is_empty());

    let json = manacode_testkit::build_info_json(&info)?;
    assert!(json.contains("manacode-core"));
    assert!(json.contains(manacode_core::VERSION));

    Ok(())
}

#[test]
fn sqlite_is_bundled_and_reports_a_version() {
    let version = manacode_store::sqlite_version();

    assert!(
        version
            .chars()
            .next()
            .is_some_and(|character| character.is_ascii_digit()),
        "unexpected SQLite version: {version}"
    );
}
