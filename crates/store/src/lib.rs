//! Storage-layer constants and SQLite build information for MANACODE.
//!
//! Step 1 verifies that the bundled SQLite library links correctly. It does
//! not create tables, run migrations, or open a database.

/// Default database file name used by the daemon.
pub const DATABASE_FILE_NAME: &str = "manacode.sqlite3";

/// SQLite journal mode selected for MANACODE databases.
pub const JOURNAL_MODE: &str = "WAL";

/// Returns the version of the SQLite library linked through `rusqlite`.
#[must_use]
pub fn sqlite_version() -> &'static str {
    rusqlite::version()
}
