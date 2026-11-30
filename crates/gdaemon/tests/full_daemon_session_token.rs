//! Full-daemon cross-check of the session-token format: this checkout's gdaemon proxies a
//! proxied matrix route to its Python worker, and Python admits a session token that the
//! test-only Rust minter signed with the daemon's own capability signing key. Refusals on the
//! same request show the admission is the token's doing. The test prints the skip line and
//! returns when `DATABASE_URL` is unset.

use std::fs;
use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use gobby_test_support::credentials::mint_session_token;
use gobby_test_support::full_daemon::{FullDaemon, SeedContext, test_hub_url_or_skip};
use gobby_test_support::http_sender::{Credentials, agent, send_case};
use serde_json::{Value, json};

use super::full_daemon::python_seed;

const GDAEMON: &str = env!("CARGO_BIN_EXE_gdaemon");
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
/// The machine and project the e2e seed registers.
const MACHINE_ID: &str = "21000000-0000-4000-8000-000000000002";
const PROJECT_ID: &str = "00000000-0000-0000-0000-000000000e2e";
/// A live session the token is bound to, and an ended one whose token must not admit.
const LIVE_SESSION_ID: &str = "5e550000-0000-4000-8000-000000000001";
const ENDED_SESSION_ID: &str = "5e550000-0000-4000-8000-000000000002";
/// A matrix route that binds identity and that no native family claims, so Python answers it.
const MATRIX_ROUTE: &str = "/api/mcp/status";
/// The daemon's capability signing key, placed before start so Python reads it, not mints one.
const SIGNING_KEY: [u8; 32] = *b"rust-minted-session-token-key-32";
/// A different key: a token it signs must not verify.
const FOREIGN_KEY: [u8; 32] = *b"foreign-session-token-signing-k!";
const TOKEN_TTL_SECONDS: i64 = 3600;

/// Inserts the live and the ended session rows on the run database.
const SESSION_SCRIPT: &str = r#"
import os
import sys

from gobby.storage.hub.postgres import PostgresHubDatabase

url = os.environ["SEED_DATABASE_URL"]
machine, project = sys.argv[1], sys.argv[2]
db = PostgresHubDatabase(url)
for session_id, status in ((sys.argv[3], "active"), (sys.argv[4], "expired")):
    db.execute(
        """
        INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
        VALUES (%s, %s, %s, %s, %s, %s)
        """,
        (session_id, f"external-{session_id}", machine, "claude", project, status),
    )
"#;

#[cfg(unix)]
const SEED_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";
#[cfg(windows)]
const SEED_PATH: &str = "";

/// The e2e seed, then the session rows, then the owner-only signing key in the daemon home.
/// The run database URL carries a password, so it reaches the session seed through its
/// environment and never through its argument list.
fn seed_with_sessions(context: &SeedContext<'_>) -> Result<String, String> {
    let operator_key = python_seed(context)?;
    let output = Command::new(context.python)
        .arg("-c")
        .arg(SESSION_SCRIPT)
        .args([MACHINE_ID, PROJECT_ID, LIVE_SESSION_ID, ENDED_SESSION_ID])
        .current_dir(context.repo_root)
        .env_clear()
        .env("SEED_DATABASE_URL", context.database_url)
        .env("PATH", SEED_PATH)
        .env("HOME", context.home)
        .env("GOBBY_HOME", context.home)
        .env("GOBBY_TEST_PROTECT", "1")
        .env("PYTHONPATH", context.repo_root.join("src"))
        .output()
        .map_err(|error| format!("run the session seed: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "the session seed exited with {}:\n{}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    write_signing_key(&context.home.join("capability_signing_key"))?;
    Ok(operator_key)
}

/// Writes [`SIGNING_KEY`] as a new owner-only regular file, the shape Python's reader accepts.
fn write_signing_key(path: &Path) -> Result<(), String> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options
        .open(path)
        .map_err(|error| format!("create the signing key: {error}"))?;
    file.write_all(&SIGNING_KEY)
        .and_then(|()| file.sync_all())
        .map_err(|error| format!("write the signing key: {error}"))
}

/// The current time in Unix seconds.
fn now() -> i64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after the epoch");
    i64::try_from(elapsed.as_secs()).expect("the time fits in i64")
}

/// A session token for `session_id` in the seeded project, signed with `key`.
fn token(key: &[u8], session_id: &str) -> String {
    mint_session_token(
        key,
        session_id,
        PROJECT_ID,
        MACHINE_ID,
        now(),
        TOKEN_TTL_SECONDS,
    )
}

/// `GET` the matrix route with the bound identity headers, and `bearer` when given. Returns the
/// status and the parsed body.
fn get_matrix_route(daemon: &FullDaemon, session_id: &str, bearer: Option<&str>) -> (u64, Value) {
    let mut headers = json!({
        "X-Gobby-Caller-Project-Id": PROJECT_ID,
        "X-Gobby-Session-Id": session_id,
    });
    if let Some(bearer) = bearer {
        headers["Authorization"] = Value::String(format!("Bearer {bearer}"));
    }
    let case = json!({
        "name": "session_token_cross_check",
        "credential": "none",
        "request": {
            "method": "GET",
            "path": MATRIX_ROUTE,
            "query": {},
            "headers": headers,
            "body": null,
        },
    });
    let captured = send_case(
        &agent(),
        &daemon.front_door(),
        &case,
        &Credentials::default(),
    )
    .unwrap_or_else(|error| panic!("the matrix route answers: {error}"));
    let response = &captured["response"];
    let status = response["status"].as_u64().expect("a captured status");
    (status, response["body"].clone())
}

#[test]
fn python_admits_a_rust_minted_session_token_on_a_proxied_matrix_route() {
    let Some(_url) = test_hub_url_or_skip(&|name| std::env::var(name).ok()) else {
        return;
    };
    let daemon = FullDaemon::builder(Path::new(GDAEMON), Path::new(REPO_ROOT))
        .seed(seed_with_sessions)
        .start()
        .expect("the full daemon starts");

    let (status, body) = get_matrix_route(&daemon, LIVE_SESSION_ID, None);
    assert_eq!(status, 401, "no credential must be refused: {body}");

    let foreign = token(&FOREIGN_KEY, LIVE_SESSION_ID);
    let (status, body) = get_matrix_route(&daemon, LIVE_SESSION_ID, Some(&foreign));
    assert_eq!(
        status, 401,
        "a token signed with another key must be refused: {body}"
    );

    let ended = token(&SIGNING_KEY, ENDED_SESSION_ID);
    let (status, body) = get_matrix_route(&daemon, ENDED_SESSION_ID, Some(&ended));
    assert_eq!(
        status, 401,
        "a token of a session that is no longer live must be refused: {body}"
    );

    let minted = token(&SIGNING_KEY, LIVE_SESSION_ID);
    let (status, body) = get_matrix_route(&daemon, LIVE_SESSION_ID, Some(&minted));
    assert_eq!(
        status, 200,
        "Python must admit the Rust-minted session token: {body}"
    );
    assert_eq!(
        body["success"],
        Value::Bool(true),
        "the route's handler must have run for the admitted token: {body}"
    );

    daemon.teardown().expect("teardown");
}
