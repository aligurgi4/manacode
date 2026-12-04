//! IPC protocol constants for the MANACODE daemon.
//!
//! Step 1 defines only stable names and version markers. The Unix domain
//! socket transport and JSON-RPC 2.0 request handling are intentionally not
//! implemented yet.

/// Version of the MANACODE IPC protocol.
pub const PROTOCOL_VERSION: &str = "0.1.0";

/// JSON-RPC version used by the planned IPC protocol.
pub const JSONRPC_VERSION: &str = "2.0";

/// Default Unix domain socket file name used by the daemon.
pub const DEFAULT_SOCKET_FILE_NAME: &str = "manacode.sock";
