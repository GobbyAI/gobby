//! The attention routes through the production door with the registered families, the attention
//! family routed Native and Python down: every recorded attention case, the credentials that may
//! answer a prompt, and what each route answers while a handle is missing.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use chrono::{DateTime, Utc};
use gobby_agents::attention::{AttentionState, AttentionStore};
use gobby_agents::host::{
    AttentionHost, NodeComposer, ResponseTargetError, ResponseTerminal, SharedAttentionHost,
    WakeEffect, WakeState, WakeTerminal,
};
use gobby_core::admission::Caller;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::domain_error::DomainError;
use gobby_core::family::Extensions;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::FrontDoor;
use gobby_daemon::front_door::registry::selectable;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_terminals::ws::{TerminalHandle, TerminalLease};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    BREAK_GLASS_HEADER, Case, DEAD_BACKEND, E2E_PROJECT, MACHINE, Outcome, RunContext,
    assert_native, bearer, corpus, door_state, exchange, header, in_fresh_run, replay_case,
    run_pool, unconfigured_context, v3_manifest,
};
use crate::session_terminal_expiry::NoEffects;

const ROSTER: &str = "/api/attention/roster";
/// The one recorded body the native family answers differently: Pydantic's own error text. The
/// status, the field and the error type are the same.
const PYDANTIC_TEXT: &str = "agents_http_attention_metadata_ttl_invalid";
const OPERATOR_CASE: &str = "agents_http_admission_post_attention_entry_id_respond_local_operator";

/// A host whose entries have no terminal. It records who asked for one.
#[derive(Default)]
struct NoPane(Mutex<Vec<(String, Caller)>>);

impl NoPane {
    fn take(&self) -> Vec<(String, Caller)> {
        std::mem::take(&mut *self.0.lock().expect("recorded callers"))
    }
}

impl AttentionHost for NoPane {
    fn response_terminal<'a>(
        &'a self,
        entry: &'a AttentionState,
        caller: &'a Caller,
    ) -> BoxFut<'a, Result<Box<dyn ResponseTerminal + 'a>, ResponseTargetError>> {
        let asked = (entry.entry_id.clone(), caller.clone());
        self.0.lock().expect("recorded callers").push(asked);
        Box::pin(async { Err(ResponseTargetError::NoTerminal) })
    }

    fn wake_state(&self, _: Uuid) -> BoxFut<'_, Result<Option<WakeState>, DomainError>> {
        panic!("an attention route reads no wake state")
    }

    fn lock_terminal<'a>(&'a self, _: &'a str) -> BoxFut<'a, Option<Box<dyn WakeTerminal + 'a>>> {
        panic!("an attention route locks no wake terminal")
    }

    fn node_composer<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFut<'a, NodeComposer> {
        panic!("an attention route reads no node composer")
    }

    fn wake_sdk<'a>(&'a self, _: Uuid, _: &'a str) -> BoxFut<'a, WakeEffect> {
        panic!("an attention route wakes no session")
    }

    fn record_wake(&self, _: Uuid, _: DateTime<Utc>) -> BoxFut<'_, ()> {
        panic!("an attention route records no wake")
    }
}

/// What serve published for the family.
#[derive(Clone, Default)]
struct Handles {
    store: Option<Arc<AttentionStore>>,
    lease: Option<Arc<TerminalHandle>>,
    host: Option<Arc<NoPane>>,
}

impl Handles {
    fn all(run: &RunContext<'_>) -> Self {
        let lease = TerminalHandle::default();
        lease.bind(TerminalLease::new(Arc::new(NoEffects)));
        Self {
            store: Some(Arc::new(AttentionStore::new(
                run_pool(run.run_url),
                || (Utc::now(), Instant::now()),
                |_| Box::pin(async {}),
            ))),
            lease: Some(Arc::new(lease)),
            host: Some(Arc::default()),
        }
    }

    fn door(&self, run: &RunContext<'_>) -> FrontDoor {
        let pool = run_pool(run.run_url);
        let backend = DEAD_BACKEND.parse().expect("the dead backend address");
        let mut state = door_state(&pool, run.home, backend, Some(Arc::clone(run.class_b)));
        let mut extensions = Extensions::new();
        if let Some(store) = &self.store {
            extensions.insert_shared(Arc::clone(store));
        }
        if let Some(lease) = &self.lease {
            extensions.insert_shared(Arc::clone(lease));
        }
        if let Some(host) = &self.host {
            let host: Arc<dyn AttentionHost> = host.clone();
            extensions.insert(SharedAttentionHost(host));
        }
        state.context = Arc::new(unconfigured_context(extensions));
        let routes = BTreeMap::from([("attention".to_owned(), RouteBackend::Native)]);
        let table = RouteTable::new(&selectable(Some(&pool), run.home), &routes, &state);
        FrontDoor::new(state, table)
    }
}

/// The recorded cases. A roster read with an API key also expects the field only the native family
/// sends (#26675), so the rest of the body is still compared.
fn recorded() -> Vec<Case> {
    let mut cases: Vec<Case> = corpus::load_manifest(&v3_manifest())
        .expect("v3 manifest")
        .into_iter()
        .filter(|case| {
            case.request
                .as_ref()
                .and_then(|request| request["path"].as_str())
                .is_some_and(|path| path.starts_with("/api/attention/"))
        })
        .collect();
    assert_eq!(cases.len(), 52, "the recorded attention cases");
    for (name, reasons) in [
        (
            "agents_http_attention_roster_listed",
            json!({"9904b7fc-f906-55b3-8f3f-58465fd57f5a": ["synthetic_prompt"]}),
        ),
        (
            "agents_http_admission_get_attention_roster_local_operator",
            json!({}),
        ),
        (
            "agents_http_admission_get_attention_roster_api_key",
            json!({}),
        ),
    ] {
        let case = cases.iter_mut().find(|case| case.name == name);
        let response = case.and_then(|case| case.response.as_mut());
        response.expect("a recorded answer")["body"]["blocked_reasons_by_session"] = reasons;
    }
    cases
}

/// The session an entry names. Python answers for an entry without one, so the recorded seeds hold
/// none; the native family refuses such an entry as not found (#26361).
async fn seat(run: &RunContext<'_>, case: &Case) -> Result<(), String> {
    let request = case.request.as_ref().expect("a request");
    let path = request["path"].as_str().expect("a path");
    let Some(id) = path
        .split('/')
        .nth(3)
        .and_then(|entry| entry.strip_prefix("session:"))
    else {
        return Ok(());
    };
    run.db
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
             VALUES ($1::text::uuid, $1, $2::text::uuid, 'claude', $3::text::uuid, 'active')",
            &[&id, &MACHINE, &E2E_PROJECT],
        )
        .await
        .map(drop)
        .map_err(|error| format!("{}: {error}", case.name))
}

fn replayed(cases: &[&Case]) -> Vec<(String, Outcome)> {
    in_fresh_run(None, async |run| {
        let door = Handles::all(run).door(run);
        let run = RunContext {
            door: &door,
            ..*run
        };
        let mut outcomes = Vec::new();
        for case in cases {
            seat(&run, case).await?;
            outcomes.push((case.name.clone(), replay_case(case, &run).await));
        }
        Ok(outcomes)
    })
}

#[test]
fn every_recorded_attention_case_replays_natively() {
    let cases = recorded();
    // A roster lists every seat of the run, so each roster read has a run of its own.
    let (rosters, updates): (Vec<&Case>, Vec<&Case>) = cases.iter().partition(|case| {
        case.request
            .as_ref()
            .is_some_and(|request| request["path"] == ROSTER)
    });
    let mut outcomes = replayed(&updates);
    for case in rosters {
        outcomes.extend(replayed(&[case]));
    }
    assert_eq!(outcomes.len(), cases.len(), "every case is replayed");
    for (name, outcome) in &mut outcomes {
        if name == PYDANTIC_TEXT
            && matches!(outcome, Outcome::Diff(at) if at.starts_with("/response/body/detail/0"))
        {
            *outcome = Outcome::Match;
        }
    }
    assert_native("Attention", &outcomes, "the family is not mounted");
}

/// Each case asks for an offered option on a blocked prompt, so only its credential stops it.
#[test]
fn only_an_operator_credential_reaches_the_attention_host() {
    let cases = recorded();
    let case = |name: &str| {
        let mut case = cases
            .iter()
            .find(|case| case.name == name)
            .expect("a recorded case")
            .clone();
        let request = case.request.as_mut().expect("a request");
        request["body"]["answer"] = json!({"option": 1});
        case
    };
    in_fresh_run(None, async |run| {
        let handles = Handles::all(run);
        let host = handles.host.clone().expect("the recording host");
        let door = handles.door(run);
        let run = RunContext {
            door: &door,
            ..*run
        };
        for credential in ["own_session_token", "agent_token", "managed_cookie", "none"] {
            let case = case(&format!(
                "agents_http_admission_post_attention_entry_id_respond_{credential}"
            ));
            seat(&run, &case).await?;
            let outcome = replay_case(&case, &run).await;
            assert_eq!(outcome, Outcome::Match, "{credential}");
            assert_eq!(host.take(), [], "{credential}");
        }
        // The replay seeds the prompt and answers it once with the operator's key.
        let case = case(OPERATOR_CASE);
        seat(&run, &case).await?;
        let outcome = replay_case(&case, &run).await;
        assert!(matches!(outcome, Outcome::Diff(_)), "{outcome:?}");
        let request = case.request.as_ref().expect("a request");
        let path = request["path"].as_str().expect("a path");
        let entry = path.split('/').nth(3).expect("an entry").to_owned();
        let asked = host.take();
        assert!(
            matches!(&asked[..], [(id, Caller::ApiKey { .. })] if *id == entry),
            "{asked:?}"
        );
        let answer = exchange(
            &door,
            request,
            &[header(BREAK_GLASS_HEADER, run.break_glass)],
        )
        .await;
        assert_eq!(
            (answer.status, answer.json()),
            (
                502,
                json!({"detail": {"code": "injection_failed", "stage": "none"}})
            ),
        );
        assert_eq!(host.take(), [(entry, Caller::BreakGlass)]);
        Ok(())
    });
}

/// Ruling r3: a missing handle refuses only the routes that need it.
#[test]
fn each_route_needs_only_its_own_handles() {
    const ENTRY: &str = "session:27254000-0000-4000-8000-000000000001";
    const EPISODE: &str = "27254000-0000-4000-8000-000000000002";
    let fingerprint = "a".repeat(64);
    let update = |action: &str, body: Value| json!({"method": "POST", "path": format!("/api/attention/{ENTRY}/{action}"), "body": body});
    let requests = [
        json!({"method": "GET", "path": ROSTER}),
        update("metadata", json!({"text": "working", "ttl_ms": 60_000})),
        update("seen", json!({"attention_id": EPISODE})),
        update(
            "respond",
            json!({
                "attention_id": EPISODE, "fingerprint": fingerprint, "answer": {"option": 1},
            }),
        ),
    ];
    in_fresh_run(None, async |run| {
        run.db
            .batch_execute(&format!(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
                 VALUES (split_part('{ENTRY}', ':', 2)::uuid, 'attention-handles', '{MACHINE}',
                         'claude', '{E2E_PROJECT}', 'active');
                 INSERT INTO attention_states
                     (entry_id, attention_id, state, reason, kind, fingerprint, payload, since,
                      updated_at)
                 VALUES ('{ENTRY}', '{EPISODE}', 'blocked', 'synthetic_prompt', 'actionable',
                         '{fingerprint}', '{{\"options\": [{{\"option\": 1, \"label\": \"Yes\"}}]}}',
                         now(), now())"
            ))
            .await
            .map_err(|error| error.to_string())?;
        let all = Handles::all(run);
        let unbound = Some(Arc::default());
        for (missing, handles, statuses) in [
            ("nothing", all.clone(), [200, 200, 200, 502]),
            (
                "the store",
                Handles {
                    store: None,
                    ..all.clone()
                },
                [503; 4],
            ),
            (
                "the lease handle",
                Handles {
                    lease: None,
                    ..all.clone()
                },
                [503, 200, 200, 503],
            ),
            (
                "a bound lease",
                Handles {
                    lease: unbound,
                    ..all.clone()
                },
                [503, 200, 200, 503],
            ),
            (
                "the host",
                Handles {
                    host: None,
                    ..all.clone()
                },
                [200, 200, 200, 503],
            ),
        ] {
            let door = handles.door(run);
            for (request, expected) in requests.iter().zip(statuses) {
                let what = format!("{}, missing {missing}", request["path"]);
                let refused = exchange(&door, request, &[]).await;
                assert_eq!(refused.status, 401, "{what}, no credential");
                let answer = exchange(&door, request, &[bearer(run.operator)]).await;
                assert_eq!(answer.status, expected, "{what}: {:?}", answer.json());
                if expected == 503 {
                    assert_eq!(
                        answer.json(),
                        json!({"detail": {"code": "attention_unavailable"}}),
                        "{what}"
                    );
                }
            }
        }
        Ok(())
    });
}
