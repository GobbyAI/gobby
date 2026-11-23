//! The hub identity steps a start runs before it serves: the `_personal` project, the sole
//! installed user, this machine's row and its system session.
//!
//! Each function takes a `postgres::GenericClient`, so the CLI and the daemon's blocking hub step
//! share them. All SQL is parameterized.

use std::time::SystemTime;

use postgres::GenericClient;
use uuid::Uuid;

use crate::bootstrap::{DatastoreMode, FilesHomeView};
use crate::project::PERSONAL_PROJECT_ID;

mod marker;

use marker::ensure_personal_marker;

/// The `_personal` project's name (Python's `ensure_personal_project`).
const PERSONAL_PROJECT_NAME: &str = "_personal";
/// The advisory-lock key Python's `SystemSessionBootstrap` takes (postgres_pool.py:903-904).
const SYSTEM_SESSION_LOCK_KEY: &str = "system_session_bootstrap";
/// [`PERSONAL_PROJECT_ID`] as a `Uuid`: `00000000-0000-0000-0000-000000060887`.
const PERSONAL_UUID: Uuid = Uuid::from_u128(0x0006_0887);

/// Why an identity step failed.
#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    /// The hub holds `n` users where exactly one is required.
    #[error("Expected exactly one installed user, found {0}; run gobby install to repair identity")]
    NoSoleUser(i64),
    /// A database statement failed. The text is fixed and the driver error stays typed as the
    /// source, so the caller renders its class and never the server's text.
    #[error("PostgreSQL identity statement failed")]
    Database(#[from] postgres::Error),
    /// Any other failure; the text is shown unchanged.
    #[error("{0}")]
    Other(String),
}

/// The level Python logs an [`IdentityNotice`] at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeLevel {
    Debug,
    Info,
    Warn,
}

/// A line an identity step leaves for its caller to log, in Python's text; the steps themselves
/// log nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdentityNotice {
    pub level: NoticeLevel,
    pub text: String,
}

impl IdentityNotice {
    fn new(level: NoticeLevel, text: String) -> Self {
        Self { level, text }
    }
}

/// The deterministic system-session id for one machine.
pub fn system_session_id(machine_id: Uuid) -> Uuid {
    let name = format!("gobby://system-session/{machine_id}");
    Uuid::new_v5(&Uuid::NAMESPACE_URL, name.as_bytes())
}

/// The machine-scoped external id of a system session.
pub fn system_session_external_id(machine_id: Uuid) -> String {
    format!("system:{machine_id}")
}

/// Python's `platform.system()` name for a Rust `std::env::consts::OS` value.
pub fn python_platform_system(os_name: &str) -> String {
    match os_name {
        "macos" => "Darwin".to_owned(),
        "linux" => "Linux".to_owned(),
        "windows" => "Windows".to_owned(),
        "freebsd" => "FreeBSD".to_owned(),
        other => {
            let (head, tail) = other.split_at(other.chars().next().map_or(0, char::len_utf8));
            head.to_uppercase() + tail
        }
    }
}

/// This host's name, as Python's `socket.gethostname()` reports it.
#[cfg(unix)]
pub fn local_hostname() -> Option<String> {
    let mut buffer = [0_u8; 256];
    // SAFETY: `gethostname` writes at most `buffer.len()` bytes into the
    // buffer lent for the call and nothing else; a longer name is cut and
    // the terminator written below bounds the read either way.
    let status = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) };
    if status != 0 {
        return None;
    }
    buffer[buffer.len() - 1] = 0;
    std::ffi::CStr::from_bytes_until_nul(&buffer)
        .ok()?
        .to_str()
        .ok()
        .map(str::to_owned)
}

/// This host's name, as Python's `socket.gethostname()` reports it.
#[cfg(not(unix))]
pub fn local_hostname() -> Option<String> {
    std::env::var("COMPUTERNAME").ok()
}

/// The lowest non-negative node ref absent from `taken`; released refs are reused.
pub fn lowest_free_ref(taken: &[i32]) -> i32 {
    (0..i32::MAX)
        .find(|node_ref| !taken.contains(node_ref))
        .unwrap_or(i32::MAX)
}

/// Upserts the `_personal` project and, in local mode with a files_home, its marker file. The
/// marker's repair lines are pushed onto `notices` as they happen, so they stay there when a later
/// step fails.
pub fn ensure_personal_project(
    client: &mut impl GenericClient,
    view: &FilesHomeView,
    notices: &mut Vec<IdentityNotice>,
) -> Result<(), IdentityError> {
    let mut txn = client.transaction()?;
    txn.execute(
        "INSERT INTO projects (id, name, deleted_at) VALUES ($1, $2, NULL) \
         ON CONFLICT (id) DO UPDATE \
         SET name = EXCLUDED.name, deleted_at = NULL, updated_at = EXCLUDED.updated_at",
        &[&PERSONAL_UUID, &PERSONAL_PROJECT_NAME],
    )?;
    txn.commit()?;
    // Python's `created_at.isoformat()` of the row's UTC value: six fractional digits, or none
    // when the microsecond is 0.
    let created_at: String = client
        .query_opt(
            "SELECT to_char(created_at AT TIME ZONE 'UTC', \
             'YYYY-MM-DD\"T\"HH24:MI:SS.US\"+00:00\"') FROM projects WHERE id = $1",
            &[&PERSONAL_UUID],
        )?
        .ok_or_else(|| {
            IdentityError::Other("Personal project not found after transactional upsert".into())
        })?
        .try_get(0)?;
    let created_at = created_at.replacen(".000000+", "+", 1);
    let local = view.datastore_mode == DatastoreMode::Local;
    match &view.files_home {
        Some(home) if local && !home.as_os_str().is_empty() => {
            ensure_personal_marker(home, &created_at, notices)
        }
        _ => Ok(()),
    }
}

/// The id of the hub's one installed user.
pub fn require_sole_user(client: &mut impl GenericClient) -> Result<Uuid, IdentityError> {
    let rows = client.query("SELECT id FROM users ORDER BY created_at, id", &[])?;
    match rows.as_slice() {
        [only] => Ok(only.get(0)),
        _ => Err(IdentityError::NoSoleUser(rows.len() as i64)),
    }
}

/// Registers this machine for `owner_user_id`, or refreshes it in place; returns its id.
pub fn upsert_machine_seen(
    client: &mut impl GenericClient,
    machine_id: Uuid,
    owner_user_id: Uuid,
) -> Result<Uuid, IdentityError> {
    let hostname = clean_optional_text(local_hostname().as_deref());
    let os_name = clean_optional_text(Some(&python_platform_system(std::env::consts::OS)));
    let now = SystemTime::now();
    // machines.py's CTE; label and tailscale_name are always NULL on this path, and $1 and $4
    // stand for its repeated id and owner parameters.
    let row = client.query_opt(
        "WITH changed AS ( \
             INSERT INTO machines ( \
                 id, hostname, os, label, tailscale_name, owner_user_id, \
                 first_seen, last_seen \
             ) \
             VALUES ($1, $2, $3, NULL, NULL, $4, $5, $5) \
             ON CONFLICT(id) DO UPDATE SET \
                 hostname = COALESCE(EXCLUDED.hostname, machines.hostname), \
                 os = COALESCE(EXCLUDED.os, machines.os), \
                 label = COALESCE(EXCLUDED.label, machines.label), \
                 tailscale_name = COALESCE(EXCLUDED.tailscale_name, machines.tailscale_name), \
                 last_seen = CASE \
                     WHEN EXCLUDED.last_seen >= machines.last_seen + INTERVAL '5 minutes' \
                     THEN EXCLUDED.last_seen \
                     ELSE machines.last_seen \
                 END \
             WHERE machines.owner_user_id = EXCLUDED.owner_user_id \
               AND (EXCLUDED.last_seen >= machines.last_seen + INTERVAL '5 minutes' \
                OR EXCLUDED.hostname IS NOT NULL \
                   AND EXCLUDED.hostname IS DISTINCT FROM machines.hostname \
                OR EXCLUDED.os IS NOT NULL AND EXCLUDED.os IS DISTINCT FROM machines.os \
                OR EXCLUDED.label IS NOT NULL AND EXCLUDED.label IS DISTINCT FROM machines.label \
                OR EXCLUDED.tailscale_name IS NOT NULL \
                   AND EXCLUDED.tailscale_name IS DISTINCT FROM machines.tailscale_name \
               ) \
             RETURNING * \
         ) \
         SELECT * FROM changed \
         UNION ALL \
         SELECT * FROM machines \
         WHERE id = $1 \
           AND owner_user_id = $4 \
           AND NOT EXISTS (SELECT 1 FROM changed) \
         LIMIT 1",
        &[&machine_id, &hostname, &os_name, &owner_user_id, &now],
    )?;
    let Some(row) = row else {
        let owner: Option<Uuid> = client
            .query_opt(
                "SELECT owner_user_id FROM machines WHERE id = $1",
                &[&machine_id],
            )?
            .map(|existing| existing.get(0));
        return Err(IdentityError::Other(match owner {
            None => format!("Machine upsert returned no row: {machine_id}"),
            Some(owner) => format!(
                "Machine {machine_id} is owned by user {owner}; \
                 user {owner_user_id} cannot claim it"
            ),
        }));
    };
    if row.get::<_, Option<i32>>("ref").is_some() {
        return Ok(machine_id);
    }
    // Python's `_allocate_node_ref`: the owner's lowest free ref, under the owner row lock.
    let mut txn = client.transaction()?;
    txn.execute(
        "SELECT id FROM users WHERE id = $1 FOR UPDATE",
        &[&owner_user_id],
    )?;
    let taken: Vec<i32> = txn
        .query(
            "SELECT ref FROM machines WHERE owner_user_id = $1 AND ref IS NOT NULL",
            &[&owner_user_id],
        )?
        .iter()
        .map(|row| row.get(0))
        .collect();
    // A concurrent upsert that assigned the ref first leaves this update with no row; its
    // commit is visible now and its ref stands.
    txn.execute(
        "UPDATE machines SET ref = $1 WHERE id = $2 AND ref IS NULL",
        &[&lowest_free_ref(&taken), &machine_id],
    )?;
    txn.commit()?;
    Ok(machine_id)
}

/// Creates this machine's system session once and leaves an existing one in place. A created
/// session returns Python's line for the caller to log: info for the hub's first session, and a
/// warning when other sessions already exist.
pub fn ensure_system_session(
    client: &mut impl GenericClient,
    machine_id: Uuid,
) -> Result<Option<IdentityNotice>, IdentityError> {
    let session_id = system_session_id(machine_id);
    let external_id = system_session_external_id(machine_id);
    let mut txn = client.transaction()?;
    txn.execute(
        "SELECT pg_advisory_xact_lock(hashtext($1))",
        &[&SYSTEM_SESSION_LOCK_KEY],
    )?;
    let select = "SELECT machine_id, external_id FROM sessions WHERE id = $1";
    if let Some(existing) = txn.query_opt(select, &[&session_id])? {
        check_system_session(&existing, session_id, machine_id, &external_id)?;
        txn.commit()?;
        return Ok(None);
    }
    let had_existing_sessions = txn
        .query_opt("SELECT 1 FROM sessions LIMIT 1", &[])?
        .is_some();
    if txn
        .query_opt("SELECT id FROM projects WHERE id = $1", &[&PERSONAL_UUID])?
        .is_none()
    {
        return Err(IdentityError::Other(format!(
            "Missing required _personal project for system session bootstrap \
             ({PERSONAL_PROJECT_ID})"
        )));
    }
    txn.execute(
        "INSERT INTO sessions \
         (id, external_id, machine_id, source, project_id, status, agent_depth) \
         VALUES ($1, $2, $3, 'system', $4, 'active', 0) ON CONFLICT (id) DO NOTHING",
        &[&session_id, &external_id, &machine_id, &PERSONAL_UUID],
    )?;
    let recreated = txn.query_opt(select, &[&session_id])?.ok_or_else(|| {
        IdentityError::Other(format!(
            "Failed to recreate missing system session {session_id}"
        ))
    })?;
    check_system_session(&recreated, session_id, machine_id, &external_id)?;
    txn.commit()?;
    Ok(Some(if had_existing_sessions {
        IdentityNotice::new(
            NoticeLevel::Warn,
            format!("Recreated missing system session {session_id}"),
        )
    } else {
        IdentityNotice::new(
            NoticeLevel::Info,
            format!("Created system session {session_id}"),
        )
    }))
}

/// Python's two checks on a system-session row: its machine, then its external id.
fn check_system_session(
    row: &postgres::Row,
    session_id: Uuid,
    machine_id: Uuid,
    external_id: &str,
) -> Result<(), IdentityError> {
    let owner: Uuid = row.get("machine_id");
    if owner != machine_id {
        return Err(IdentityError::Other(format!(
            "System session {session_id} belongs to machine {owner}, \
             not current machine {machine_id}"
        )));
    }
    if row.get::<_, String>("external_id") != external_id {
        return Err(IdentityError::Other(format!(
            "System session {session_id} has an invalid external identity"
        )));
    }
    Ok(())
}

/// Python's `_clean_optional_text`: trimmed, and absent when empty.
fn clean_optional_text(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests;
