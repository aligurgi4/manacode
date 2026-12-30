//! Integration tests for core build metadata.

use manacode_core::{BuildInfo, VERSION};

#[test]
fn current_build_info_matches_package_version() {
    let info = BuildInfo::current();

    assert_eq!(info.name, "manacode-core");
    assert_eq!(info.version, VERSION);
    assert!(!info.version.is_empty());
}
