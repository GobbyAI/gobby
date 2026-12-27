//! Liveness and session references read from the hub on every request, with no cached
//! authority: a token is admitted while its session, agent run or managed execution is
//! live and refused `run_inactive` on the next request once it is not. A liveness query
//! that fails reads as not live; a hub that cannot be reached is a 503.

use std::sync::Arc;
use std::time::Duration;

use crate::fixture_database::migrated_database;
use axum::http::{HeaderMap, Method};
use gobby_core::admission::AgentClaims;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::session_ref;
use gobby_daemon::front_door::admission::agent::{AgentAuthority, HubAgentAuthority};
use gobby_daemon::front_door::admission::browser::CapabilityLiveness;
use gobby_test_support::database::RunDatabase;
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};

use super::{
    KEY, KeyHome, MACHINE, Mint, OTHER_PROJECT, PROJECT, RUN, SESSION, UNBOUND, admitted,
    authority_unavailable, decide, mint, refused, run_mint, session_mint,
};

const USER: &str = "4f000000-0000-4000-8000-000000000001";
const PARENT_SESSION: &str = "4a000000-0000-4000-8000-0000000000aa";
const SEQ_SESSION: &str = "4a000000-0000-4000-8000-0000000000bb";
const EXTERNAL_SESSION: &str = "4a000000-0000-4000-8000-0000000000cc";
const FOREIGN_SESSION: &str = "4a000000-0000-4000-8000-0000000000dd";
/// The other project's session holding [`EXTERNAL_SESSION`]'s external id as well.
const TWIN_EXTERNAL_SESSION: &str = "4a000000-0000-4000-8000-0000000000ee";
/// The other project's session whose external id is the UUID [`UUID_EXTERNAL`].
const UUID_EXTERNAL_SESSION: &str = "4a000000-0000-4000-8000-0000000000ff";
const UUID_EXTERNAL: &str = "4b000000-0000-4000-8000-0000000000ff";

fn pool_settings(acquire: Duration) -> PoolSettings {
    PoolSettings {
        max_size: 2,
        application_name: "gobby-gdaemon-admission-agent-test".into(),
        acquire_timeout: acquire,
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a tokio runtime")
}

/// A fresh run database with the schema applied and the user, machine, projects and
/// sessions the tests address, or `None` after printing a skip line.
fn run_database() -> Option<(RunDatabase, postgres::Client)> {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => {
            eprintln!("skipped: DATABASE_URL is not set");
            return None;
        }
        Err(error) => panic!("{error}"),
    };
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("DATABASE_URL names the isolated test hub");
    let run = migrated_database(&guard).expect("start a migrated run database");
    let mut client = connect_readwrite_without_grant(run.url()).expect("connect the run database");
    client
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash) \
                 VALUES ('{USER}', 'agent@example.test', 'Fixture', 'fixture'); \
             INSERT INTO machines (id, hostname, owner_user_id) \
                 VALUES ('{MACHINE}', 'agent-fixture', '{USER}'); \
             INSERT INTO projects (id, name) VALUES \
                 ('{PROJECT}', 'agent-fixture'), ('{OTHER_PROJECT}', 'agent-other'); \
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, \
                                   seq_num) VALUES \
                 ('{SESSION}', 'ext-claimed', '{MACHINE}', 'test', '{PROJECT}', 'active', 41), \
                 ('{PARENT_SESSION}', 'ext-parent', '{MACHINE}', 'test', '{PROJECT}', \
                  'active', 40), \
                 ('{SEQ_SESSION}', 'ext-seq', '{MACHINE}', 'test', '{PROJECT}', 'active', 42), \
                 ('{EXTERNAL_SESSION}', 'provider-native-id', '{MACHINE}', 'test', \
                  '{PROJECT}', 'active', 43), \
                 ('{FOREIGN_SESSION}', 'ext-foreign', '{MACHINE}', 'test', \
                  '{OTHER_PROJECT}', 'active', 42), \
                 ('{TWIN_EXTERNAL_SESSION}', 'provider-native-id', '{MACHINE}', 'test', \
                  '{OTHER_PROJECT}', 'active', 43), \
                 ('{UUID_EXTERNAL_SESSION}', '{UUID_EXTERNAL}', '{MACHINE}', 'test', \
                  '{OTHER_PROJECT}', 'active', 44); \
             INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt, \
                                     status) \
                 VALUES ('{RUN}', '{MACHINE}', '{PARENT_SESSION}', 'claude', 'fixture', \
                         'running');"
        ))
        .expect("insert the fixture rows");
    Some((run, client))
}

/// Classify `token` on the unbound route, with no identity headers, through `authority`.
fn decide_all(
    runtime: &tokio::runtime::Runtime,
    home: &KeyHome,
    authority: &dyn AgentAuthority,
    token: &str,
) -> gobby_core::admission::Admission {
    runtime.block_on(decide(
        token,
        home,
        authority,
        &Method::GET,
        UNBOUND,
        &HeaderMap::new(),
    ))
}

fn hub_authority(run: &RunDatabase) -> HubAgentAuthority {
    let pool = Pool::build(run.url(), pool_settings(Duration::from_secs(5))).expect("a pool");
    HubAgentAuthority::new(Arc::new(pool))
}

#[test]
fn a_session_token_lives_and_dies_with_its_session_row() {
    let Some((run, mut client)) = run_database() else {
        return;
    };
    let runtime = runtime();
    let home = KeyHome::new(&KEY);
    let authority = hub_authority(&run);
    let token = mint(&KEY, session_mint());
    let mut outcomes = Vec::new();
    for status in ["active", "idle", "awaiting_handoff", "expired"] {
        client
            .execute(
                "UPDATE sessions SET status = $1 WHERE id = $2::text::uuid",
                &[&status, &SESSION],
            )
            .expect("set the session status");
        outcomes.push((status, decide_all(&runtime, &home, &authority, &token)));
    }
    assert_eq!(
        outcomes,
        [
            ("active", admitted(session_mint())),
            ("idle", admitted(session_mint())),
            ("awaiting_handoff", admitted(session_mint())),
            ("expired", refused("run_inactive")),
        ]
    );
    client
        .execute(
            "DELETE FROM sessions WHERE id = $1::text::uuid",
            &[&SESSION],
        )
        .expect("delete the session");
    assert_eq!(
        decide_all(&runtime, &home, &authority, &token),
        refused("run_inactive")
    );
}

#[test]
fn a_run_token_lives_and_dies_with_its_agent_run() {
    let Some((run, mut client)) = run_database() else {
        return;
    };
    let runtime = runtime();
    let home = KeyHome::new(&KEY);
    let authority = hub_authority(&run);
    let token = mint(&KEY, run_mint());
    let mut outcomes = Vec::new();
    for status in ["queued", "pending", "running", "completed"] {
        client
            .execute(
                "UPDATE agent_runs SET status = $1 WHERE id = $2::text::uuid",
                &[&status, &RUN],
            )
            .expect("set the run status");
        outcomes.push((status, decide_all(&runtime, &home, &authority, &token)));
    }
    assert_eq!(
        outcomes,
        [
            ("queued", admitted(run_mint())),
            ("pending", admitted(run_mint())),
            ("running", admitted(run_mint())),
            ("completed", refused("run_inactive")),
        ]
    );
}

/// Revokes the managed execution's principal when dropped, so its login role never
/// outlives the test, whether it passes or fails.
struct PrincipalGuard {
    client: postgres::Client,
    execution_id: String,
}

impl Drop for PrincipalGuard {
    fn drop(&mut self) {
        let _ = self.client.query_opt(
            "SELECT gobby_agent_auth.revoke_principal(p_id, 1) \
             FROM (SELECT $1::text::uuid AS p_id) AS execution \
             WHERE EXISTS (SELECT 1 FROM gobby_agent_auth.principal_bindings \
                           WHERE managed_execution_id = execution.p_id \
                             AND revoked_at IS NULL)",
            &[&self.execution_id],
        );
    }
}

#[test]
fn an_execution_token_lives_and_dies_with_its_principal() {
    let Some((run, mut client)) = run_database() else {
        return;
    };
    let runtime = runtime();
    let home = KeyHome::new(&KEY);
    let authority = hub_authority(&run);
    // A fresh execution id per run, so its login role never collides with a leftover.
    let execution_id = uuid::Uuid::new_v4().to_string();
    let execution = Mint {
        kind: Some("tool_chat"),
        agent_run_id: None,
        managed_execution_id: Some(&execution_id),
        ..run_mint()
    };
    let token = mint(&KEY, execution);
    let password = format!("gobby-agent-test-{}", uuid::Uuid::new_v4().simple());
    client
        .query_one(
            "SELECT role_name FROM gobby_agent_auth.issue_tool_principal( \
                 $1::text::uuid, $2::text::uuid, $3::text::uuid, \
                 clock_timestamp() + INTERVAL '10 minutes', $4)",
            &[&execution_id, &SESSION, &MACHINE, &password],
        )
        .expect("issue the managed execution's principal");
    let _guard = PrincipalGuard {
        client: connect_readwrite_without_grant(run.url()).expect("a cleanup connection"),
        execution_id: execution_id.clone(),
    };
    let live = decide_all(&runtime, &home, &authority, &token);
    client
        .query_one(
            "SELECT gobby_agent_auth.revoke_principal($1::text::uuid, 1)",
            &[&execution_id],
        )
        .expect("revoke the principal");
    let revoked = decide_all(&runtime, &home, &authority, &token);
    assert_eq!(
        [live, revoked],
        [admitted(execution), refused("run_inactive")]
    );
}

#[test]
fn a_failing_liveness_query_reads_as_not_live() {
    let Some((run, _client)) = run_database() else {
        return;
    };
    let runtime = runtime();
    let home = KeyHome::new(&KEY);
    let authority = hub_authority(&run);
    // A run id that is not a UUID fails its query, which Python reads as not live.
    let malformed = Mint {
        agent_run_id: Some("not-a-uuid"),
        ..run_mint()
    };
    let malformed_session = Mint {
        session_id: "not-a-uuid",
        ..session_mint()
    };
    assert_eq!(
        [
            decide_all(&runtime, &home, &authority, &mint(&KEY, run_mint())),
            decide_all(&runtime, &home, &authority, &mint(&KEY, malformed)),
            decide_all(&runtime, &home, &authority, &mint(&KEY, malformed_session)),
        ],
        [
            admitted(run_mint()),
            refused("run_inactive"),
            refused("run_inactive"),
        ]
    );
}

/// The class B check on the same authority keeps a read that failed apart from a run or a
/// session that ended.
#[test]
fn the_class_b_check_tells_a_failed_read_from_an_ended_capability() {
    let Some((run, mut client)) = run_database() else {
        return;
    };
    let runtime = runtime();
    let authority = hub_authority(&run);
    let owned_by_run = AgentClaims {
        kind: "agent_run".into(),
        session_id: SESSION.into(),
        project_id: PROJECT.into(),
        machine_id: MACHINE.into(),
        agent_run_id: Some(RUN.into()),
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    };
    let owned_by_session = AgentClaims {
        kind: "session".into(),
        agent_run_id: None,
        ..owned_by_run.clone()
    };
    let read = |authority: &dyn CapabilityLiveness| {
        [&owned_by_run, &owned_by_session]
            .map(|claims| runtime.block_on(authority.try_is_live(claims)).ok())
    };

    let live = read(&authority);
    client
        .batch_execute(&format!(
            "UPDATE agent_runs SET status = 'cancelled' WHERE id = '{RUN}'; \
             UPDATE sessions SET status = 'expired' WHERE id = '{SESSION}';"
        ))
        .expect("end the run and the session");
    let ended = read(&authority);
    client
        .batch_execute(
            "ALTER TABLE agent_runs RENAME TO agent_runs_moved; \
             ALTER TABLE sessions RENAME TO sessions_moved;",
        )
        .expect("make both reads fail");
    let failed = read(&authority);
    let pool = Pool::build(
        "postgresql://test@127.0.0.1:1/test",
        pool_settings(Duration::from_secs(1)),
    )
    .expect("a lazy pool");
    let unreachable = read(&HubAgentAuthority::new(Arc::new(pool)));

    assert_eq!(
        [live, ended, failed, unreachable],
        [[Some(true); 2], [Some(false); 2], [None; 2], [None; 2]]
    );
}

#[test]
fn an_unreachable_hub_is_a_503_and_never_an_admission() {
    let runtime = runtime();
    let home = KeyHome::new(&KEY);
    let pool = Pool::build(
        "postgresql://test@127.0.0.1:1/test",
        pool_settings(Duration::from_secs(1)),
    )
    .expect("a lazy pool");
    let authority = HubAgentAuthority::new(Arc::new(pool));
    for claims in [run_mint(), session_mint()] {
        assert_eq!(
            decide_all(&runtime, &home, &authority, &mint(&KEY, claims)),
            authority_unavailable()
        );
    }
}

#[test]
fn session_references_resolve_as_python_resolves_them() {
    let Some((run, _client)) = run_database() else {
        return;
    };
    let runtime = runtime();
    let authority = hub_authority(&run);
    let resolve = |reference: &str| {
        runtime
            .block_on(authority.resolve_session(reference, PROJECT))
            .expect("the hub is reachable")
    };
    // Every fixture session shares its first 34 characters; one more names one session.
    let prefix = &SEQ_SESSION[..35];
    let upper = SEQ_SESSION.to_uppercase();
    let resolved: Vec<(&str, Option<String>)> = [
        "#42",
        "42",
        SEQ_SESSION,
        upper.as_str(),
        prefix,
        "provider-native-id",
        "provider-native",
        "#99",
        "",
    ]
    .into_iter()
    .map(|reference| (reference, resolve(reference)))
    .collect();
    let owned = |id: &str| Some(id.to_owned());
    assert_eq!(
        resolved,
        [
            ("#42", owned(SEQ_SESSION)),
            ("42", owned(SEQ_SESSION)),
            (SEQ_SESSION, owned(SEQ_SESSION)),
            (upper.as_str(), owned(SEQ_SESSION)),
            (prefix, owned(SEQ_SESSION)),
            ("provider-native-id", owned(EXTERNAL_SESSION)),
            ("provider-native", owned(EXTERNAL_SESSION)),
            ("#99", None),
            ("", None),
        ]
    );
}

#[test]
fn a_session_reference_never_resolves_into_another_project() {
    let Some((run, _client)) = run_database() else {
        return;
    };
    let runtime = runtime();
    let authority = hub_authority(&run);
    let resolve = |reference: &str, project: &str| {
        runtime
            .block_on(authority.resolve_session(reference, project))
            .expect("the hub is reachable")
    };
    // Both projects have a session numbered 42; each `#42` names its own project's.
    assert_eq!(
        [resolve("#42", PROJECT), resolve("#42", OTHER_PROJECT)],
        [
            Some(SEQ_SESSION.to_owned()),
            Some(FOREIGN_SESSION.to_owned())
        ]
    );
}

#[test]
fn a_session_reference_with_no_project_resolves_across_projects() {
    let Some((run, _client)) = run_database() else {
        return;
    };
    let runtime = runtime();
    let pool = Pool::build(run.url(), pool_settings(Duration::from_secs(5))).expect("a pool");
    let client = runtime.block_on(pool.get()).expect("a pooled connection");
    let resolve = |reference: &str, project: Option<&str>| {
        runtime
            .block_on(session_ref::resolve(&client, reference, project))
            .expect("the hub is reachable")
    };
    let owned = |id: &str| Some(id.to_owned());
    // Each row: the reference, then its answer with no project and in the token's project.
    let rows = [
        (SEQ_SESSION, owned(SEQ_SESSION), owned(SEQ_SESSION)),
        (&SEQ_SESSION[..35], owned(SEQ_SESSION), owned(SEQ_SESSION)),
        // An external id held only in another project.
        ("ext-foreign", owned(FOREIGN_SESSION), None),
        (UUID_EXTERNAL, owned(UUID_EXTERNAL_SESSION), None),
        // An external id held in both projects is ambiguous with no project.
        ("provider-native-id", None, owned(EXTERNAL_SESSION)),
        ("provider-native", None, owned(EXTERNAL_SESSION)),
        // A sequence number needs a project; a qualified one names its own.
        ("#42", None, owned(SEQ_SESSION)),
        ("42", None, owned(SEQ_SESSION)),
        (
            "agent-other#42",
            owned(FOREIGN_SESSION),
            owned(FOREIGN_SESSION),
        ),
        ("", None, None),
    ];
    let resolved: Vec<_> = rows
        .iter()
        .map(|(reference, _, _)| {
            (
                *reference,
                resolve(reference, None),
                resolve(reference, Some(PROJECT)),
            )
        })
        .collect();
    assert_eq!(resolved, rows);
}

/// Sessions sharing an external id across projects.
const CROSS_TWIN_A: &str = "4c000000-0000-4000-8000-0000000000a1";
const CROSS_TWIN_B: &str = "4c000000-0000-4000-8000-0000000000a2";
const CROSS_TWIN_EXTERNAL: &str = "4d000000-0000-4000-8000-000000000001";
/// Sessions sharing an external id inside [`PROJECT`].
const LOCAL_TWIN_A: &str = "4c000000-0000-4000-8000-0000000000c3";
const LOCAL_TWIN_B: &str = "4c000000-0000-4000-8000-0000000000c4";
const LOCAL_TWIN_EXTERNAL: &str = "4d000000-0000-4000-8000-000000000002";
/// Four sessions in [`PROJECT`] whose external ids share the prefix `quad-`.
const QUAD: [&str; 4] = [
    "4e000000-0000-4000-8000-000000000001",
    "4e000000-0000-4000-8000-000000000002",
    "4e000000-0000-4000-8000-000000000003",
    "4e000000-0000-4000-8000-000000000004",
];

/// Python's text for an ambiguous reference, with its ids in any order: the resolver's
/// queries carry no ordering, in Python and here alike. `shown` distinct ids from `among`
/// sit between `before` and `after`.
struct Unordered<'a> {
    before: String,
    among: &'a [&'a str],
    shown: usize,
    after: &'a str,
}

impl Unordered<'_> {
    fn matches(&self, text: &str) -> bool {
        let Some(middle) = text
            .strip_prefix(self.before.as_str())
            .and_then(|rest| rest.strip_suffix(self.after))
        else {
            return false;
        };
        let mut ids: Vec<&str> = middle.split(", ").collect();
        let shown = ids.len();
        ids.sort_unstable();
        ids.dedup();
        shown == self.shown && ids.len() == shown && ids.iter().all(|id| self.among.contains(id))
    }
}

#[test]
fn a_session_reference_that_names_no_session_carries_pythons_text() {
    let Some((run, mut client)) = run_database() else {
        return;
    };
    let quad_rows: Vec<String> = QUAD
        .iter()
        .enumerate()
        .map(|(index, id)| {
            format!(
                "('{id}', 'quad-{index}', '{MACHINE}', 'test', '{PROJECT}', 'active', {})",
                60 + index
            )
        })
        .collect();
    client
        .batch_execute(&format!(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, \
                                   seq_num) VALUES \
                 ('{CROSS_TWIN_A}', '{CROSS_TWIN_EXTERNAL}', '{MACHINE}', 'test', '{PROJECT}', \
                  'active', 50), \
                 ('{CROSS_TWIN_B}', '{CROSS_TWIN_EXTERNAL}', '{MACHINE}', 'test', \
                  '{OTHER_PROJECT}', 'active', 50), \
                 ('{LOCAL_TWIN_A}', '{LOCAL_TWIN_EXTERNAL}', '{MACHINE}', 'test', '{PROJECT}', \
                  'active', 51), \
                 ('{LOCAL_TWIN_B}', '{LOCAL_TWIN_EXTERNAL}', '{MACHINE}', 'other', '{PROJECT}', \
                  'active', 52), \
                 {};",
            quad_rows.join(", ")
        ))
        .expect("insert the ambiguity rows");
    let runtime = runtime();
    let pool = Pool::build(run.url(), pool_settings(Duration::from_secs(5))).expect("a pool");
    let pooled = runtime.block_on(pool.get()).expect("a pooled connection");
    let resolve = |reference: &str, project: Option<&str>| {
        runtime
            .block_on(session_ref::resolve_reference(&pooled, reference, project))
            .map_err(|error| error.to_string())
    };

    // A sequence number is read as Python's `int()` reads it: any script's decimal digits,
    // mixed or zero-padded.
    let resolved = [
        ("#\u{664}\u{662}", Some(PROJECT)),
        ("\u{664}\u{662}", Some(PROJECT)),
        ("#4\u{662}", Some(PROJECT)),
        ("#0042", Some(PROJECT)),
        ("agent-other#0042", None),
        (CROSS_TWIN_EXTERNAL, Some(PROJECT)),
    ]
    .map(|(reference, project)| resolve(reference, project));
    let id = |id: &str| Ok(id.to_owned());
    assert_eq!(
        resolved,
        [
            id(SEQ_SESSION),
            id(SEQ_SESSION),
            id(SEQ_SESSION),
            id(SEQ_SESSION),
            id(FOREIGN_SESSION),
            id(CROSS_TWIN_A),
        ]
    );

    let not_in_project = |seq: &str| {
        format!(
            "Session #{seq} not found in project. #N refs are project-scoped; address a \
             session in another project as '<project>#N' (project name or UUID) or by its \
             full session UUID."
        )
    };
    let project_required = "Cannot resolve session #42: project context is required for #N \
                            lookups. Pass a full UUID or ensure project context is set.";
    let too_many = "Exceeds the limit (4300 digits) for integer string conversion: value has \
                    4301 digits; use sys.set_int_max_str_digits() to increase the limit";
    let long_number = "1".repeat(4301);
    let hashed_long = format!("#{long_number}");
    let qualified_long = format!("agent-other#{long_number}");
    let superscripts = format!("#{}", "\u{b2}".repeat(300));
    let missing_uuid = "4a000000-0000-4000-8000-000000000999";
    let refused = [
        ("", None, "Empty session reference".to_owned()),
        (
            "nowhere#42",
            None,
            "Cannot resolve session 'nowhere#42': project 'nowhere' not found".to_owned(),
        ),
        (
            "agent-other#0099",
            None,
            "Session #99 not found in project 'agent-other'".to_owned(),
        ),
        ("#42", None, project_required.to_owned()),
        ("#\u{664}\u{662}", None, project_required.to_owned()),
        ("#0099", Some(PROJECT), not_in_project("99")),
        (
            "#99999999999999999999",
            Some(PROJECT),
            not_in_project("99999999999999999999"),
        ),
        // `isdigit` takes superscript and circled digits; `int()` refuses them before any
        // project is needed, quoting at most 200 characters of the literal's repr.
        (
            "#\u{b2}",
            Some(PROJECT),
            "invalid literal for int() with base 10: '\u{b2}'".to_owned(),
        ),
        (
            "\u{2460}",
            None,
            "invalid literal for int() with base 10: '\u{2460}'".to_owned(),
        ),
        (
            superscripts.as_str(),
            Some(PROJECT),
            format!(
                "invalid literal for int() with base 10: '{}",
                "\u{b2}".repeat(199)
            ),
        ),
        (hashed_long.as_str(), Some(PROJECT), too_many.to_owned()),
        (qualified_long.as_str(), None, too_many.to_owned()),
        (
            missing_uuid,
            Some(PROJECT),
            format!("Session '{missing_uuid}' not found"),
        ),
        (
            "zz-nothing",
            Some(PROJECT),
            "Session 'zz-nothing' not found".to_owned(),
        ),
    ];
    let answers: Vec<_> = refused
        .iter()
        .map(|(reference, project, _)| resolve(reference, *project))
        .collect();
    let expected: Vec<_> = refused
        .iter()
        .map(|(_, _, text)| Err(text.clone()))
        .collect();
    assert_eq!(answers, expected);

    let disambiguate = "). Pass the primary-key UUID to disambiguate.";
    let quad_after = format!("...{disambiguate}");
    let ext_ids = [EXTERNAL_SESSION, TWIN_EXTERNAL_SESSION];
    let ext_prefix_ids = [SESSION, PARENT_SESSION, SEQ_SESSION];
    let ambiguous = [
        (
            CROSS_TWIN_EXTERNAL,
            None,
            Unordered {
                before: format!(
                    "Ambiguous session reference '{CROSS_TWIN_EXTERNAL}' \u{2014} external_id \
                     matches 2 sessions in database (ids: "
                ),
                among: &[CROSS_TWIN_A, CROSS_TWIN_B],
                shown: 2,
                after: disambiguate,
            },
        ),
        (
            LOCAL_TWIN_EXTERNAL,
            Some(PROJECT),
            Unordered {
                before: format!(
                    "Ambiguous session reference '{LOCAL_TWIN_EXTERNAL}' \u{2014} external_id \
                     matches 2 sessions in project {PROJECT} (ids: "
                ),
                among: &[LOCAL_TWIN_A, LOCAL_TWIN_B],
                shown: 2,
                after: disambiguate,
            },
        ),
        (
            "4c000000-0000-4000-8000-0000000000a",
            None,
            Unordered {
                before: "Ambiguous session '4c000000-0000-4000-8000-0000000000a' matches: "
                    .to_owned(),
                among: &[CROSS_TWIN_A, CROSS_TWIN_B],
                shown: 2,
                after: "...",
            },
        ),
        (
            "provider-native",
            None,
            Unordered {
                before: "Ambiguous session prefix 'provider-native' \u{2014} external_id \
                         prefix matches 2 sessions in database (ids: "
                    .to_owned(),
                among: &ext_ids,
                shown: 2,
                after: disambiguate,
            },
        ),
        (
            "ext-",
            Some(PROJECT),
            Unordered {
                before: format!(
                    "Ambiguous session prefix 'ext-' \u{2014} external_id prefix matches 3 \
                     sessions in project {PROJECT} (ids: "
                ),
                among: &ext_prefix_ids,
                shown: 3,
                after: disambiguate,
            },
        ),
        (
            "quad-",
            Some(PROJECT),
            Unordered {
                before: format!(
                    "Ambiguous session prefix 'quad-' \u{2014} external_id prefix matches 4 \
                     sessions in project {PROJECT} (ids: "
                ),
                among: &QUAD,
                shown: 3,
                after: &quad_after,
            },
        ),
    ];
    for (reference, project, text) in &ambiguous {
        let answer = resolve(reference, *project);
        assert!(
            answer.as_ref().is_err_and(|error| text.matches(error)),
            "{reference:?} in {project:?}: {answer:?}"
        );
    }
}
