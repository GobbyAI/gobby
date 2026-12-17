use std::{sync::Mutex, time::Duration};

use gobby_core::{
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    schema::{SchemaRunner, schema_identity},
};
use gobby_test_support::{
    database::start_migrated_run_database,
    hub_guard::{GuardMode, check_test_hub, database_url_for_tests},
};
use gobby_workflows::event::{HookDecision, HookEventType, SessionSource};
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

use super::*;
use crate::hook_handlers::{
    session_start::admission::{StartRow, StartRowKind},
    test_support::event,
};

const MACHINE: Uuid = Uuid::from_u128(401);
const PROJECT: Uuid = Uuid::from_u128(402);
const SESSION: Uuid = Uuid::from_u128(403);
const USER: Uuid = Uuid::from_u128(404);

#[derive(Debug, Eq, PartialEq)]
enum Call {
    Context(StartMode, bool),
    Timestamp(Uuid),
    Continuation(Uuid),
    BeforeResponse(Option<Uuid>),
    Commit(Uuid, i32, String),
    Model(Option<Uuid>, Option<String>),
    Broadcast(Option<String>),
}

#[derive(Default)]
struct Ports {
    calls: Mutex<Vec<Call>>,
    reference: Option<String>,
    claim: bool,
    failure: Option<Failure>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Failure {
    Timestamp,
    Continuation,
    Commit,
}

impl Ports {
    fn record(&self, call: Call) {
        self.calls.lock().unwrap().push(call);
    }

    fn result(&self, step: Failure) -> Result<(), HandlerError> {
        if self.failure == Some(step) {
            return Err(HandlerError::SeamUnavailable {
                message: format!("fixture {step:?} failure"),
            });
        }
        Ok(())
    }
}

impl SessionStartResponsePorts for Ports {
    fn context<'a>(
        &'a self,
        _event: &'a HookEvent,
        _row: &'a LifecycleRow,
        mode: &'a StartMode,
        pre_created: bool,
    ) -> StartEffect<'a, StartupContext> {
        Box::pin(async move {
            self.record(Call::Context(mode.clone(), pre_created));
            let mode = if self.claim {
                ContextMode::Full {
                    commit: Some(StartupClaim {
                        generation: 7,
                        owner: "fixture-owner".into(),
                    }),
                }
            } else {
                ContextMode::Live
            };
            Ok(StartupContext {
                session_ref: self.reference.clone(),
                mode,
                parts: Vec::new(),
            })
        })
    }

    fn stamp_compact_notification<'a>(&'a self, row: &'a LifecycleRow) -> StartEffect<'a> {
        Box::pin(async move {
            self.record(Call::Timestamp(row.identity.id));
            self.result(Failure::Timestamp)
        })
    }

    fn schedule_compact_continuation<'a>(&'a self, row: &'a LifecycleRow) -> StartEffect<'a> {
        Box::pin(async move {
            self.record(Call::Continuation(row.identity.id));
            self.result(Failure::Continuation)
        })
    }

    fn before_response<'a>(&'a self, row: Option<&'a LifecycleRow>) -> StartEffect<'a> {
        Box::pin(async move {
            self.record(Call::BeforeResponse(row.map(|row| row.identity.id)));
            Ok(())
        })
    }

    fn commit_context<'a>(
        &'a self,
        row: &'a LifecycleRow,
        claim: &'a StartupClaim,
    ) -> StartEffect<'a> {
        Box::pin(async move {
            self.record(Call::Commit(
                row.identity.id,
                claim.generation,
                claim.owner.clone(),
            ));
            self.result(Failure::Commit)
        })
    }

    fn observe_model<'a>(
        &'a self,
        event: &'a HookEvent,
        row: Option<&'a LifecycleRow>,
    ) -> StartEffect<'a> {
        Box::pin(async move {
            self.record(Call::Model(
                row.map(|row| row.identity.id),
                event
                    .data
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            ));
            Ok(())
        })
    }

    fn broadcast<'a>(
        &'a self,
        _event: &'a HookEvent,
        response: &'a HookResponse,
    ) -> StartEffect<'a> {
        Box::pin(async move {
            self.record(Call::Broadcast(response.system_message.clone()));
            Ok(())
        })
    }
}

fn scope() -> LifecycleScope {
    LifecycleScope {
        machine: MACHINE,
        project: PROJECT,
        verified_resume: None,
        verified_compact: None,
    }
}

fn ready(event: &HookEvent, mode: StartMode, pre_created: bool) -> MaterializedStart {
    MaterializedStart::Ready {
        row: Box::new(LifecycleRow {
            identity: StartRow {
                id: SESSION,
                external_id: event.session_id.clone(),
                machine_id: MACHINE,
                project_id: PROJECT,
                source: event.source,
                kind: StartRowKind::Terminal,
                status: Some("active".into()),
            },
            parent_id: None,
            agent_run_id: None,
            transcript_path: None,
            terminal_context: json!({"cwd": "/fixture/work"}).as_object().cloned(),
        }),
        mode,
        pre_created,
    }
}

async fn replay(
    name: &str,
    source: SessionSource,
    mode: StartMode,
    claim: bool,
) -> (Vec<Call>, Vec<Call>) {
    let fixtures: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/contracts/pipeline/cases/session_start.json",
    )))
    .unwrap();
    let case = fixtures["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["id"] == name)
        .unwrap();
    let expected = &case["expect"]["response"];
    let mut event = event(HookEventType::SessionStart);
    event.source = source;
    event.data = case["payload"].as_object().unwrap().clone();
    event.session_id = event.data["session_id"].as_str().unwrap().into();
    let ports = Ports {
        reference: expected["metadata"]["session_ref"]
            .as_str()
            .map(str::to_owned),
        claim,
        ..Ports::default()
    };
    let start = ready(&event, mode.clone(), false);

    let response = session_start(&mut event, &scope(), start, &ports).await;

    assert!(
        response.is_ok(),
        "{name} must compose a SessionStart response"
    );
    let response = response.unwrap();
    let banner = expected["system_message"]
        .as_str()
        .unwrap()
        .replace("<uuid>", &SESSION.to_string());
    assert_eq!(response.system_message.as_deref(), Some(banner.as_str()));
    assert_eq!(response.metadata["session_id"], json!(SESSION));
    assert_eq!(
        response.metadata["session_ref"],
        expected["metadata"]["session_ref"]
    );
    assert_eq!(response.metadata["terminal_cwd"], "/fixture/work");
    let is_compact = mode == StartMode::Compact;
    let mut calls = vec![Call::Context(mode, false)];
    if is_compact {
        calls.extend([Call::Timestamp(SESSION), Call::Continuation(SESSION)]);
    }
    calls.push(Call::BeforeResponse(Some(SESSION)));
    if claim {
        calls.push(Call::Commit(SESSION, 7, "fixture-owner".into()));
    }
    let model = event
        .data
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_owned);
    calls.extend([
        Call::Model(Some(SESSION), model),
        Call::Broadcast(Some(banner)),
    ]);
    let recorded_calls = case["expect"]["collaborator_calls"].as_array().unwrap();
    let claimed_tasks = recorded_calls
        .iter()
        .position(|call| call["method"] == "list_tasks");
    let broadcast = recorded_calls
        .iter()
        .position(|call| call["method"] == "broadcast_event");
    assert!(
        claimed_tasks
            .zip(broadcast)
            .is_some_and(|(tasks, frame)| tasks < frame)
    );
    (ports.calls.into_inner().unwrap(), calls)
}

#[tokio::test]
async fn recorded_resume_returns_banner_then_observes_and_broadcasts() {
    let (observed, expected) = replay(
        "claude-session-start-resumed",
        SessionSource::Claude,
        StartMode::Resume,
        false,
    )
    .await;
    assert_eq!(observed, expected);
}

#[tokio::test]
async fn recorded_clear_commits_owned_full_context_before_observation() {
    let (observed, expected) = replay(
        "claude-session-start-cleared",
        SessionSource::Claude,
        StartMode::Clear,
        true,
    )
    .await;
    assert_eq!(observed, expected);
}

#[tokio::test]
async fn recorded_compact_stamps_then_schedules_from_settled_row() {
    let (observed, expected) = replay(
        "codex-session-start-compacted",
        SessionSource::Codex,
        StartMode::Compact,
        true,
    )
    .await;
    assert_eq!(observed, expected);
}

#[tokio::test]
async fn refused_terminal_identity_is_absent_even_if_the_payload_reports_it() {
    let mut event = event(HookEventType::SessionStart);
    event.data.insert(
        "terminal_context".into(),
        json!({"gobby_terminal_id": "unbound"}),
    );
    let start = ready(&event, StartMode::Resume, true);
    let ports = Ports::default();

    let response = session_start(&mut event, &scope(), start, &ports).await;

    assert!(
        response.is_ok(),
        "a refused bind must still return the settled session response"
    );
    let response = response.unwrap();
    assert_eq!(response.metadata["is_pre_created"], true);
    assert_eq!(response.metadata["terminal_cwd"], "/fixture/work");
    assert!(!response.metadata.contains_key("terminal_gobby_terminal_id"));
}

#[tokio::test]
async fn deferred_start_never_reads_or_claims_context() {
    let mut event = event(HookEventType::SessionStart);
    event.data.insert("model".into(), json!("fixture-model"));
    let ports = Ports::default();

    let response = session_start(&mut event, &scope(), MaterializedStart::Defer, &ports).await;

    assert!(
        response.is_ok(),
        "deferred startup must acknowledge without a session banner"
    );
    assert_eq!(response.unwrap().system_message, None);
    assert_eq!(
        ports.calls.into_inner().unwrap(),
        [
            Call::Model(None, Some("fixture-model".into())),
            Call::Broadcast(None)
        ],
    );
}

#[tokio::test]
async fn fresh_start_commits_then_observes_model_and_broadcasts_the_response() {
    let mut event = event(HookEventType::SessionStart);
    event.data.insert("model".into(), json!("fixture-model"));
    let ports = Ports {
        claim: true,
        ..Ports::default()
    };
    let start = ready(&event, StartMode::Startup, false);

    let response = session_start(&mut event, &scope(), start, &ports).await;

    assert!(
        response.is_ok(),
        "fresh startup must return a composed response"
    );
    let banner = format!("\nGobby Session ID: {SESSION}");
    assert_eq!(
        response.unwrap().system_message.as_deref(),
        Some(banner.as_str())
    );
    assert_eq!(
        ports.calls.into_inner().unwrap(),
        [
            Call::Context(StartMode::Startup, false),
            Call::BeforeResponse(Some(SESSION)),
            Call::Commit(SESSION, 7, "fixture-owner".into()),
            Call::Model(Some(SESSION), Some("fixture-model".into())),
            Call::Broadcast(Some(banner)),
        ]
    );
}

#[tokio::test]
async fn skipped_and_refused_starts_do_not_prepare_context() {
    for (start, decision, reason) in [
        (MaterializedStart::Skip, HookDecision::Allow, None),
        (
            MaterializedStart::Refuse("fixture refusal".into()),
            HookDecision::Block,
            Some("fixture refusal"),
        ),
    ] {
        let mut event = event(HookEventType::SessionStart);
        let ports = Ports::default();

        let response = session_start(&mut event, &scope(), start, &ports).await;

        assert!(response.is_ok(), "skip and refusal both produce a response");
        let response = response.unwrap();
        assert_eq!(response.decision, decision);
        assert_eq!(response.reason.as_deref(), reason);
        assert_eq!(
            ports.calls.into_inner().unwrap(),
            [Call::Model(None, None), Call::Broadcast(None)]
        );
    }
}

#[tokio::test]
async fn without_row_composes_scoped_metadata_without_commit() {
    let mut event = event(HookEventType::SessionStart);
    let ports = Ports::default();

    let response = session_start(&mut event, &scope(), MaterializedStart::WithoutRow, &ports).await;

    assert!(
        response.is_ok(),
        "no-row start still composes the scoped response"
    );
    let response = response.unwrap();
    assert_eq!(response.metadata["session_id"], Value::Null);
    assert_eq!(response.metadata["project_id"], json!(PROJECT));
    assert_eq!(
        ports.calls.into_inner().unwrap(),
        [
            Call::BeforeResponse(None),
            Call::Model(None, None),
            Call::Broadcast(None),
        ]
    );
}

#[tokio::test]
async fn compact_timestamp_scheduling_and_claim_commit_failures_keep_the_response() {
    for failure in [Failure::Timestamp, Failure::Continuation, Failure::Commit] {
        let mut event = event(HookEventType::SessionStart);
        let ports = Ports {
            claim: true,
            failure: Some(failure),
            ..Ports::default()
        };
        let start = ready(&event, StartMode::Compact, false);

        let response = session_start(&mut event, &scope(), start, &ports).await;

        assert!(
            response.is_ok(),
            "{failure:?} must not discard a valid compact response"
        );
        let banner = format!("\nGobby Session ID: {SESSION}");
        assert_eq!(
            response.unwrap().system_message.as_deref(),
            Some(banner.as_str())
        );
        assert_eq!(
            ports.calls.into_inner().unwrap(),
            [
                Call::Context(StartMode::Compact, false),
                Call::Timestamp(SESSION),
                Call::Continuation(SESSION),
                Call::BeforeResponse(Some(SESSION)),
                Call::Commit(SESSION, 7, "fixture-owner".into()),
                Call::Model(Some(SESSION), None),
                Call::Broadcast(Some(banner)),
            ],
            "{failure:?}"
        );
    }
}

fn prior_context_evidence() -> startup_claim::ContextEvidence {
    startup_claim::ContextEvidence {
        pending_context_reset: false,
        agent_context_injected: true,
        startup_claim_committed: true,
        help_deferred_activation: false,
        message_count: 1,
        turn_count: 1,
    }
}

#[tokio::test]
async fn explicit_context_loss_forces_full_even_if_a_claim_is_unavailable() {
    for (mode, reset) in [
        (StartMode::Clear, false),
        (StartMode::Compact, false),
        (StartMode::Resume, true),
    ] {
        let evidence = startup_claim::ContextEvidence {
            pending_context_reset: reset,
            ..prior_context_evidence()
        };

        let unowned =
            startup_claim::decide_context(&mode, &evidence, async || Ok(ContextMode::Live))
                .await
                .unwrap();
        assert_eq!(unowned, ContextMode::Full { commit: None });

        let owned = startup_claim::decide_context(&mode, &evidence, async || {
            Ok(ContextMode::Full {
                commit: Some(StartupClaim {
                    generation: 8,
                    owner: "fixture-owner".into(),
                }),
            })
        })
        .await
        .unwrap();
        assert_eq!(
            owned,
            ContextMode::Full {
                commit: Some(StartupClaim {
                    generation: 8,
                    owner: "fixture-owner".into()
                })
            }
        );
    }
}

#[tokio::test]
async fn prior_context_is_live_without_attempting_allocation() {
    let mut attempted = false;
    let mode =
        startup_claim::decide_context(&StartMode::Resume, &prior_context_evidence(), async || {
            attempted = true;
            Ok(ContextMode::Full { commit: None })
        })
        .await
        .unwrap();

    assert_eq!(mode, ContextMode::Live);
    assert!(!attempted);
}

#[tokio::test]
async fn help_only_activity_defers_to_the_durable_claim() {
    let evidence = startup_claim::ContextEvidence {
        agent_context_injected: false,
        startup_claim_committed: false,
        help_deferred_activation: true,
        ..prior_context_evidence()
    };

    let result = startup_claim::decide_context(&StartMode::Startup, &evidence, async || {
        Ok(ContextMode::Full { commit: None })
    })
    .await
    .unwrap();

    assert_eq!(result, ContextMode::Full { commit: None });
}

fn with_database(
    run: impl for<'a> AsyncFnOnce(&'a Pool, &'a StartRow) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    anyhow::ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-session-start-response-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            let client = pool.get().await?;
            client.execute("INSERT INTO users (id, email, name, password_hash) VALUES ($1, 'session-start-response@example.invalid', 'Fixture', 'unused')", &[&USER]).await?;
            client.execute("INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)", &[&MACHINE, &USER]).await?;
            client.execute("INSERT INTO projects (id, name) VALUES ($1, 'fixture')", &[&PROJECT]).await?;
            client.execute(
                "INSERT INTO sessions (id, external_id, machine_id, project_id, source, session_type, status)
                 VALUES ($1, 'fixture-external', $2, $3, 'claude', 'terminal', 'active')",
                &[&SESSION, &MACHINE, &PROJECT],
            ).await?;
            drop(client);
            let row = StartRow {
                id: SESSION,
                external_id: "fixture-external".into(),
                machine_id: MACHINE,
                project_id: PROJECT,
                source: SessionSource::Claude,
                kind: StartRowKind::Terminal,
                status: Some("active".into()),
            };
            run(&pool, &row).await
        })
}

#[test]
fn concurrent_claimants_have_one_full_owner_and_commit_checks_generation() -> anyhow::Result<()> {
    use startup_claim::{ClaimOwner, claim_context, commit_context};

    with_database(async |pool, row| {
        let (first, second) = tokio::join!(
            claim_context(pool, row, ClaimOwner::New("owner-one")),
            claim_context(pool, row, ClaimOwner::New("owner-two")),
        );
        let owned = match (first.unwrap(), second.unwrap()) {
            (
                ContextMode::Full {
                    commit: Some(claim),
                },
                ContextMode::Live,
            )
            | (
                ContextMode::Live,
                ContextMode::Full {
                    commit: Some(claim),
                },
            ) => claim,
            seen => panic!("expected one durable Full claim and one Live result, got {seen:?}"),
        };
        let stale = StartupClaim {
            generation: owned.generation - 1,
            owner: owned.owner.clone(),
        };
        assert!(!commit_context(pool, row, &stale).await.unwrap());
        assert!(commit_context(pool, row, &owned).await.unwrap());
        assert!(!commit_context(pool, row, &owned).await.unwrap());
        Ok(())
    })
}

#[test]
fn preflight_adoption_reuses_exact_owner_and_generation_without_committing() -> anyhow::Result<()> {
    use startup_claim::{ClaimOwner, claim_context};

    with_database(async |pool, row| {
        let client = pool.get().await?;
        client.execute(
            "UPDATE sessions SET startup_claim_generation = 7, startup_claim_owner = 'preflight',
             startup_claim_state = 'claimed' WHERE id = $1",
            &[&row.id],
        ).await?;
        let proof = StartupClaim {
            generation: 7,
            owner: "preflight".into(),
        };
        assert_eq!(
            claim_context(pool, row, ClaimOwner::Unproven)
                .await
                .unwrap(),
            ContextMode::Live
        );
        assert_eq!(
            claim_context(pool, row, ClaimOwner::New("foreign"))
                .await
                .unwrap(),
            ContextMode::Live
        );
        let observed = claim_context(pool, row, ClaimOwner::Preflight(&proof))
            .await
            .unwrap();
        assert_eq!(observed, ContextMode::Full { commit: None });
        let state: String = client
            .query_one(
                "SELECT startup_claim_state FROM sessions WHERE id = $1",
                &[&row.id],
            )
            .await?
            .get(0);
        assert_eq!(state, "claimed");
        Ok(())
    })
}

#[test]
fn claim_and_commit_preserve_a_row_outside_the_machine_or_project() -> anyhow::Result<()> {
    use startup_claim::{ClaimOwner, claim_context, commit_context};

    with_database(async |pool, row| {
        let foreign_machine = StartRow {
            machine_id: Uuid::from_u128(405),
            ..row.clone()
        };
        let foreign_project = StartRow {
            project_id: Uuid::from_u128(406),
            ..row.clone()
        };
        for foreign in [&foreign_machine, &foreign_project] {
            assert_eq!(
                claim_context(pool, foreign, ClaimOwner::New("fixture-owner"))
                    .await
                    .unwrap(),
                ContextMode::Live
            );
        }
        let client = pool.get().await?;
        let generation: i32 = client
            .query_one(
                "SELECT startup_claim_generation FROM sessions WHERE id = $1",
                &[&row.id],
            )
            .await?
            .get(0);
        assert_eq!(generation, 0);
        client.execute(
            "UPDATE sessions SET startup_claim_generation = 7, startup_claim_owner = 'fixture-owner',
             startup_claim_state = 'claimed' WHERE id = $1", &[&row.id],
        ).await?;
        let proof = StartupClaim {
            generation: 7,
            owner: "fixture-owner".into(),
        };
        for foreign in [&foreign_machine, &foreign_project] {
            assert!(!commit_context(pool, foreign, &proof).await.unwrap());
        }
        let state: String = client
            .query_one(
                "SELECT startup_claim_state FROM sessions WHERE id = $1",
                &[&row.id],
            )
            .await?
            .get(0);
        assert_eq!(state, "claimed");
        Ok(())
    })
}

#[test]
fn compact_timestamp_uses_reconciliation_rfc3339_without_rewriting_other_state()
-> anyhow::Result<()> {
    with_database(async |pool, row| {
        let client = pool.get().await?;
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
                &[&row.id, &json!({"unrelated": "keep"})],
            )
            .await?;
        let received_at = OffsetDateTime::parse("2026-12-17T14:30:00Z", &Rfc3339)?;

        context_variables::stamp_compact_notification(pool, row, received_at)
            .await
            .unwrap();

        let variables: Value = client
            .query_one(
                "SELECT variables FROM session_variables WHERE session_id = $1",
                &[&row.id],
            )
            .await?
            .get(0);
        let marker = variables["compact_notification_started_at"].as_str();
        assert_eq!(
            marker.and_then(|value| OffsetDateTime::parse(value, &Rfc3339).ok()),
            Some(received_at)
        );
        assert_eq!(variables["unrelated"], "keep");
        Ok(())
    })
}

#[test]
fn profile_read_failure_still_seeds_empty_content_and_preserves_other_context() -> anyhow::Result<()>
{
    struct OfflineProfile;

    impl context_variables::UserProfileReader for OfflineProfile {
        fn read(&self) -> StartEffect<'_, String> {
            Box::pin(async {
                Err(HandlerError::SeamUnavailable {
                    message: "fixture profile reader offline".into(),
                })
            })
        }
    }

    with_database(async |pool, row| {
        let client = pool.get().await?;
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
                &[
                    &row.id,
                    &json!({"user_profile_content": "stale", "unrelated": true}),
                ],
            )
            .await?;
        context_variables::seed_user_profile(pool, row, &OfflineProfile)
            .await
            .unwrap();
        let variables: Value = client
            .query_one(
                "SELECT variables FROM session_variables WHERE session_id = $1",
                &[&row.id],
            )
            .await?
            .get(0);
        assert_eq!(
            variables,
            json!({"user_profile_content": "", "unrelated": true})
        );
        Ok(())
    })
}

#[test]
fn resetting_agent_context_and_persisting_task_text_preserve_unrelated_variables()
-> anyhow::Result<()> {
    with_database(async |pool, row| {
        let client = pool.get().await?;
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
                &[
                    &row.id,
                    &json!({"_agent_context_injected": true, "unrelated": true}),
                ],
            )
            .await?;
        context_variables::reset_agent_context(pool, row)
            .await
            .unwrap();
        let text = "You are working on task: Fixture task (#17)";
        context_variables::persist_task_context(pool, row, text)
            .await
            .unwrap();
        let variables: Value = client
            .query_one(
                "SELECT variables FROM session_variables WHERE session_id = $1",
                &[&row.id],
            )
            .await?
            .get(0);
        assert_eq!(
            variables,
            json!({
                "_agent_context_injected": false,
                "_agent_context_rehydrate_pending": true,
                "task_context": text,
                "unrelated": true,
            })
        );
        Ok(())
    })
}
