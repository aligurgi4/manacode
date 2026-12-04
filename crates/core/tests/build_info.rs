//! Integration tests for core build metadata and Tokio runtime startup.

use manacode_core::{BuildInfo, VERSION};

#[test]
fn current_build_info_matches_package_version() {
    let info = BuildInfo::current();

    assert_eq!(info.name, "manacode-core");
    assert_eq!(info.version, VERSION);
    assert!(!info.version.is_empty());
}

#[tokio::test]
async fn tokio_runtime_starts() {
    tokio::task::yield_now().await;
}
