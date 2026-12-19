//! Write rules shared by the HTTP routes, the transactions and the projections.

use gobby_core::admission::{Admission, Caller, Refusal};
use serde_json::Value;
use uuid::Uuid;

/// Taken before any per-memory lock. Python's create and restore use the same key.
pub(crate) const PROJECTION_FENCE: i64 = 4_607_187_217_790_855_201;
pub(crate) const MAX_SUPERSEDES: usize = 20;
const MAX_CONTENT_CHARS: usize = 3000;
const ID_NAMESPACE: Uuid = Uuid::from_u128(0xa3b2c1d0_1234_5678_9abc_def012345678);

/// The project and session a caller's writes are held to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WriteScope {
    Unconfined,
    Confined {
        project_id: Uuid,
        session_id: Option<String>,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ScopeError {
    Refused(Refusal),
    Unauthenticated,
    Forbidden,
}

impl WriteScope {
    /// An unknown, in-process or malformed identity is refused, never unconfined.
    pub(crate) fn of(admission: &Admission) -> Result<Self, ScopeError> {
        let caller = match admission {
            Admission::Admitted(caller) => caller,
            Admission::Unauthenticated => return Err(ScopeError::Unauthenticated),
            Admission::Rejected(refusal) => return Err(ScopeError::Refused(refusal.clone())),
        };
        let (project_id, session_id) = match caller {
            Caller::ApiKey { .. } | Caller::BreakGlass | Caller::Browser { .. } => {
                return Ok(Self::Unconfined);
            }
            Caller::Agent(claims) => (&claims.project_id, Some(claims.session_id.clone())),
            Caller::BrowserConfined(bound) => (&bound.project_id, bound.session_id.clone()),
            // A renewal bearer is admitted only to renew itself, and a runtime grant only on
            // the routes its family binds; neither holds a memory write scope.
            Caller::AgentRenewal(_)
            | Caller::RuntimeGrant(_)
            | Caller::Internal { .. }
            | Caller::DaemonOwned { .. } => {
                return Err(ScopeError::Forbidden);
            }
        };
        Ok(Self::Confined {
            project_id: Uuid::parse_str(project_id).map_err(|_| ScopeError::Forbidden)?,
            session_id,
        })
    }

    /// The owner every addressed row must have, or `None` for any owner.
    pub(crate) fn owner(&self) -> Option<Uuid> {
        match self {
            Self::Unconfined => None,
            Self::Confined { project_id, .. } => Some(*project_id),
        }
    }

    pub(crate) fn may_target(&self, project_id: &str) -> bool {
        self.owner()
            .is_none_or(|owner| Uuid::parse_str(project_id) == Ok(owner))
    }

    /// A confined caller may name only its own session as the source.
    pub(crate) fn may_claim_session(&self, source: Option<&str>) -> bool {
        match (self, source) {
            (Self::Unconfined, _) | (_, None) => true,
            (Self::Confined { session_id, .. }, Some(source)) => {
                session_id.as_deref() == Some(source)
            }
        }
    }
}

/// The signed low 64 bits of the UUID, as Python derives the advisory key.
pub(crate) fn lock_key(id: Uuid) -> i64 {
    id.as_u128() as u64 as i64
}

/// Why content is over the write cap, if it is. Python counts it before stripping.
pub(crate) fn over_content_cap(content: &str) -> Option<String> {
    let length = content.chars().count();
    (length > MAX_CONTENT_CHARS).then(|| {
        format!(
            "memory content is {length} characters, over the {MAX_CONTENT_CHARS}-character \
             limit; condense it before writing"
        )
    })
}

/// Python's `str.strip()`, which also strips the four ASCII separator controls.
pub(crate) fn py_strip(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}

/// The text a memory's vector is computed from.
pub(crate) fn embedding_text(content: &str, rationale: Option<&str>) -> String {
    match rationale.map(py_strip).filter(|why| !why.is_empty()) {
        Some(why) => format!("{content}\n\nWhy: {why}"),
        None => content.to_owned(),
    }
}

/// The deterministic ID of stripped content in its project and visibility. `collision`
/// is the first ID, when a row with other content already holds it.
pub(crate) fn memory_id(
    content: &str,
    project_id: &str,
    is_global: bool,
    collision: Option<Uuid>,
) -> Uuid {
    let collision = collision.map_or_else(String::new, |id| format!(r#""id_collision":"{id}","#));
    let seed = format!(
        r#"{{"content":{},{collision}"is_global":{is_global},"project_id":{}}}"#,
        ascii_json(content),
        ascii_json(project_id),
    );
    Uuid::new_v5(&ID_NAMESPACE, seed.as_bytes())
}

/// A JSON string as Python's `json.dumps` writes it, with DEL and everything past ASCII escaped.
fn ascii_json(text: &str) -> String {
    let mut encoded = String::new();
    for character in Value::from(text).to_string().chars() {
        if matches!(character, ' '..='~') {
            encoded.push(character);
        } else {
            for unit in character.encode_utf16(&mut [0; 2]) {
                encoded.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;
    use gobby_core::admission::grant::{GrantBearer, RuntimeGrantCaller};
    use gobby_core::admission::{AgentClaims, LauncherScope};
    use gobby_core::grant::{DirectConnections, managed_direct_grant};

    const PROJECT: &str = "11111111-1111-4111-8111-111111111111";

    fn claims(project_id: &str) -> AgentClaims {
        AgentClaims {
            kind: "session".into(),
            session_id: "own-session".into(),
            project_id: project_id.into(),
            machine_id: "machine".into(),
            agent_run_id: None,
            managed_execution_id: None,
            iat: 0,
            exp: i64::MAX,
        }
    }

    fn agent(project_id: &str) -> Admission {
        Admission::Admitted(Caller::Agent(claims(project_id)))
    }

    /// A runtime grant for `PROJECT`, presented by a verified agent bearer of that project.
    fn runtime_grant() -> Caller {
        let grant = managed_direct_grant(
            PROJECT,
            "machine",
            &DirectConnections::postgres("postgresql://grant@127.0.0.1:1/grant"),
        );
        Caller::RuntimeGrant(Box::new(RuntimeGrantCaller {
            principal: grant.principal.clone(),
            grant,
            bearer: GrantBearer::Agent(claims(PROJECT)),
        }))
    }

    #[test]
    fn memory_ids_match_python() {
        // The recorded create case, then IDs computed by Python's uuid5 over json.dumps.
        let recorded = memory_id(
            "Corpus memory written by the create case.",
            "00000000-0000-0000-0000-000000000e2e",
            false,
            None,
        );
        assert_eq!(recorded.to_string(), "970fc5a1-9539-5cef-8797-e55c55145449");

        let content = "caf\u{e9} \u{1f9e0} \"q\"\n\u{7f}\u{1}";
        let first = memory_id(content, PROJECT, true, None);
        assert_eq!(first.to_string(), "4a254526-c522-5acd-b011-e10df133c072");
        let alternate = memory_id(content, PROJECT, true, Some(first));
        assert_eq!(
            alternate.to_string(),
            "4468aef4-ceac-5d0a-a764-196629b501d5"
        );
    }

    #[test]
    fn lock_keys_are_the_signed_low_half() {
        let key = |id: &str| lock_key(id.parse().unwrap());
        assert_eq!(key("ffffffff-ffff-ffff-0000-000000000001"), 1);
        assert_eq!(key("00000000-0000-0000-8000-000000000000"), i64::MIN);
    }

    #[test]
    fn only_operator_callers_get_a_scope() {
        // Python's record writes admit the operator classes alone.
        for operator in [
            Caller::BreakGlass,
            Caller::ApiKey {
                user_id: "user".into(),
                machine_id: "machine".into(),
                key_id: "key".into(),
            },
            Caller::Browser {
                user_id: "user".into(),
            },
        ] {
            assert_eq!(
                WriteScope::of(&Admission::Admitted(operator)),
                Ok(WriteScope::Unconfined)
            );
        }
        let managed_browser = Caller::BrowserConfined(gobby_core::admission::Confinement {
            user_id: "user".into(),
            project_id: PROJECT.into(),
            session_id: Some("own-session".into()),
            run_id: None,
            expires_at: i64::MAX,
        });
        let internal = Caller::Internal {
            family: "other",
            on_behalf: None,
        };
        let owned = Caller::DaemonOwned {
            pipeline_execution_id: None,
            launcher: LauncherScope::unbound(),
        };
        // Each carries this project, so only its caller class refuses it.
        for refused in [
            agent(PROJECT),
            Admission::Admitted(managed_browser),
            Admission::Admitted(internal),
            Admission::Admitted(owned),
            Admission::Admitted(Caller::AgentRenewal(claims(PROJECT))),
            Admission::Admitted(runtime_grant()),
            agent("not-a-project"),
        ] {
            assert_eq!(WriteScope::of(&refused), Err(ScopeError::Forbidden));
        }
        assert_eq!(
            WriteScope::of(&Admission::Unauthenticated),
            Err(ScopeError::Unauthenticated)
        );
    }
}
