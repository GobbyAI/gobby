//! Which databases a backup may read and a restore may replace.

use crate::hub_backup::rehearsal::RehearsalProfile;

/// An allowed database. It has no `Debug`, because the URL holds the password.
pub struct Target {
    pub database_url: String,
    /// The container that runs `pg_dump` and `pg_restore`.
    pub container: String,
}

/// The container behind `database_url`: the managed hub, the protected test database, or the
/// PostgreSQL of a checked rehearsal profile. Every other address is refused.
pub fn container(
    _database_url: &str,
    _rehearsal: Option<&RehearsalProfile>,
    _test_protected: bool,
) -> Result<String, String> {
    Err("postgres backup and restore are not ported yet".into())
}
