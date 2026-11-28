//! The hub caller-session resolver against the isolated test hub.
//!
//! The oracle is Python's `/mcp` wrapper: `_seed_call_context` and `_caller_session_refusal`
//! in `src/gobby/mcp_proxy/server.py`, the resolver they call
//! (`resolve_and_seed_contexts` in `src/gobby/utils/session_context.py`, then
//! `resolve_session_reference` in `src/gobby/storage/session_resolution.py`), and the
//! caller's project that `ProjectContextMiddleware` seeds from the request's
//! `x-gobby-session-id`, then `x-gobby-project-id`, header. Every class `/mcp` admits
//! speaks for any session it names, so a reference that resolves is the caller's context.
//!
//! - UUID and prefix references resolve across every project: the session id first, then
//!   the external id. More than one match resolves to nothing.
//! - `#N` and `N` take the caller's project. A digit check on the reference as written
//!   decides that, and the reference is stripped before it is resolved. With no caller
//!   project, `#N` takes the project the call names.
//! - `<project>#N` takes the active project named by UUID or name.
//! - The context's project is the active project the call names, by UUID or name, or else
//!   the session's own project.
//! - A reference or a named project that does not resolve gives no context, so the call
//!   relays and Python gives its refusal.
//!
//! A run that cannot reach the test hub fails.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::Request;
use axum::http::request::Parts;
use gobby_core::mcp::ToolRegistry;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::SchemaRunner;
use gobby_daemon::mcp::caller_sessions::HubCallerSessions;
use gobby_daemon::mcp::dispatch::CallContext;
use gobby_daemon::mcp::intercept::NativeTools;
use gobby_daemon::mcp::routing::BackendTable;
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};

/// The caller's own project.
const HOME: &str = "4d000000-0000-4000-8000-0000000000a0";
const HOME_NAME: &str = "synthetic-home";
/// Another active project.
const AWAY: &str = "4d000000-0000-4000-8000-0000000000b0";
const AWAY_NAME: &str = "synthetic-away";
/// A soft-deleted project.
const GONE: &str = "4d000000-0000-4000-8000-0000000000c0";
const GONE_NAME: &str = "synthetic-gone";
/// An active project whose name holds a newline.
const LINED: &str = "4d000000-0000-4000-8000-0000000000d0";
const LINED_NAME: &str = "synthetic\nlined";
/// An active project whose name is 32 characters Python's `uuid.UUID` reads through
/// `int(hex, 16)`, underscore included, as 04d0a000-0000-4000-8000-000000000000.
const DOUBT: &str = "4d000000-0000-4000-8000-0000000000e0";
const DOUBT_NAME: &str = "4d0a_000000040008000000000000000";

/// Session 3 of the home project, whose external id is [`HOME_THREE_EXTERNAL`].
const HOME_THREE: &str = "4d1a0000-0000-4000-8000-000000000001";
const HOME_THREE_EXTERNAL: &str = "4d900000-0000-4000-8000-000000000009";
/// Session 4 of the home project. Its id shares the prefix `4d2b` with [`AWAY_THREE`],
/// and its external id `twin-external` with it as well.
const HOME_FOUR: &str = "4d2b0000-0000-4000-8000-000000000002";
/// Session 3 of the away project.
const AWAY_THREE: &str = "4d2b0000-0000-4000-8000-000000000003";
/// Session 1 of the soft-deleted project.
const GONE_ONE: &str = "4d5e0000-0000-4000-8000-000000000005";
/// A session UUID no row holds.
const NO_SESSION: &str = "4d7f0000-0000-4000-8000-000000000007";
/// Session 8 of the home project, whose id starts with eight digits.
const HOME_DIGITS: &str = "12345678-0000-4000-8000-000000000008";
/// Session 87654321 of the away project.
const AWAY_LONG_SEQ: &str = "4d3c0000-0000-4000-8000-000000000004";
/// Session 1 of the project whose name holds a newline.
const LINED_ONE: &str = "4d6f0000-0000-4000-8000-000000000006";
/// Session 3 of the project whose name Python reads as a UUID.
const DOUBT_THREE: &str = "4d8e0000-0000-4000-8000-00000000000e";

const SESSION_HEADER: &str = "x-gobby-session-id";
const PROJECT_HEADER: &str = "x-gobby-project-id";

/// A run database with the schema, the three projects and their sessions. A test run that
/// cannot reach the isolated test hub fails here.
fn caller_database() -> RunDatabase {
    let url = database_url_for_tests().expect("DATABASE_URL names the isolated test hub");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("DATABASE_URL names the isolated test hub");
    let run = start_run_database(&guard).expect("start a run database");
    let mut client = connect_readwrite_without_grant(run.url()).expect("connect the run database");
    SchemaRunner::new(&mut client, "public")
        .expect("a schema runner")
        .apply()
        .expect("apply the schema");
    let user = "4d000000-0000-4000-8000-000000000001";
    let machine = "4d000000-0000-4000-8000-000000000002";
    client
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash) \
             VALUES ('{user}', 'caller-sessions@example.test', 'Synthetic', 'synthetic'); \
             INSERT INTO machines (id, hostname, owner_user_id) \
             VALUES ('{machine}', 'synthetic-host', '{user}'); \
             INSERT INTO projects (id, name) VALUES ('{HOME}', '{HOME_NAME}'); \
             INSERT INTO projects (id, name) VALUES ('{AWAY}', '{AWAY_NAME}'); \
             INSERT INTO projects (id, name, deleted_at) VALUES ('{GONE}', '{GONE_NAME}', now()); \
             INSERT INTO projects (id, name) VALUES ('{LINED}', '{LINED_NAME}'); \
             INSERT INTO projects (id, name) VALUES ('{DOUBT}', '{DOUBT_NAME}'); \
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num) VALUES \
             ('{HOME_THREE}', '{HOME_THREE_EXTERNAL}', '{machine}', 'codex', '{HOME}', 3), \
             ('{HOME_FOUR}', 'twin-external', '{machine}', 'codex', '{HOME}', 4), \
             ('{AWAY_THREE}', 'twin-external', '{machine}', 'codex', '{AWAY}', 3), \
             ('{GONE_ONE}', 'gone-external', '{machine}', 'codex', '{GONE}', 1), \
             ('{HOME_DIGITS}', 'digits-external', '{machine}', 'codex', '{HOME}', 8), \
             ('{AWAY_LONG_SEQ}', 'long-seq-external', '{machine}', 'codex', '{AWAY}', 87654321), \
             ('{LINED_ONE}', 'lined-external', '{machine}', 'codex', '{LINED}', 1), \
             ('{DOUBT_THREE}', 'doubt-external', '{machine}', 'codex', '{DOUBT}', 3);"
        ))
        .expect("seed the projects and sessions");
    run
}

/// One resolution: the request headers, the session reference, the project the call names,
/// and the context Python seeds, or `None` when Python refuses and the call relays.
struct Row {
    label: &'static str,
    headers: &'static [(&'static str, &'static str)],
    reference: &'static str,
    project: Option<&'static str>,
    want: Option<(&'static str, &'static str)>,
}

const fn row(
    label: &'static str,
    headers: &'static [(&'static str, &'static str)],
    reference: &'static str,
    project: Option<&'static str>,
    want: Option<(&'static str, &'static str)>,
) -> Row {
    Row {
        label,
        headers,
        reference,
        project,
        want,
    }
}

/// The request head of a `/mcp` POST carrying `headers`.
fn inbound(headers: &[(&str, &str)]) -> Parts {
    let mut request = Request::post("/mcp");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    request.body(()).expect("a request head").into_parts().0
}

/// One label and its context.
type Resolved = Vec<(&'static str, Option<CallContext>)>;

/// Resolves every row on a fresh run database: the contexts observed, then the contexts
/// Python seeds.
fn resolve_rows(rows: &[Row]) -> (Resolved, Resolved) {
    let (observed, wanted, _) = resolve_logged(None, rows);
    (observed, wanted)
}

/// Captured log output.
type Logs = Arc<Mutex<Vec<u8>>>;

struct LogWriter(Logs);

impl std::io::Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("captured logs")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Resolves every row through a pool on `pool_url`, or on a fresh run database when it is
/// `None`: the contexts observed, the contexts Python seeds, and each warning line logged
/// while resolving.
fn resolve_logged(pool_url: Option<&str>, rows: &[Row]) -> (Resolved, Resolved, Vec<String>) {
    let run = caller_database();
    let url = pool_url.unwrap_or(run.url()).to_owned();
    let logs = Logs::default();
    let writer_logs = Arc::clone(&logs);
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || LogWriter(Arc::clone(&writer_logs)))
        .finish();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a tokio runtime");
    let _subscriber = tracing::subscriber::set_default(subscriber);
    let observed = runtime.block_on(async {
        let pool = Pool::build(
            &url,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-mcp-caller-sessions-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("a run database pool");
        let registry = ToolRegistry::new(Vec::new()).expect("an empty registry composes");
        let table = BackendTable::new(Vec::new(), None).expect("an empty table builds");
        let tools = NativeTools::new(
            registry,
            table,
            Arc::new(HubCallerSessions::new(Arc::new(pool))),
        );
        let mut observed = Vec::new();
        for row in rows {
            let parts = inbound(row.headers);
            let context = tools
                .sessions()
                .resolve(&parts, row.reference, row.project)
                .await;
            observed.push((row.label, context));
        }
        observed
    });
    let wanted = rows
        .iter()
        .map(|row| {
            let context = row.want.map(|(session, project)| CallContext {
                session_id: session.to_owned(),
                project_id: Some(project.to_owned()),
            });
            (row.label, context)
        })
        .collect();
    let logged =
        String::from_utf8(logs.lock().expect("captured logs").clone()).expect("UTF-8 log output");
    let lines = logged.lines().map(str::to_owned).collect();
    (observed, wanted, lines)
}

const HOME_BY_ID: &[(&str, &str)] = &[(PROJECT_HEADER, HOME)];
const AWAY_BY_ID: &[(&str, &str)] = &[(PROJECT_HEADER, AWAY)];
const NO_HEADERS: &[(&str, &str)] = &[];

/// Each session reference form resolves as Python's resolver reads it, with the caller in
/// the home project. UUIDs and prefixes match the session id and then the external id
/// across every project, `#N` and `N` take the caller's project, and `<project>#N` takes the
/// named active project. An ambiguous, unknown or unsupported reference gives no context.
#[test]
fn each_session_reference_form_resolves_as_python_reads_it() {
    let (observed, wanted) = resolve_rows(&[
        row(
            "full uuid",
            HOME_BY_ID,
            HOME_THREE,
            None,
            Some((HOME_THREE, HOME)),
        ),
        row(
            "upper-case uuid",
            HOME_BY_ID,
            "4D1A0000-0000-4000-8000-000000000001",
            None,
            Some((HOME_THREE, HOME)),
        ),
        row(
            "id prefix",
            HOME_BY_ID,
            "4d1a",
            None,
            Some((HOME_THREE, HOME)),
        ),
        row(
            "padded id prefix",
            HOME_BY_ID,
            " 4d1a ",
            None,
            Some((HOME_THREE, HOME)),
        ),
        row("ambiguous id prefix", HOME_BY_ID, "4d2b", None, None),
        row(
            "external id from another project",
            AWAY_BY_ID,
            HOME_THREE_EXTERNAL,
            None,
            Some((HOME_THREE, HOME)),
        ),
        row(
            "external id prefix from another project",
            AWAY_BY_ID,
            "4d9",
            None,
            Some((HOME_THREE, HOME)),
        ),
        row(
            "external id in two projects",
            HOME_BY_ID,
            "twin-external",
            None,
            None,
        ),
        row(
            "hash number",
            HOME_BY_ID,
            "#3",
            None,
            Some((HOME_THREE, HOME)),
        ),
        row(
            "plain number",
            HOME_BY_ID,
            "3",
            None,
            Some((HOME_THREE, HOME)),
        ),
        row(
            "another hash number",
            HOME_BY_ID,
            "#4",
            None,
            Some((HOME_FOUR, HOME)),
        ),
        row("unknown hash number", HOME_BY_ID, "#9", None, None),
        row(
            "project name and number",
            HOME_BY_ID,
            "synthetic-away#3",
            None,
            Some((AWAY_THREE, AWAY)),
        ),
        row(
            "project uuid and number",
            HOME_BY_ID,
            "4d000000-0000-4000-8000-0000000000b0#3",
            None,
            Some((AWAY_THREE, AWAY)),
        ),
        row(
            "deleted project and number",
            HOME_BY_ID,
            "synthetic-gone#1",
            None,
            None,
        ),
        row(
            "unknown project and number",
            HOME_BY_ID,
            "synthetic-none#3",
            None,
            None,
        ),
        row("unknown uuid", HOME_BY_ID, NO_SESSION, None, None),
        row("unknown text", HOME_BY_ID, "no-such-session", None, None),
        row("current alias", HOME_BY_ID, "current", None, None),
        row("empty", HOME_BY_ID, "", None, None),
    ]);
    assert_eq!(observed, wanted);
}

/// `#N` takes the caller's project: the project of the session the request's session
/// header names, else the project its project header names by UUID or name. With no caller
/// project it takes the project the call names; a caller project that does not resolve is
/// not replaced by it. The digit check reads the reference as written, so a padded `#N`
/// has no caller project.
#[test]
fn a_hash_number_takes_the_callers_project_as_python_seeds_it() {
    let (observed, wanted) = resolve_rows(&[
        row(
            "project header by name",
            &[(PROJECT_HEADER, HOME_NAME)],
            "#3",
            None,
            Some((HOME_THREE, HOME)),
        ),
        row(
            "session header",
            &[(SESSION_HEADER, AWAY_THREE)],
            "#3",
            None,
            Some((AWAY_THREE, AWAY)),
        ),
        row(
            "session header over project header",
            &[(SESSION_HEADER, AWAY_THREE), (PROJECT_HEADER, HOME)],
            "#3",
            None,
            Some((AWAY_THREE, AWAY)),
        ),
        row(
            "unknown session header, then project header",
            &[(SESSION_HEADER, NO_SESSION), (PROJECT_HEADER, HOME)],
            "#3",
            None,
            Some((HOME_THREE, HOME)),
        ),
        row("no caller project", NO_HEADERS, "#3", None, None),
        row(
            "no caller project, the call's project",
            NO_HEADERS,
            "#3",
            Some(AWAY_NAME),
            Some((AWAY_THREE, AWAY)),
        ),
        row(
            "unknown caller project",
            &[(PROJECT_HEADER, "synthetic-none")],
            "#3",
            None,
            None,
        ),
        row(
            "unknown caller project and the call's project",
            &[(PROJECT_HEADER, "synthetic-none")],
            "#3",
            Some(AWAY),
            None,
        ),
        row(
            "caller project and another call project",
            HOME_BY_ID,
            "#3",
            Some(AWAY),
            Some((HOME_THREE, AWAY)),
        ),
        row("padded hash number", HOME_BY_ID, " #3 ", None, None),
        row(
            "padded hash number and the call's project",
            HOME_BY_ID,
            " #3 ",
            Some(AWAY),
            Some((AWAY_THREE, AWAY)),
        ),
        // Python: `lstrip("#").isdigit()` on the text as written is false, so there is no
        // caller project (server.py:423-425), and with no call project `#3` has no scope
        // and is refused as not found (session_resolution.py:120-124, server.py:442-446).
        row(
            "hash number padded with control whitespace",
            HOME_BY_ID,
            "\x1f\t #3 \x0b",
            None,
            None,
        ),
        // Python: `str.strip` removes the unit separator, the tab, the space and the line
        // tabulation (session_context.py:352), leaving `#3`, which the call's project scopes
        // (session_context.py:342-347 and 365-374): session 3 of the away project.
        row(
            "hash number padded with control whitespace and the call's project",
            HOME_BY_ID,
            "\x1f\t #3 \x0b",
            Some(AWAY),
            Some((AWAY_THREE, AWAY)),
        ),
    ]);
    assert_eq!(observed, wanted);
}

/// The context's project is the active project the call names, by UUID or name, over the
/// session's own project; an empty name names none. A named project that does not resolve
/// or is deleted gives no context. A session in another project named by `<project>#N`
/// keeps its own project unless the call names one.
#[test]
fn the_calls_project_wins_over_the_sessions_and_an_unresolved_one_relays() {
    let (observed, wanted) = resolve_rows(&[
        row(
            "project by uuid",
            HOME_BY_ID,
            HOME_THREE,
            Some(AWAY),
            Some((HOME_THREE, AWAY)),
        ),
        row(
            "project by name",
            HOME_BY_ID,
            HOME_THREE,
            Some(AWAY_NAME),
            Some((HOME_THREE, AWAY)),
        ),
        row(
            "empty project",
            HOME_BY_ID,
            HOME_THREE,
            Some(""),
            Some((HOME_THREE, HOME)),
        ),
        row(
            "unknown project",
            HOME_BY_ID,
            HOME_THREE,
            Some("synthetic-none"),
            None,
        ),
        row(
            "deleted project by uuid",
            HOME_BY_ID,
            HOME_THREE,
            Some(GONE),
            None,
        ),
        row(
            "deleted project by name",
            HOME_BY_ID,
            HOME_THREE,
            Some(GONE_NAME),
            None,
        ),
        row(
            "session in another project",
            HOME_BY_ID,
            "synthetic-away#3",
            None,
            Some((AWAY_THREE, AWAY)),
        ),
        row(
            "session in another project and the caller's project named",
            HOME_BY_ID,
            "synthetic-away#3",
            Some(HOME),
            Some((AWAY_THREE, HOME)),
        ),
    ]);
    assert_eq!(observed, wanted);
}

/// A plain number of eight or more digits is first a session id prefix, across every
/// project, and only then a sequence number in the caller's project; a shorter one, or one
/// written with `#`, is only a sequence number. Python reads it so in
/// src/gobby/storage/session_resolution.py:104-135, with the caller's project as its scope
/// only for a digit reference (src/gobby/utils/session_context.py:367-374).
#[test]
fn a_long_plain_number_is_an_id_prefix_before_it_is_a_sequence_number() {
    let (observed, wanted) = resolve_rows(&[
        // Python: the one id starting 12345678 (session_resolution.py:110-116), in its own
        // project, though the caller is in the away project.
        row(
            "eight-digit id prefix",
            AWAY_BY_ID,
            "12345678",
            None,
            Some((HOME_DIGITS, HOME)),
        ),
        // Python: `#` makes it a sequence number (session_resolution.py:106-107), and the
        // home project has no session 12345678 (session_resolution.py:129-134).
        row("hashed eight digits", HOME_BY_ID, "#12345678", None, None),
        // Python: under eight digits no prefix is tried (session_resolution.py:110), and
        // the home project has no session 1234567 (session_resolution.py:129-134).
        row("seven-digit number", HOME_BY_ID, "1234567", None, None),
        // Python: no id starts 87654321, so it is session 87654321 of the caller's project
        // (session_resolution.py:118-135).
        row(
            "eight digits that prefix no id",
            AWAY_BY_ID,
            "87654321",
            None,
            Some((AWAY_LONG_SEQ, AWAY)),
        ),
        // Python: the same number in the home project names no session
        // (session_resolution.py:129-134).
        row(
            "eight digits that prefix no id, in another project",
            HOME_BY_ID,
            "87654321",
            None,
            None,
        ),
    ]);
    assert_eq!(observed, wanted);
}

/// Every class the gateway intercepts is a `None` request principal in Python
/// (src/gobby/servers/auth_service.py:484-495), and a `None` principal speaks for any
/// session (src/gobby/mcp_proxy/server.py:484-485). A session that resolves in another
/// project, or other than the one the caller's session header names, is therefore the call's
/// context, not a refusal (server.py:447-452 never fires).
#[test]
fn the_resolver_answers_a_session_of_another_project_for_an_admitted_caller() {
    let (observed, wanted) = resolve_rows(&[
        // Python: a UUID resolves across every project (session_context.py:367-374,
        // session_resolution.py:138-144) and the caller speaks for it.
        row(
            "a session of another project by uuid",
            HOME_BY_ID,
            AWAY_THREE,
            None,
            Some((AWAY_THREE, AWAY)),
        ),
        // Python: the caller's own session (the header) is not the session named, and the
        // caller still speaks for it (server.py:484-485).
        row(
            "a session other than the caller's own",
            &[(SESSION_HEADER, HOME_THREE)],
            AWAY_THREE,
            None,
            Some((AWAY_THREE, AWAY)),
        ),
        // Python: `<project>#N` names another project's session (session_resolution.py:
        // 88-100), with the caller's own session in the home project.
        row(
            "another project's session by number, from the caller's own session",
            &[(SESSION_HEADER, HOME_FOUR)],
            "synthetic-away#3",
            None,
            Some((AWAY_THREE, AWAY)),
        ),
    ]);
    assert_eq!(observed, wanted);
}

/// Text Python reads in a way this resolver does not follow gives no context, so the call
/// relays and Python answers it itself. Each row's comment gives Python's answer.
#[test]
fn text_python_reads_beyond_this_resolver_relays() {
    let (observed, wanted) = resolve_rows(&[
        // Python: `str.isdigit` and `int` read a full-width digit (server.py:424,
        // session_resolution.py:107 and 119), so this is session 3 of the home project.
        row("non-ascii digit", HOME_BY_ID, "#\u{ff13}", None, None),
        // Python: `str.strip` removes a no-break space (session_context.py:352), so this is
        // the id prefix 4d1a, session 3 of the home project.
        row("non-ascii padding", HOME_BY_ID, "4d1a\u{a0}", None, None),
        // Python: no active project has this name (projects.py:614-619), so call_tool
        // answers "project_id ... not found" (server.py:300-311).
        row(
            "non-ascii call project",
            HOME_BY_ID,
            HOME_THREE,
            Some("synthetic-\u{e4}way"),
            None,
        ),
        // Python: Starlette reads the header as latin-1; no project has that id or name
        // (project_context.py:125-140, then projects.py:614-619), so `#3` has no project
        // and is refused as not found (session_resolution.py:120-124, server.py:442-446).
        row(
            "project header outside visible ascii",
            &[(PROJECT_HEADER, "synthetic-hom\u{e9}")],
            "#3",
            None,
            None,
        ),
        // Python: no session has the header's id (project_context.py:92-121), so the
        // project header scopes `#3` to the home project: session 3 of the home project.
        row(
            "session header outside visible ascii",
            &[
                (SESSION_HEADER, "synthetic-sessi\u{f6}n"),
                (PROJECT_HEADER, HOME),
            ],
            "#3",
            None,
            None,
        ),
        // Python: `uuid.UUID` reads the 32 characters through `int(hex, 16)`, sign
        // included, as 04d1a000-0000-4000-8000-000000000001 (uuid_validation.py:8-15); no
        // session has that id or external id, so it is refused as not found
        // (session_resolution.py:138-161, server.py:442-446).
        row(
            "uuid-length text with a sign",
            HOME_BY_ID,
            "+4d1a000000040008000000000000001",
            None,
            None,
        ),
        // Python: the same read takes the underscore as a digit separator, giving
        // 04d1a000-0000-4000-8000-000000000001 again, refused as not found.
        row(
            "uuid-length text with an underscore",
            HOME_BY_ID,
            "4d1a_000000040008000000000000001",
            None,
            None,
        ),
        // Python: the `<project>#N` pattern's `.` takes no newline
        // (session_resolution.py:16 and 87-88), so this is no project's session 1 but a
        // prefix that no session id or external id starts with, refused as not found
        // (session_resolution.py:174-198, server.py:442-446).
        row(
            "a newline in the project part",
            HOME_BY_ID,
            "synthetic\nlined#1",
            None,
            None,
        ),
    ]);
    assert_eq!(observed, wanted);
}

/// 32 characters that Python's `uuid.UUID` reads only through `int(hex, 16)`'s looser
/// syntax relay with no hub lookup and no warning, whether they arrive in the session
/// header, in the project header or as the call's project. A project named by that text,
/// with a session 3, would otherwise resolve by name. Each row's comment gives Python's
/// answer.
#[test]
fn a_doubtful_uuid_in_a_header_or_the_call_project_relays_without_a_hub_lookup() {
    let rows = [
        // Python: `uuid.UUID` reads the sign (uuid_validation.py:8-15), so the session
        // lookup passes the text to the hub, whose uuid input refuses it
        // (_identity_crud.py:106-126). The middleware swallows that error
        // (project_context.py:121-122) and the project header scopes `#3`
        // (project_context.py:124-140, server.py:158-162 and 423-425): session 3 of the home
        // project.
        row(
            "session header",
            &[
                (SESSION_HEADER, "+4d2b000000040008000000000000003"),
                (PROJECT_HEADER, HOME),
            ],
            "#3",
            None,
            None,
        ),
        // Python: the project lookup passes the text to the hub, which refuses it
        // (projects.py:393-398); the middleware swallows that and seeds the raw text
        // (project_context.py:132-140), whose canonicalization raises on the hub again
        // (projects.py:614-616, session_context.py:342-347), so the call fails
        // (server.py:298).
        row(
            "project header",
            &[(PROJECT_HEADER, DOUBT_NAME)],
            "#3",
            None,
            None,
        ),
        // Python: the call's project is canonicalized through the same lookup, which raises
        // on the hub (projects.py:393-398 and 614-616, session_context.py:342), so the call
        // fails (server.py:298) before the name lookup is reached.
        row(
            "call project",
            HOME_BY_ID,
            HOME_THREE,
            Some(DOUBT_NAME),
            None,
        ),
    ];
    let (observed, wanted, logs) = resolve_logged(None, &rows);
    assert_eq!(observed, wanted);
    assert_eq!(logs, Vec::<String>::new());
}

/// The warning line a hub or pool error leaves.
fn hub_warning(sqlstate: &str) -> String {
    format!(
        " WARN gobby_daemon::mcp::caller_sessions: caller session not resolved on the hub; \
         the call relays sqlstate={sqlstate}"
    )
}

/// A hub error gives no context, so the call relays and Python answers it, and its warning
/// carries a fixed message and the error's SQLSTATE, never the caller's text. The hub's uuid
/// input refuses the `urn:uuid:` spelling that Python's `uuid.UUID` reads, so Python's
/// lookup fails on the hub as well: `LocalProjectManager.get` passes the text as written
/// (projects.py:393-398), and the error propagates out of the context seeding
/// (session_context.py:342-347, server.py:298).
#[test]
fn a_hub_error_relays_and_logs_a_fixed_message_with_its_sqlstate() {
    const URN_AWAY: &str = "urn:uuid:4d000000-0000-4000-8000-0000000000b0";
    const URN_HOME: &str = "urn:uuid:4d000000-0000-4000-8000-0000000000a0";
    let rows = [
        row(
            "call project the hub's uuid input refuses",
            HOME_BY_ID,
            HOME_THREE,
            Some(URN_AWAY),
            None,
        ),
        // Python: the project-context middleware swallows the header's error and seeds
        // the raw text (project_context.py:132-140), whose canonicalization then raises
        // on the hub (session_context.py:343-347, projects.py:614-616).
        row(
            "project header the hub's uuid input refuses",
            &[(PROJECT_HEADER, URN_HOME)],
            "#3",
            None,
            None,
        ),
    ];
    let (observed, wanted, logs) = resolve_logged(None, &rows);
    assert_eq!(observed, wanted);
    assert_eq!(logs, vec![hub_warning("22P02"), hub_warning("22P02")]);
}

/// A hub that cannot be reached gives no context, so the call relays, and its warning
/// carries the fixed message with no SQLSTATE and none of the caller's text.
#[test]
fn an_unreachable_hub_relays_and_logs_a_fixed_message() {
    let rows = [row(
        "unreachable hub",
        HOME_BY_ID,
        "synthetic-caller-reference",
        None,
        None,
    )];
    let unreachable = "postgresql://gobby_test:gobby_test@127.0.0.1:1/gobby_test";
    let (observed, wanted, logs) = resolve_logged(Some(unreachable), &rows);
    assert_eq!(observed, wanted);
    assert_eq!(logs, vec![hub_warning("none")]);
}
