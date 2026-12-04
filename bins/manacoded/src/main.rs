//! MANACODE daemon binary.
//!
//! Phase 1 / Step 1 provides only the process skeleton. The Unix domain socket
//! server and JSON-RPC 2.0 dispatcher are not implemented yet.

use std::process::ExitCode;

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_target(false)
        .init();

    let info = manacode_core::BuildInfo::new(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
    tracing::info!(
        name = %info.name,
        version = %info.version,
        "MANACODE daemon skeleton"
    );
    println!(
        "{} {} (Phase 1 Step 1 skeleton; IPC server not implemented)",
        info.name, info.version
    );

    ExitCode::SUCCESS
}
