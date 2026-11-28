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

use std::sync::Arc;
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
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num) VALUES \
             ('{HOME_THREE}', '{HOME_THREE_EXTERNAL}', '{machine}', 'codex', '{HOME}', 3), \
             ('{HOME_FOUR}', 'twin-external', '{machine}', 'codex', '{HOME}', 4), \
             ('{AWAY_THREE}', 'twin-external', '{machine}', 'codex', '{AWAY}', 3), \
             ('{GONE_ONE}', 'gone-external', '{machine}', 'codex', '{GONE}', 1);"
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
    let run = caller_database();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a tokio runtime");
    let observed = runtime.block_on(async {
        let pool = Pool::build(
            run.url(),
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
    (observed, wanted)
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
