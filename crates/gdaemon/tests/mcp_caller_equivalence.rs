//! The gateway's caller-data decisions give Python's answer for every caller kind.
//!
//! The expected column is `tests/fixtures/gw2_caller_equivalence.json`, which the Python
//! test `tests/servers/test_gw2_caller_equivalence.py` pins to what the assembled Python
//! app answers for each caller kind. For each kind this test builds the verified caller
//! and asserts that the data predicates the gateway decides with give the same answers:
//!
//! - whether the policy pass runs without the wrapper marker: the credential's bound session;
//! - whether the policy op accepts the authority: the authority's wire field set;
//! - whether the authority is bound to one session: its wire `session_id`;
//! - the worker's database-scope user: its wire `scope_user_id`;
//! - the cancel namespace: the credential's bound session;
//! - the caller scope daemon-owned work inherits from a launch: the daemon-owned
//!   authority's `launcher_bound` and `launcher_user_id`.
//!
//! A credential with no outbound form is relayed whole to Python before any of the first
//! five sites, so for it the test asserts the relay instead. The enumeration is a `match`
//! over every caller kind with no wildcard arm, so a kind added later fails to compile
//! until it has a row here. Also here: the authority each verified credential yields, its
//! wire form, and the machine-owner lookup, all against the isolated test hub.
//!
//! A run that cannot reach the test hub fails.

use std::time::Duration;

use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Request};
use gobby_core::admission::{Admission, AgentClaims, Caller, Confinement, LauncherScope};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::SchemaRunner;
use gobby_daemon::front_door::auth::KeyIdentity;
use gobby_daemon::front_door::internal_call::VerifiedCredential;
use gobby_daemon::mcp::authority::{
    AuthorityClass, AuthorityError, DaemonOwnedAuthority, EffectAuthority, bound_session,
    machine_owner, verified_user_id,
};
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value as Json, json};

const FIXTURE: &str = include_str!("../../../tests/fixtures/gw2_caller_equivalence.json");
const SESSION: &str = "4f100000-0000-4000-8000-0000000000c1";
const PROJECT: &str = "4f100000-0000-4000-8000-0000000000d1";
const RUN: &str = "4f100000-0000-4000-8000-0000000000e1";
const BEARER: &str = "Bearer gobby-agent-v1.eyJraW5kIjoiYWdlbnQifQ.c2ln";

/// A run database. With `schema`, it has the hub schema, the fixture's owner and the
/// machine that owner owns; without, every hub query against it fails.
fn run_database(fixture: &Json, schema: bool) -> RunDatabase {
    let url = database_url_for_tests().expect("DATABASE_URL names the isolated test hub");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("DATABASE_URL names the isolated test hub");
    let run = start_run_database(&guard).expect("start a run database");
    if schema {
        let mut client =
            connect_readwrite_without_grant(run.url()).expect("connect the run database");
        SchemaRunner::new(&mut client, "public")
            .expect("a schema runner")
            .with_catalog_lock_wait(
                SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            )
            .apply()
            .expect("apply the schema");
        let owner = text(&fixture["owner_user_id"]);
        let machine = text(&fixture["owned_machine_id"]);
        client
            .batch_execute(&format!(
                "INSERT INTO users (id, email, name, password_hash) \
                 VALUES ('{owner}', 'caller-equivalence@example.test', 'Synthetic', 'synthetic'); \
                 INSERT INTO machines (id, hostname, owner_user_id) \
                 VALUES ('{machine}', 'synthetic-host', '{owner}');"
            ))
            .expect("seed the owner and its machine");
    }
    run
}

fn pool(run: &RunDatabase) -> Pool {
    Pool::build(
        run.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-mcp-caller-equivalence-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("a run database pool")
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a tokio runtime")
}

fn fixture() -> Json {
    serde_json::from_str(FIXTURE).expect("the equivalence fixture is JSON")
}

fn text(value: &Json) -> String {
    value.as_str().expect("a fixture string").to_owned()
}

fn header_map(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in pairs {
        headers.append(
            HeaderName::from_bytes(name.as_bytes()).expect("a fixture header name"),
            HeaderValue::from_str(value).expect("a fixture header value"),
        );
    }
    headers
}

fn agent(kind: &str, machine_id: &str) -> Caller {
    let agent_run_id = (kind != "session").then(|| RUN.to_owned());
    Caller::Agent(AgentClaims {
        kind: kind.into(),
        session_id: SESSION.into(),
        project_id: PROJECT.into(),
        machine_id: machine_id.into(),
        agent_run_id,
        managed_execution_id: None,
        iat: 1_700_000_000,
        exp: 1_700_003_600,
    })
}

/// The verified caller of one fixture request case.
fn request_caller(fixture: &Json, case: &str, inputs: &Json) -> Caller {
    let machine = |row: &Json| {
        if row.as_bool() == Some(true) {
            text(&fixture["owned_machine_id"])
        } else {
            text(&fixture["unknown_machine_id"])
        }
    };
    match case {
        "api_key" => Caller::ApiKey {
            user_id: text(&inputs["user_id"]),
            machine_id: text(&inputs["machine_id"]),
            key_id: "equivalence-key".into(),
        },
        "break_glass" => Caller::BreakGlass,
        "browser" => Caller::Browser {
            user_id: text(&inputs["user_id"]),
        },
        "browser_confined" => Caller::BrowserConfined(Confinement {
            user_id: text(&inputs["user_id"]),
            project_id: PROJECT.into(),
            session_id: (inputs["bound_session"].as_bool() == Some(true))
                .then(|| SESSION.to_owned()),
            run_id: None,
            expires_at: 1_700_003_600,
        }),
        _ => agent(&text(&inputs["kind"]), &machine(&inputs["machine_row"])),
    }
}

/// The credential the front door verified for `caller`, as admission attaches it.
fn credential(caller: &Caller) -> Option<VerifiedCredential> {
    match caller {
        Caller::ApiKey {
            user_id,
            machine_id,
            key_id,
        } => Some(VerifiedCredential::ApiKey(KeyIdentity {
            user_id: user_id.clone(),
            machine_id: machine_id.clone(),
            key_id: key_id.clone(),
        })),
        Caller::Browser { .. } => Some(VerifiedCredential::BrowserCookie("tok-a".into())),
        Caller::BrowserConfined(_) => {
            Some(VerifiedCredential::BrowserConfinedCookie("tok-b".into()))
        }
        Caller::Agent(claims) => Some(VerifiedCredential::Bearer {
            authorization: HeaderValue::from_static(BEARER),
            bound: header_map(&[("x-gobby-session-id", &claims.session_id)]),
        }),
        Caller::BreakGlass
        | Caller::Internal { .. }
        | Caller::DaemonOwned { .. }
        | Caller::AgentRenewal(_)
        | Caller::RuntimeGrant(_) => None,
    }
}

fn inbound(caller: &Caller, credential: Option<VerifiedCredential>) -> Parts {
    let mut parts = Request::new(()).into_parts().0;
    parts.extensions.insert(Admission::Admitted(caller.clone()));
    if let Some(credential) = credential {
        parts.extensions.insert(credential);
    }
    parts
}

/// Where a caller kind meets the gateway's decision sites.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// Its credential is forwarded, so every site decides for it.
    Outbound,
    /// Its request is relayed whole to Python before any site.
    Relayed,
    /// No request yields it.
    Unrequested,
}

/// Every caller kind, with no wildcard arm.
fn reach(caller: &Caller) -> Reach {
    match caller {
        Caller::ApiKey { .. } | Caller::Browser { .. } | Caller::Agent(_) => Reach::Outbound,
        Caller::BreakGlass | Caller::BrowserConfined(_) => Reach::Relayed,
        // A renewal bearer and a runtime grant are admitted only on the runtime handshake
        // and the grant routes, so no gateway request yields them.
        Caller::Internal { .. }
        | Caller::DaemonOwned { .. }
        | Caller::AgentRenewal(_)
        | Caller::RuntimeGrant(_) => Reach::Unrequested,
    }
}

/// The scope daemon-owned work launched by `launcher` inherits, as the daemon-owned
/// authority's wire carries it.
fn launched(launcher: Option<&Caller>, owner: Option<String>) -> (Json, Caller) {
    let owned = Caller::daemon_owned(launcher, owner, None);
    let wire = DaemonOwnedAuthority::from_caller(&owned).map(|authority| authority.to_wire());
    let scope = match wire {
        Some(wire) => json!({"bound": wire["launcher_bound"], "user_id": wire["launcher_user_id"]}),
        None => Json::Null,
    };
    (scope, owned)
}

/// The decisions the gateway makes for one request case, in the fixture's shape.
async fn decisions(db: &Pool, caller: &Caller) -> Json {
    let parts = inbound(caller, credential(caller));
    let authority = EffectAuthority::from_verified(&parts, db).await;
    let namespace = bound_session(caller).is_some();
    let owner = match caller {
        Caller::Agent(claims) => machine_owner(db, &claims.machine_id).await,
        _ => None,
    };
    let (launched_scope, owned) = launched(Some(caller), owner);
    let (relaunched_scope, _) = launched(Some(&owned), None);
    let mut answers = json!({
        "workflow_enforced": namespace,
        "cancel_namespace": namespace,
        "launched_scope": launched_scope,
        "relaunched_scope": relaunched_scope,
    });
    match (reach(caller), authority) {
        (Reach::Outbound, Ok(authority)) => {
            let wire = authority.to_wire();
            // A wire without the key answers a value no fixture holds, so it never matches.
            let user = wire
                .get("scope_user_id")
                .cloned()
                .unwrap_or_else(|| json!({"missing": "scope_user_id"}));
            answers["scope_user_id"] = user.clone();
            answers["session_bound"] = json!(wire.get("session_id").is_some_and(|s| !s.is_null()));
            answers["scope"] = json!({"bound": true, "user_id": user});
        }
        (_, outcome) => answers["authority"] = json!(format!("{:?}", outcome.map(|a| a.class()))),
    }
    answers
}

/// Python's answers for one request case, in the same shape.
fn expected(python: &Json, reach: Reach) -> Json {
    let mut answers = json!({
        "workflow_enforced": python["workflow_enforced"],
        "cancel_namespace": python["cancel_namespace"],
        "launched_scope": python["launched_scope"],
        "relaunched_scope": python["relaunched_scope"],
    });
    match reach {
        Reach::Outbound => {
            answers["scope_user_id"] = python["resolved_user_id"].clone();
            answers["session_bound"] = json!(python["speaks_for_foreign_session"] == json!(false));
            answers["scope"] = python["scope"].clone();
        }
        Reach::Relayed => {
            answers["authority"] = json!(format!(
                "{:?}",
                Err::<AuthorityClass, _>(AuthorityError::NoOutboundForm)
            ));
        }
        Reach::Unrequested => {
            answers["authority"] = json!(format!(
                "{:?}",
                Err::<AuthorityClass, _>(AuthorityError::Missing)
            ));
        }
    }
    answers
}

#[test]
fn every_caller_kind_decides_as_python_does() {
    let fixture = fixture();
    let run = run_database(&fixture, true);
    let observed = runtime().block_on(async {
        let db = pool(&run);
        let mut observed = Vec::new();
        for row in fixture["requests"].as_array().expect("request cases") {
            let case = text(&row["case"]);
            let caller = request_caller(&fixture, &case, &row["inputs"]);
            let actual = decisions(&db, &caller).await;
            observed.push((case, actual, expected(&row["python"], reach(&caller))));
        }
        let internal = Caller::Internal {
            family: "synthetic",
            on_behalf: None,
        };
        let parts = inbound(&internal, None);
        let internal_authority = EffectAuthority::from_verified(&parts, &db)
            .await
            .map(|a| a.class());
        let unlaunched = launched(None, None).0;
        let by_internal = launched(Some(&internal), None).0;
        let owned = Caller::daemon_owned(None, None, None);
        let owned_parts = inbound(&owned, None);
        let owned_authority = EffectAuthority::from_verified(&owned_parts, &db)
            .await
            .map(|a| a.class());
        observed.push((
            "internal".to_owned(),
            json!({"authority": format!("{internal_authority:?}"), "launched_scope": by_internal}),
            json!({
                "authority": format!("{:?}", Err::<AuthorityClass, _>(AuthorityError::Missing)),
                "launched_scope": fixture["unlaunched_scope"],
            }),
        ));
        observed.push((
            "daemon_owned_unlaunched".to_owned(),
            json!({"authority": format!("{owned_authority:?}"), "launched_scope": unlaunched}),
            json!({
                "authority": format!("{:?}", Err::<AuthorityClass, _>(AuthorityError::Missing)),
                "launched_scope": fixture["unlaunched_scope"],
            }),
        ));
        observed
    });

    assert!(observed.len() >= 10, "every caller kind has a case");
    for (case, actual, wanted) in observed {
        assert_eq!(actual, wanted, "caller case {case}");
    }
}

#[test]
fn each_verified_credential_yields_its_authority_with_its_exact_fields() {
    let fixture = fixture();
    let owner = text(&fixture["owner_user_id"]);
    let owned_machine = text(&fixture["owned_machine_id"]);
    let unknown_machine = text(&fixture["unknown_machine_id"]);
    let run = run_database(&fixture, true);
    let api_key = Caller::ApiKey {
        user_id: owner.clone(),
        machine_id: owned_machine.clone(),
        key_id: "equivalence-key".into(),
    };
    let browser = Caller::Browser {
        user_id: owner.clone(),
    };
    let rows = vec![
        ("api key", api_key),
        ("class A cookie", browser),
        ("agent token", agent("agent_run", &owned_machine)),
        ("session token", agent("session", &owned_machine)),
        (
            "agent token, unknown machine",
            agent("agent_run", &unknown_machine),
        ),
    ];

    let observed = runtime().block_on(async {
        let db = pool(&run);
        let mut observed = Vec::new();
        for (label, caller) in &rows {
            let parts = inbound(caller, credential(caller));
            let authority = EffectAuthority::from_verified(&parts, &db).await;
            observed.push((
                *label,
                authority.as_ref().map(|a| a.class()).ok(),
                authority.map(|a| a.to_wire()).ok(),
            ));
        }
        let confined = Caller::BrowserConfined(Confinement {
            user_id: owner.clone(),
            project_id: PROJECT.into(),
            session_id: Some(SESSION.into()),
            run_id: None,
            expires_at: 1_700_003_600,
        });
        let refusals = vec![
            (
                "break-glass",
                EffectAuthority::from_verified(&inbound(&Caller::BreakGlass, None), &db).await,
            ),
            (
                "confined cookie",
                EffectAuthority::from_verified(&inbound(&confined, credential(&confined)), &db)
                    .await,
            ),
            (
                "api key with no verified credential",
                EffectAuthority::from_verified(&inbound(&rows[0].1, None), &db).await,
            ),
            (
                "no admission",
                EffectAuthority::from_verified(&Request::new(()).into_parts().0, &db).await,
            ),
        ];
        let refusals: Vec<_> = refusals
            .into_iter()
            .map(|(label, outcome)| (label, outcome.map(|a| a.class())))
            .collect();
        (observed, refusals)
    });

    let agent_wire = |kind: &str, machine: &str, user: Json| {
        json!({
            "class": "agent",
            "session_id": SESSION,
            "agent_run_id": if kind == "session" { Json::Null } else { json!(RUN) },
            "project_id": PROJECT,
            "machine_id": machine,
            "scope_user_id": user,
        })
    };
    assert_eq!(
        observed,
        (
            vec![
                (
                    "api key",
                    Some(AuthorityClass::ApiKey),
                    Some(json!({"class": "api_key", "scope_user_id": owner})),
                ),
                (
                    "class A cookie",
                    Some(AuthorityClass::Browser),
                    Some(json!({"class": "browser", "scope_user_id": owner})),
                ),
                (
                    "agent token",
                    Some(AuthorityClass::Agent),
                    Some(agent_wire("agent_run", &owned_machine, json!(owner))),
                ),
                (
                    "session token",
                    Some(AuthorityClass::Agent),
                    Some(agent_wire("session", &owned_machine, json!(owner))),
                ),
                (
                    "agent token, unknown machine",
                    Some(AuthorityClass::Agent),
                    Some(agent_wire("agent_run", &unknown_machine, Json::Null)),
                ),
            ],
            vec![
                ("break-glass", Err(AuthorityError::NoOutboundForm)),
                ("confined cookie", Err(AuthorityError::NoOutboundForm)),
                (
                    "api key with no verified credential",
                    Err(AuthorityError::Missing)
                ),
                ("no admission", Err(AuthorityError::Missing)),
            ],
        )
    );
}

#[test]
fn the_daemon_owned_authority_writes_each_launcher_scope_on_its_wire() {
    let scopes = [
        (LauncherScope::unbound(), false, Json::Null),
        (
            LauncherScope::bound(Some("synthetic-user".into())),
            true,
            json!("synthetic-user"),
        ),
        (LauncherScope::bound(None), true, Json::Null),
    ];
    let mut actual = Vec::new();
    let mut wanted = Vec::new();
    for (launcher, bound, user) in scopes {
        let caller = Caller::DaemonOwned {
            pipeline_execution_id: Some("synthetic-execution".into()),
            launcher,
        };
        let authority = DaemonOwnedAuthority::from_caller(&caller);
        let effect = authority.clone().map(EffectAuthority::daemon_owned);
        actual.push((
            authority.map(|a| a.to_wire()),
            effect.as_ref().map(|a| a.class()),
            effect.map(|a| a.to_wire()),
        ));
        let wire = json!({
            "class": "daemon_owned",
            "pipeline_execution_id": "synthetic-execution",
            "launcher_bound": bound,
            "launcher_user_id": user,
        });
        wanted.push((
            Some(wire.clone()),
            Some(AuthorityClass::DaemonOwned),
            Some(wire),
        ));
    }

    assert_eq!(actual, wanted);
}

#[test]
fn machine_owner_reads_the_row_and_answers_none_for_a_missing_row_or_a_failed_query() {
    let fixture = fixture();
    let schema = run_database(&fixture, true);
    let bare = run_database(&fixture, false);
    let owned = text(&fixture["owned_machine_id"]);
    let unknown = text(&fixture["unknown_machine_id"]);

    let observed = runtime().block_on(async {
        let db = pool(&schema);
        let failing = pool(&bare);
        vec![
            ("owned row", machine_owner(&db, &owned).await),
            ("missing row", machine_owner(&db, &unknown).await),
            ("not a machine id", machine_owner(&db, "not-a-uuid").await),
            ("failed query", machine_owner(&failing, &owned).await),
        ]
    });

    assert_eq!(
        observed,
        vec![
            ("owned row", Some(text(&fixture["owner_user_id"]))),
            ("missing row", None),
            ("not a machine id", None),
            ("failed query", None),
        ]
    );
}

#[test]
fn the_credential_field_reads_name_only_what_the_credential_carries() {
    let confined = Caller::BrowserConfined(Confinement {
        user_id: "synthetic-user".into(),
        project_id: PROJECT.into(),
        session_id: Some(SESSION.into()),
        run_id: None,
        expires_at: 1_700_003_600,
    });
    let callers = [
        (
            "api key",
            Caller::ApiKey {
                user_id: "synthetic-user".into(),
                machine_id: "m".into(),
                key_id: "k".into(),
            },
        ),
        ("break-glass", Caller::BreakGlass),
        (
            "browser",
            Caller::Browser {
                user_id: "synthetic-user".into(),
            },
        ),
        ("confined", confined),
        ("agent", agent("agent_run", "m")),
        (
            "internal",
            Caller::Internal {
                family: "synthetic",
                on_behalf: None,
            },
        ),
        ("daemon-owned", Caller::daemon_owned(None, None, None)),
    ];

    let actual: Vec<_> = callers
        .iter()
        .map(|(label, caller)| (*label, bound_session(caller), verified_user_id(caller)))
        .collect();

    assert_eq!(
        actual,
        vec![
            ("api key", None, Some("synthetic-user")),
            ("break-glass", None, None),
            ("browser", None, Some("synthetic-user")),
            ("confined", None, Some("synthetic-user")),
            ("agent", Some(SESSION), None),
            ("internal", None, None),
            ("daemon-owned", None, None),
        ]
    );
}
