use std::collections::HashSet;

use axum::body::to_bytes;
use axum::http::Request;
use axum::http::header::CONTENT_TYPE;

use super::*;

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
            Caller::Internal {
                family: "probe",
                on_behalf: None,
            },
            CallerClass::Internal,
        ),
        (
            Caller::DaemonOwned {
                pipeline_execution_id: Some("pe-1".into()),
                launcher: LauncherScope::Unbound,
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
    assert_eq!(classes.iter().collect::<HashSet<_>>().len(), 7);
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
        launcher: LauncherScope::Bound {
            user_id: user_id.map(str::to_owned),
        },
    }
}

fn unbound() -> Caller {
    Caller::DaemonOwned {
        pipeline_execution_id: Some("pe-1".into()),
        launcher: LauncherScope::Unbound,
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
        launcher: LauncherScope::Bound {
            user_id: Some("user-3".into()),
        },
    };
    let nested_unbound = Caller::DaemonOwned {
        pipeline_execution_id: Some("pe-0".into()),
        launcher: LauncherScope::Unbound,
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
            ("no launcher", unbound()),
            ("no launcher, a machine owner", unbound()),
            ("break-glass", unbound()),
            ("internal", unbound()),
            ("api key", bound(Some("user-1"))),
            ("browser", bound(Some("user-2"))),
            ("confined browser", bound(Some("user-4"))),
            ("agent, a machine owner", bound(Some("owner-9"))),
            ("agent, no machine owner", bound(None)),
            ("daemon-owned, bound", bound(Some("user-3"))),
            ("daemon-owned, unbound", unbound()),
        ]
    );
    assert!(
        actual
            .iter()
            .all(|(_, caller)| caller.class() == CallerClass::DaemonOwned)
    );
}
