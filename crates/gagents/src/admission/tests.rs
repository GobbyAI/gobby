use axum::http::request::Parts;
use axum::http::{Request, StatusCode};
use gobby_core::admission::grant::{GrantBearer, RuntimeGrantCaller};
use gobby_core::admission::{
    ADMISSION_UNAVAILABLE, Admission, AgentClaims, Caller, Confinement, LauncherScope, Refusal,
};
use gobby_core::grant::{DirectConnections, managed_direct_grant};

use super::agent_http_admission_class;

fn parts(admission: Option<Admission>) -> Parts {
    let (mut parts, ()) = Request::new(()).into_parts();
    if let Some(admission) = admission {
        parts.extensions.insert(admission);
    }
    parts
}

fn answer(admission: Option<Admission>) -> Result<Caller, Refusal> {
    agent_http_admission_class(&parts(admission)).cloned()
}

fn confined() -> Caller {
    Caller::BrowserConfined(Confinement {
        user_id: "user".to_owned(),
        project_id: "project".to_owned(),
        session_id: None,
        run_id: None,
        expires_at: 0,
    })
}

fn claims() -> AgentClaims {
    AgentClaims {
        kind: "session".to_owned(),
        session_id: "session".to_owned(),
        project_id: "project".to_owned(),
        machine_id: "machine".to_owned(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: 0,
    }
}

fn runtime_grant() -> Caller {
    let grant = managed_direct_grant(
        "project",
        "machine",
        &DirectConnections::postgres("postgresql://grant@127.0.0.1:1/grant"),
    );
    Caller::RuntimeGrant(Box::new(RuntimeGrantCaller {
        principal: grant.principal.clone(),
        grant,
        bearer: GrantBearer::BreakGlass,
    }))
}

#[test]
fn admits_api_keys_the_operator_and_browser_cookies() {
    let admitted = [
        Caller::ApiKey {
            user_id: "user".to_owned(),
            machine_id: "machine".to_owned(),
            key_id: "key".to_owned(),
        },
        Caller::BreakGlass,
        Caller::Browser {
            user_id: "user".to_owned(),
        },
        confined(),
    ];
    for caller in admitted {
        assert_eq!(
            answer(Some(Admission::Admitted(caller.clone()))),
            Ok(caller.clone()),
            "{caller:?} is in the class"
        );
    }
}

#[test]
fn agent_bearers_are_route_not_permitted() {
    for caller in [Caller::Agent(claims()), Caller::AgentRenewal(claims())] {
        assert_eq!(
            answer(Some(Admission::Admitted(caller.clone()))),
            Err(Refusal::new(
                StatusCode::UNAUTHORIZED,
                Some("route_not_permitted")
            )),
            "{caller:?} is an agent bearer"
        );
    }
}

#[test]
fn refuses_callers_no_request_to_these_routes_produces() {
    let refused = [
        runtime_grant(),
        Caller::Internal {
            family: "checkouts",
            on_behalf: None,
        },
        Caller::DaemonOwned {
            pipeline_execution_id: None,
            launcher: LauncherScope::unbound(),
        },
    ];
    for caller in refused {
        assert_eq!(
            answer(Some(Admission::Admitted(caller.clone()))),
            Err(Refusal::new(StatusCode::FORBIDDEN, None)),
            "{caller:?} is outside the class"
        );
    }
}

#[test]
fn no_credential_is_missing_auth() {
    assert_eq!(
        answer(Some(Admission::Unauthenticated)),
        Err(Refusal::new(StatusCode::UNAUTHORIZED, Some("missing_auth")))
    );
}

#[test]
fn the_front_door_refusal_passes_through_unchanged() {
    let refusal = Refusal::new(StatusCode::FORBIDDEN, Some("browser_authority_refused"));
    assert_eq!(
        answer(Some(Admission::Rejected(refusal.clone()))),
        Err(refusal)
    );
}

#[test]
fn a_request_with_no_admission_fails_closed() {
    let refused = answer(None).expect_err("no admission is never admitted");
    assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(refused.code, Some(ADMISSION_UNAVAILABLE));
}
