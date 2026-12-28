//! Native credentials for door tests: a signed agent bearer with its seat headers.

use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::header::AUTHORIZATION;
use axum::http::request::Builder;
use gobby_core::admission::AgentClaims;
use gobby_core::route_family::BoxFut;
use gobby_test_support::credentials::{
    AgentTokenClaims, mint_agent_token, write_capability_signing_key,
};

use super::daemon::front_door::FrontDoorState;
use super::daemon::front_door::admission::agent::{AgentAuthority, AuthorityUnavailable};

pub(super) const KEY: [u8; 32] = [41; 32];
const SESSION: &str = "sess-1";
const PROJECT: &str = "proj-a";
const RUN: &str = "run-1";

/// Every verified capability live; session references resolve to nothing.
struct LiveAgents;

impl AgentAuthority for LiveAgents {
    fn is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(true) })
    }

    fn resolve_session<'a>(
        &'a self,
        _reference: &'a str,
        _project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>> {
        Box::pin(async { Ok(None) })
    }
}

/// `state` with `home` as its credential home, holding the key [`seat_bearer`] signs with.
pub(crate) fn with_credentials(state: FrontDoorState, home: &Path) -> FrontDoorState {
    write_capability_signing_key(home, &KEY).unwrap();
    state
        .with_credential_home(home.to_path_buf())
        .with_agent_authority(Arc::new(LiveAgents))
}

/// `builder` with a live agent bearer and the identity headers the recorder's seat sends.
pub(crate) fn seat_bearer(builder: Builder) -> Builder {
    seat_bearer_separated(builder, " ")
}

/// [`seat_bearer`] with `separator` between the scheme and the token.
pub(crate) fn seat_bearer_separated(builder: Builder, separator: &str) -> Builder {
    let token = seat_token(&KEY, 3600);
    builder
        .header(AUTHORIZATION, format!("Bearer{separator}{token}"))
        .header("x-gobby-session-id", SESSION)
        .header("x-gobby-project-id", PROJECT)
        .header("x-gobby-caller-project-id", PROJECT)
        .header("x-gobby-agent-run-id", RUN)
}

pub(super) fn seat_token(signing_key: &[u8; 32], expires_in: i64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        .cast_signed();
    mint_agent_token(
        signing_key,
        &AgentTokenClaims {
            session_id: SESSION,
            project_id: PROJECT,
            machine_id: "machine-1",
            iat: now - 60,
            exp: now + expires_in,
            agent_run_id: Some(RUN),
            managed_execution_id: None,
            kind: Some("agent_run"),
        },
    )
}
