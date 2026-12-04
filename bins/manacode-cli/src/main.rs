//! MANACODE command-line client binary.
//!
//! Phase 1 / Step 1 provides only argument parsing and version reporting. No
//! daemon connection or command execution is implemented yet.

use clap::Parser;

/// Command-line client for MANACODE.
#[derive(Debug, Parser)]
#[command(
    name = "manacode-cli",
    version,
    about = "MANACODE command-line client (Phase 1 skeleton)"
)]
struct Cli {}

fn main() {
    let _cli = Cli::parse();
    println!(
        "manacode-cli {} (Phase 1 Step 1 skeleton; no commands implemented)",
        env!("CARGO_PKG_VERSION")
    );
}
