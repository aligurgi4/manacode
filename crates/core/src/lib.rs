//! Core types and error definitions shared by MANACODE components.
//!
//! This crate intentionally contains no IPC, storage, provider, or agent
//! implementation. It provides the small set of common building blocks that
//! later phases can depend on.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// The version of the `manacode-core` crate.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// A serializable description of a MANACODE component build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildInfo {
    /// Component name, for example `manacode-core` or `manacoded`.
    pub name: String,
    /// Semantic version of the component.
    pub version: String,
}

impl BuildInfo {
    /// Creates build information for a component.
    #[must_use]
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
        }
    }

    /// Returns build information for the current crate.
    #[must_use]
    pub fn current() -> Self {
        Self::new(env!("CARGO_PKG_NAME"), VERSION)
    }
}

/// Errors shared by MANACODE libraries and binaries.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum Error {
    /// A configuration value is missing or invalid.
    #[error("configuration error: {0}")]
    Configuration(String),
    /// An I/O operation failed.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}
