//! Callers and answers for the code-index family behind the front door.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use gobby_core::admission::AgentClaims;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::FamilyContext;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::admission::agent::{AgentAuthority, AuthorityUnavailable};
use gobby_daemon::front_door::proxy;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_test_support::credentials::{
    AgentTokenClaims, mint_agent_token, write_capability_signing_key,
};
use hyper::{Method, Request};
use serde_json::Value;

use super::{door_answer, forwarding_state};
use crate::admission_local::{BREAK_GLASS, CredentialHome};

/// Routes the family to its native handlers.
pub(crate) const NATIVE: &[(&str, RouteBackend)] = &[("code_index", RouteBackend::Native)];

/// The answer of a request the front door passed to the backend.
pub(crate) const FORWARDED: &str = "forwarded";

const SIGNING_KEY: [u8; 32] = [7; 32];

/// Hub state under which every agent capability is live.
struct EveryAgentLive;

impl AgentAuthority for EveryAgentLive {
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

/// A Gobby home holding a break-glass credential and the key one live agent bearer is
/// signed with.
pub(crate) struct Callers {
    home: CredentialHome,
    /// The agent's `Authorization` value.
    pub(crate) agent: String,
}

impl Callers {
    pub(crate) fn new() -> Self {
        let home = CredentialHome::new(BREAK_GLASS);
        write_capability_signing_key(home.path(), &SIGNING_KEY).expect("write the signing key");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("the clock is after the epoch")
            .as_secs();
        let now = i64::try_from(now).expect("seconds fit in i64");
        let token = mint_agent_token(
            &SIGNING_KEY,
            &AgentTokenClaims {
                session_id: "sess-1",
                project_id: "proj-a",
                machine_id: "machine-1",
                iat: now - 60,
                exp: now + 3600,
                agent_run_id: Some("run-1"),
                managed_execution_id: None,
                kind: Some("agent_run"),
            },
        );
        Self {
            home,
            agent: format!("Bearer {token}"),
        }
    }

    /// A door over the production families that verifies these callers and forwards to
    /// `target`.
    pub(crate) fn door(
        &self,
        target: SocketAddr,
        routes: &[(&str, RouteBackend)],
        configure: impl FnOnce(FrontDoorState) -> FrontDoorState,
    ) -> FrontDoor {
        let state = forwarding_state(target, proxy::client(), FamilyContext::unconfigured())
            .with_credential_home(self.home.path().to_owned())
            .with_agent_authority(Arc::new(EveryAgentLive));
        let state = configure(state);
        let routes: BTreeMap<String, RouteBackend> = routes
            .iter()
            .map(|(name, backend)| ((*name).to_owned(), *backend))
            .collect();
        let table = RouteTable::new(FAMILIES, &routes, &state);
        FrontDoor::new(state, table)
    }
}

/// Answers collected across a test, so one failure shows every request that differs.
#[derive(Default)]
pub(crate) struct Answers {
    wrong: Vec<String>,
    forwarded: usize,
}

impl Answers {
    /// Ask `door` for `path` as `caller`, expecting [`FORWARDED`] or a status and its reason.
    pub(crate) async fn ask(
        &mut self,
        door: &FrontDoor,
        caller: &str,
        (method, path): (&Method, &str),
        headers: &[(&'static str, &str)],
        answer: &str,
    ) {
        let label = format!("{caller}: {method} {path}");
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "127.0.0.1:60887");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = request.body(Body::empty()).expect("request");
        let (status, _, body) = door_answer(door, request).await;
        let actual = if body.as_ref() == b"recorded" {
            FORWARDED.to_owned()
        } else {
            let body: Value = serde_json::from_slice(&body).expect("a JSON answer");
            let reason = ["code", "detail", "error"]
                .iter()
                .find_map(|key| body[*key].as_str())
                .expect("the answer gives a reason");
            format!("{} {reason}", status.as_u16())
        };
        if answer == FORWARDED {
            self.forwarded += 1;
        }
        if actual != answer {
            self.wrong
                .push(format!("{label}: {actual}, expected {answer}"));
        }
    }

    /// Every answer is the expected one, and only the forwarded requests reached the backend.
    pub(crate) fn check(self, dials: &AtomicUsize) {
        assert!(self.wrong.is_empty(), "{:#?}", self.wrong);
        assert_eq!(dials.load(Ordering::SeqCst), self.forwarded);
    }
}
