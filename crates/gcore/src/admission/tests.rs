use std::collections::HashSet;
use std::future::{Ready, ready};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::to_bytes;
use axum::http::Request;
use axum::http::header::CONTENT_TYPE;

use super::*;
use crate::mcp::UnboundOrigin;

const PYTHON_LOGIN_GUIDANCE: &str = "Authentication required. CLI clients need an API key in \
     bootstrap.yaml and gdaemon (run 'gobby auth login'). Browsers: log in.";

fn bare_parts() -> Parts {
    Request::new(()).into_parts().0
}

fn parts_with(admission: Admission) -> Parts {
    let mut parts = bare_parts();
    parts.extensions.insert(admission);
    parts
}

fn api_key() -> Caller {
    Caller::ApiKey {
        user_id: "user-1".into(),
        machine_id: "machine-1".into(),
        key_id: "key-1".into(),
    }
}

fn confinement() -> Confinement {
    Confinement {
        user_id: "user-1".into(),
        project_id: "project-a".into(),
        session_id: Some("session-1".into()),
        run_id: Some("run-1".into()),
        expires_at: 1_800_000_000,
    }
}

fn agent_claims() -> AgentClaims {
    AgentClaims {
        kind: "session".into(),
        session_id: "session-1".into(),
        project_id: "project-a".into(),
        machine_id: "machine-1".into(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 1_700_000_000,
        exp: 1_700_003_600,
    }
}

/// A runtime-grant caller presented by `bearer`.
fn runtime_grant(bearer: grant::GrantBearer) -> Caller {
    let grant = crate::grant::managed_direct_grant(
        "project-a",
        "machine-1",
        &crate::grant::DirectConnections::postgres("postgresql://grant@127.0.0.1:1/grant"),
    );
    Caller::RuntimeGrant(Box::new(grant::RuntimeGrantCaller {
        principal: grant.principal.clone(),
        grant,
        bearer,
    }))
}

/// One caller of every variant, paired with the class it must read as.
fn every_caller() -> Vec<(Caller, CallerClass)> {
    vec![
        (api_key(), CallerClass::ApiKey),
        (Caller::BreakGlass, CallerClass::BreakGlass),
        (
            Caller::Browser {
                user_id: "user-1".into(),
            },
            CallerClass::Browser,
        ),
        (
            Caller::BrowserConfined(confinement()),
            CallerClass::BrowserConfined,
        ),
        (Caller::Agent(agent_claims()), CallerClass::Agent),
        (
            Caller::AgentRenewal(agent_claims()),
            CallerClass::AgentRenewal,
        ),
        (
            runtime_grant(grant::GrantBearer::BreakGlass),
            CallerClass::RuntimeGrant,
        ),
        (
            Caller::Internal {
                family: "probe",
                on_behalf: None,
            },
            CallerClass::Internal,
        ),
        (
            Caller::DaemonOwned {
                pipeline_execution_id: Some("pe-1".into()),
                launcher: LauncherScope::unbound(),
            },
            CallerClass::DaemonOwned,
        ),
    ]
}

async fn rendered(refusal: Refusal) -> (StatusCode, Option<String>, Vec<u8>) {
    let response = refusal.into_response();
    let status = response.status();
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .map(|bytes| bytes.to_vec())
        .unwrap_or_default();
    (status, content_type, body)
}

#[tokio::test]
async fn refusal_renders_error_then_code_as_compact_json() {
    let refusal = Refusal {
        status: StatusCode::FORBIDDEN,
        code: Some("session_requires_bound_credential"),
        message: Cow::Borrowed("Session selection requires a credential bound to that session"),
    };

    let (status, content_type, body) = rendered(refusal).await;

    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(content_type.as_deref(), Some("application/json"));
    assert_eq!(
        String::from_utf8_lossy(&body),
        r#"{"error":"Session selection requires a credential bound to that session","code":"session_requires_bound_credential"}"#
    );
}

#[tokio::test]
async fn refusal_without_code_omits_the_code_key() {
    let refusal = Refusal {
        status: StatusCode::FORBIDDEN,
        code: None,
        message: Cow::Borrowed("Browser project mismatch"),
    };

    let (status, content_type, body) = rendered(refusal).await;

    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(content_type.as_deref(), Some("application/json"));
    assert_eq!(
        String::from_utf8_lossy(&body),
        r#"{"error":"Browser project mismatch"}"#
    );
}

#[test]
fn login_codes_default_to_pythons_login_guidance() {
    for code in [
        None,
        Some("missing_auth"),
        Some("invalid_token"),
        Some("session_invalid"),
    ] {
        let refusal = Refusal::new(StatusCode::UNAUTHORIZED, code);

        assert_eq!(refusal.message, PYTHON_LOGIN_GUIDANCE, "code {code:?}");
        assert_eq!(refusal.status, StatusCode::UNAUTHORIZED, "code {code:?}");
        assert_eq!(refusal.code, code);
    }
}

#[test]
fn other_codes_default_to_request_rejected() {
    for code in [
        "capability_expired",
        "route_not_permitted",
        "admission_unavailable",
        "browser_authority_refused",
    ] {
        let refusal = Refusal::new(StatusCode::FORBIDDEN, Some(code));

        assert_eq!(refusal.message, "Request rejected", "code {code}");
    }
}

#[test]
fn absent_admission_reads_as_rejected_admission_unavailable() {
    let parts = bare_parts();

    assert_eq!(
        of(&parts),
        &Admission::Rejected(Refusal {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code: Some("admission_unavailable"),
            message: Cow::Borrowed("Request rejected"),
        })
    );
}

#[tokio::test]
async fn absent_admission_renders_a_503_refusal() {
    let parts = bare_parts();
    let refusal = match of(&parts) {
        Admission::Rejected(refusal) => refusal.clone(),
        other => Refusal {
            status: StatusCode::OK,
            code: None,
            message: Cow::Owned(format!("{other:?}")),
        },
    };

    let (status, _, body) = rendered(refusal).await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        String::from_utf8_lossy(&body),
        r#"{"error":"Request rejected","code":"admission_unavailable"}"#
    );
}

#[test]
fn attached_admission_is_read_back_unchanged() {
    let browser = Admission::Admitted(Caller::Browser {
        user_id: "user-7".into(),
    });
    let parts = parts_with(browser.clone());

    assert_eq!(of(&parts), &browser);
}

#[test]
fn every_caller_variant_reads_as_its_own_distinct_class() {
    let callers = every_caller();
    let classes: Vec<CallerClass> = callers.iter().map(|(caller, _)| caller.class()).collect();
    let expected: Vec<CallerClass> = callers.iter().map(|(_, class)| *class).collect();

    assert_eq!(classes, expected);
    assert_eq!(classes.iter().collect::<HashSet<_>>().len(), 9);
}

#[test]
fn no_caller_but_an_api_key_reads_as_the_api_key_class() {
    let mut others: Vec<Caller> = every_caller()
        .into_iter()
        .map(|(caller, _)| caller)
        .filter(|caller| !matches!(caller, Caller::ApiKey { .. }))
        .collect();
    others.push(Caller::Internal {
        family: "probe",
        on_behalf: Some(Box::new(api_key())),
    });

    for caller in &others {
        assert_ne!(caller.class(), CallerClass::ApiKey, "{caller:?}");
    }
    assert_eq!(
        Caller::Internal {
            family: "probe",
            on_behalf: Some(Box::new(api_key())),
        }
        .class(),
        CallerClass::Internal
    );
}

#[test]
fn unadmitted_outcomes_have_no_caller_class() {
    let absent = bare_parts();
    let refused = Admission::Rejected(Refusal::new(StatusCode::UNAUTHORIZED, None));

    assert_eq!(of(&absent).class(), None);
    assert_eq!(refused.class(), None);
    assert_eq!(Admission::Unauthenticated.class(), None);
}

#[test]
fn admitted_outcome_carries_its_callers_class() {
    for (caller, class) in every_caller() {
        let admission = Admission::Admitted(caller);

        assert_eq!(admission.class(), Some(class), "{admission:?}");
    }
}

/// The launcher scope daemon-owned work started by `launcher` binds, with the daemon's
/// resolved machine owner `owner` and pipeline execution `pe-1`.
fn launched(launcher: Option<&Caller>, owner: Option<&str>) -> Caller {
    Caller::daemon_owned(launcher, owner.map(str::to_owned), Some("pe-1".into()))
}

fn bound(user_id: Option<&str>) -> Caller {
    Caller::DaemonOwned {
        pipeline_execution_id: Some("pe-1".into()),
        launcher: LauncherScope::bound(user_id.map(str::to_owned)),
    }
}

fn unbound(origin: UnboundOrigin) -> Caller {
    Caller::DaemonOwned {
        pipeline_execution_id: Some("pe-1".into()),
        launcher: LauncherScope::unbound_from(origin),
    }
}

#[test]
fn daemon_owned_work_inherits_the_launching_callers_scope() {
    let browser = Caller::Browser {
        user_id: "user-2".into(),
    };
    let internal = Caller::Internal {
        family: "probe",
        on_behalf: Some(Box::new(api_key())),
    };
    let agent = Caller::Agent(agent_claims());
    let nested_bound = Caller::DaemonOwned {
        pipeline_execution_id: Some("pe-0".into()),
        launcher: LauncherScope::bound(Some("user-3".into())),
    };
    let nested_unbound = Caller::DaemonOwned {
        pipeline_execution_id: Some("pe-0".into()),
        launcher: LauncherScope::unbound(),
    };
    let confined = Caller::BrowserConfined(Confinement {
        user_id: "user-4".into(),
        ..confinement()
    });
    let owner = Some("owner-9");

    let actual = vec![
        ("no launcher", launched(None, None)),
        ("no launcher, a machine owner", launched(None, owner)),
        ("break-glass", launched(Some(&Caller::BreakGlass), owner)),
        ("internal", launched(Some(&internal), owner)),
        ("api key", launched(Some(&api_key()), owner)),
        ("browser", launched(Some(&browser), owner)),
        ("confined browser", launched(Some(&confined), owner)),
        ("agent, a machine owner", launched(Some(&agent), owner)),
        ("agent, no machine owner", launched(Some(&agent), None)),
        ("daemon-owned, bound", launched(Some(&nested_bound), owner)),
        (
            "daemon-owned, unbound",
            launched(Some(&nested_unbound), owner),
        ),
    ];

    assert_eq!(
        actual,
        vec![
            ("no launcher", unbound(UnboundOrigin::NoRequest)),
            (
                "no launcher, a machine owner",
                unbound(UnboundOrigin::NoRequest),
            ),
            ("break-glass", unbound(UnboundOrigin::BreakGlass)),
            ("internal", unbound(UnboundOrigin::Internal)),
            ("api key", bound(Some("user-1"))),
            ("browser", bound(Some("user-2"))),
            ("confined browser", bound(Some("user-4"))),
            ("agent, a machine owner", bound(Some("owner-9"))),
            ("agent, no machine owner", bound(None)),
            ("daemon-owned, bound", bound(Some("user-3"))),
            ("daemon-owned, unbound", unbound(UnboundOrigin::NoRequest)),
        ]
    );
    assert!(
        actual
            .iter()
            .all(|(_, caller)| caller.class() == CallerClass::DaemonOwned)
    );
}

/// The Debug of an admitted runtime-grant caller names its principal and bearer and never a
/// credential its grant carries.
#[test]
fn runtime_grant_caller_debug_redacts_the_grant() {
    const MARKERS: [&str; 6] = [
        "SECRET-PG-DSN",
        "SECRET-FALKOR-PASSWORD",
        "SECRET-QDRANT-API-KEY",
        "SECRET-QDRANT-URL",
        "SECRET-SIGNATURE",
        "SECRET-DEPLOYMENT-TOKEN",
    ];
    let mut grant = crate::grant::managed_direct_grant(
        "project-a",
        "machine-1",
        &crate::grant::DirectConnections::postgres(
            "postgresql://grant:SECRET-PG-DSN@127.0.0.1:1/g",
        ),
    );
    grant.capabilities.falkordb = crate::grant::FalkorCapability::Direct {
        host: "127.0.0.1".into(),
        port: 6379,
        password: "SECRET-FALKOR-PASSWORD".into(),
    };
    grant.capabilities.qdrant = crate::grant::QdrantCapability::Direct {
        url: "http://SECRET-QDRANT-URL:6333".into(),
        api_key: "SECRET-QDRANT-API-KEY".into(),
    };
    grant.signature = "SECRET-SIGNATURE".into();
    grant.deployment.token = "SECRET-DEPLOYMENT-TOKEN".into();
    let caller = Caller::RuntimeGrant(Box::new(grant::RuntimeGrantCaller {
        principal: grant.principal.clone(),
        grant,
        bearer: grant::GrantBearer::Agent(agent_claims()),
    }));

    let rendered = [
        format!("{caller:?}"),
        format!("{caller:#?}"),
        format!("{:?}", Admission::Admitted(caller.clone())),
        format!("{:#?}", Admission::Admitted(caller)),
    ];

    for text in &rendered {
        let leaked: Vec<&str> = MARKERS
            .iter()
            .copied()
            .filter(|marker| text.contains(marker))
            .collect();
        assert_eq!(leaked, Vec::<&str>::new(), "the grant leaks into Debug");
        assert!(
            text.contains("project-a") && text.contains("session-1"),
            "{text}"
        );
    }
}

#[test]
fn runtime_grant_work_inherits_its_bearers_scope() {
    let operator = |user_id: Option<&str>| {
        runtime_grant(grant::GrantBearer::Operator {
            user_id: user_id.map(str::to_owned),
            machine_id: Some("machine-1".into()),
            key_id: Some("key-1".into()),
        })
    };
    let owner = Some("owner-9");

    let actual = vec![
        ("operator", launched(Some(&operator(Some("user-5"))), owner)),
        ("operator, no user", launched(Some(&operator(None)), owner)),
        (
            "break-glass",
            launched(Some(&runtime_grant(grant::GrantBearer::BreakGlass)), owner),
        ),
        (
            "agent, a machine owner",
            launched(
                Some(&runtime_grant(grant::GrantBearer::Agent(agent_claims()))),
                owner,
            ),
        ),
        (
            "agent, no machine owner",
            launched(
                Some(&runtime_grant(grant::GrantBearer::Agent(agent_claims()))),
                None,
            ),
        ),
    ];

    assert_eq!(
        actual,
        vec![
            ("operator", bound(Some("user-5"))),
            ("operator, no user", bound(None)),
            ("break-glass", unbound(UnboundOrigin::BreakGlass)),
            ("agent, a machine owner", bound(Some("owner-9"))),
            ("agent, no machine owner", bound(None)),
        ]
    );
}

/// The answer an object route gives when the guard does not serve the object: FastAPI's
/// 404 body, the same whether the object is missing or belongs to another project.
const NOT_FOUND: (u16, &str) = (404, r#"{"detail":"Not Found"}"#);

type Wire<T> = Result<T, (u16, String)>;

fn not_found<T>() -> Wire<T> {
    Err((NOT_FOUND.0, NOT_FOUND.1.to_owned()))
}

fn restricted_refusal(class: CallerClass) -> Option<(u16, String)> {
    let code = match class {
        CallerClass::AgentRenewal => "capability_expired",
        CallerClass::RuntimeGrant => "route_not_permitted",
        _ => return None,
    };
    Some((
        401,
        format!(r#"{{"error":"Request rejected","code":"{code}"}}"#),
    ))
}

/// A guard answer as the wire sees it: the served value, or the refusal's status and body.
async fn wire<T>(result: Result<T, Refusal>) -> Wire<T> {
    match result {
        Ok(value) => Ok(value),
        Err(refusal) => {
            let (status, _, body) = rendered(refusal).await;
            Err((status.as_u16(), String::from_utf8_lossy(&body).into_owned()))
        }
    }
}

/// A row a lookup resolves: the object and its project, `None` for a global row.
type Row = (&'static str, Option<String>);

async fn get_answer(
    parts: &Parts,
    calls: &AtomicUsize,
    resolved: Result<Option<(&'static str, &'static str)>, &'static str>,
) -> Wire<&'static str> {
    let lookup = || -> Ready<Result<Option<Row>, &'static str>> {
        calls.fetch_add(1, Ordering::SeqCst);
        ready(
            resolved.map(|found| found.map(|(object, project)| (object, Some(project.to_owned())))),
        )
    };
    wire(scoped_get(parts, lookup).await.map(Scoped::into_inner)).await
}

/// The three rows a list lookup returns, from two projects.
const MIXED_ROWS: [(&str, &str); 3] = [
    ("a-1", "project-a"),
    ("b-1", "project-b"),
    ("a-2", "project-a"),
];

async fn list_answer(
    parts: &Parts,
    calls: &AtomicUsize,
    asked: &Mutex<Vec<ListScope>>,
) -> Wire<Vec<&'static str>> {
    let lookup = |scope: ListScope| -> Ready<Result<Vec<Row>, &'static str>> {
        calls.fetch_add(1, Ordering::SeqCst);
        asked.lock().expect("asked scopes").push(scope);
        ready(Ok(MIXED_ROWS
            .iter()
            .map(|(object, project)| (*object, Some((*project).to_owned())))
            .collect()))
    };
    let rows = scoped_list(parts, lookup).await;
    wire(rows.map(|rows| rows.into_iter().map(Scoped::into_inner).collect())).await
}

#[tokio::test]
async fn the_guard_refuses_a_caller_that_was_not_admitted_before_any_lookup() {
    let rejected = Refusal::new(StatusCode::FORBIDDEN, Some("browser_authority_refused"));
    let login = format!(r#"{{"error":"{PYTHON_LOGIN_GUIDANCE}","code":"missing_auth"}}"#);
    let rows = [
        (
            "absent admission",
            bare_parts(),
            (
                503,
                r#"{"error":"Request rejected","code":"admission_unavailable"}"#.to_owned(),
            ),
        ),
        (
            "rejected",
            parts_with(Admission::Rejected(rejected)),
            (
                403,
                r#"{"error":"Request rejected","code":"browser_authority_refused"}"#.to_owned(),
            ),
        ),
        (
            "unauthenticated",
            parts_with(Admission::Unauthenticated),
            (401, login),
        ),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (label, parts, refusal) in rows {
        let calls = AtomicUsize::new(0);
        let asked = Mutex::new(Vec::new());
        let get = get_answer(&parts, &calls, Ok(Some(("a-1", "project-a")))).await;
        let list = list_answer(&parts, &calls, &asked).await;
        let asked = asked.into_inner().expect("asked scopes");
        actual.push((label, get, list, calls.load(Ordering::SeqCst), asked));
        expected.push((label, Err(refusal.clone()), Err(refusal), 0, Vec::new()));
    }
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn a_confined_caller_is_served_only_an_object_of_its_own_project() {
    let parts = parts_with(Admission::Admitted(Caller::BrowserConfined(confinement())));
    let calls = AtomicUsize::new(0);
    let actual = vec![
        (
            "own project",
            get_answer(&parts, &calls, Ok(Some(("a-1", "project-a")))).await,
        ),
        (
            "another project",
            get_answer(&parts, &calls, Ok(Some(("b-1", "project-b")))).await,
        ),
        ("unresolved", get_answer(&parts, &calls, Ok(None)).await),
        (
            "lookup error",
            get_answer(&parts, &calls, Err("database unavailable")).await,
        ),
    ];
    assert_eq!(
        actual,
        vec![
            ("own project", Ok("a-1")),
            ("another project", not_found()),
            ("unresolved", not_found()),
            ("lookup error", not_found()),
        ]
    );
    assert_eq!(calls.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn a_get_obeys_each_unconfined_callers_admission_policy() {
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (caller, class) in every_caller() {
        if class == CallerClass::BrowserConfined {
            continue;
        }
        let parts = parts_with(Admission::Admitted(caller));
        let calls = AtomicUsize::new(0);
        let other_project = get_answer(&parts, &calls, Ok(Some(("b-1", "project-b")))).await;
        let unresolved = get_answer(&parts, &calls, Ok(None)).await;
        actual.push((
            class,
            other_project,
            unresolved,
            calls.load(Ordering::SeqCst),
        ));
        if let Some(refusal) = restricted_refusal(class) {
            expected.push((class, Err(refusal.clone()), Err(refusal), 0));
        } else {
            expected.push((class, Ok("b-1"), not_found(), 2));
        }
    }
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn a_list_obeys_each_callers_admission_and_project_scope() {
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (caller, class) in every_caller() {
        let parts = parts_with(Admission::Admitted(caller));
        let calls = AtomicUsize::new(0);
        let asked = Mutex::new(Vec::new());
        let rows = list_answer(&parts, &calls, &asked).await;
        let asked = asked.into_inner().expect("asked scopes");
        actual.push((class, rows, asked, calls.load(Ordering::SeqCst)));
        let row = if let Some(refusal) = restricted_refusal(class) {
            (class, Err(refusal), vec![], 0)
        } else if class == CallerClass::BrowserConfined {
            (
                class,
                Ok(vec!["a-1", "a-2"]),
                vec![ListScope::Project("project-a".to_owned())],
                1,
            )
        } else {
            (
                class,
                Ok(vec!["a-1", "b-1", "a-2"]),
                vec![ListScope::All],
                1,
            )
        };
        expected.push(row);
    }
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn a_confined_list_keeps_its_projects_and_global_rows() {
    let parts = parts_with(Admission::Admitted(Caller::BrowserConfined(confinement())));
    let rows: Vec<Row> = vec![
        ("a-1", Some("project-a".to_owned())),
        ("b-1", Some("project-b".to_owned())),
        ("global", None),
        ("a-2", Some("project-a".to_owned())),
    ];
    let rows = scoped_list(&parts, |scope| {
        assert_eq!(scope, ListScope::Project("project-a".to_owned()));
        ready(Ok::<_, &'static str>(rows))
    })
    .await
    .expect("the list lookup succeeds");
    let objects: Vec<_> = rows.into_iter().map(Scoped::into_inner).collect();
    assert_eq!(objects, ["a-1", "global", "a-2"]);
}

#[tokio::test]
async fn a_confined_get_serves_its_project_or_a_global_object() {
    let parts = parts_with(Admission::Admitted(Caller::BrowserConfined(confinement())));
    let lookup = |row: Row| async {
        let result = scoped_get(&parts, || ready(Ok::<_, &'static str>(Some(row)))).await;
        wire(result.map(Scoped::into_inner)).await
    };
    assert_eq!(
        lookup(("own", Some("project-a".to_owned()))).await,
        Ok("own")
    );
    assert_eq!(
        lookup(("foreign", Some("project-b".to_owned()))).await,
        not_found(),
    );
    assert_eq!(lookup(("global", None)).await, Ok("global"));
}
