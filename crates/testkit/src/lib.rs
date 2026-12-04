//! Test support utilities for the MANACODE workspace.
//!
//! This crate is intentionally small in Step 1. It provides helpers for
//! cross-crate smoke tests without introducing test-only production code.

use manacode_core::BuildInfo;

/// Serializes build information as JSON for smoke tests and diagnostics.
///
/// # Errors
///
/// Returns an error if `serde_json` cannot serialize the value. Serialization
/// of [`BuildInfo`] is infallible in practice.
pub fn build_info_json(info: &BuildInfo) -> Result<String, serde_json::Error> {
    serde_json::to_string(info)
}
