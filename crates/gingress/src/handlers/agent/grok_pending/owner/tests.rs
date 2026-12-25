use std::time::Duration;

use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::PoolSettings;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use gobby_workflows::event::{HookDecision, HookEventType, SessionSource};
use serde_json::{Value, json};
use time::OffsetDateTime;

use super::*;
use crate::adapters::context_delivery::ADDITIONAL_CONTEXT_LIMIT;
use crate::adapters::grok::GrokAdapter;
use crate::handlers::agent::grok_pending::state::{BRIEFING_VARIABLE, PendingDelivery};
use crate::sessions::lookup::{BindingOrigin, BindingRow, bind_lookup_row};

const MACHINE: &str = "7b300000-0000-4000-8000-000000000002";
const SESSION: &str = "7b300000-0000-4000-8000-000000000004";

fn database() -> anyhow::Result<RunDatabase> {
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
    let mut client = connect_readwrite_without_grant(database.url())?;
    client.batch_execute(
        "INSERT INTO users (id, email, name, password_hash) VALUES
            ('7b300000-0000-4000-8000-000000000001', 'grok-owner@example.invalid', 'Fixture', 'unused');
         INSERT INTO machines (id, owner_user_id) VALUES
            ('7b300000-0000-4000-8000-000000000002', '7b300000-0000-4000-8000-000000000001');
         INSERT INTO projects (id, name) VALUES
            ('7b300000-0000-4000-8000-000000000003', 'grok-owner-fixture');
         INSERT INTO sessions (id, external_id, machine_id, project_id, source, status, seq_num) VALUES
            ('7b300000-0000-4000-8000-000000000004', 'grok-provider-fixture',
             '7b300000-0000-4000-8000-000000000002', '7b300000-0000-4000-8000-000000000003',
             'grok', 'active', 1);
         INSERT INTO session_variables (session_id, variables) VALUES
            ('7b300000-0000-4000-8000-000000000004', '{\"unrelated\": true}');",
    )?;
    Ok(database)
}

fn event(event_type: HookEventType, envelope: &str) -> HookEvent {
    let mut event = HookEvent {
        event_type,
        session_id: "grok-provider-fixture".into(),
        source: SessionSource::Grok,
        timestamp: OffsetDateTime::UNIX_EPOCH,
        data: [("source_event_id".into(), json!(envelope))]
            .into_iter()
            .collect(),
        machine_id: Some(MACHINE.into()),
        cwd: None,
        user_id: None,
        project_id: None,
        task_id: None,
        workflow_id: None,
        metadata: Default::default(),
        lifecycle: Default::default(),
    };
    assert!(
        bind_lookup_row(
            &mut event,
            EpochScope::Local,
            MACHINE,
            Some(BindingRow {
                id: SESSION.into(),
                machine_id: Some(MACHINE.into()),
                project_id: "21000000-0000-4000-8000-0000000000b1".into(),
                source: "grok".into(),
                external_id: "fixture".into(),
                session_type: "terminal".into(),
                terminal_context: None,
            }),
            BindingOrigin::Ordinary,
        )
        .is_some()
    );
    event
}

async fn variables(pool: &Pool) -> anyhow::Result<Value> {
    let connection = pool.get().await?;
    Ok(connection
        .query_one(
            "SELECT variables FROM session_variables WHERE session_id = $1::text::uuid",
            &[&SESSION],
        )
        .await?
        .get(0))
}

#[test]
fn grok_pending_owner_preserves_briefing_until_receipt() -> anyhow::Result<()> {
    let database = database()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-ingress-grok-pending-owner-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            let owner = GrokPendingOwner::new(&pool);
            let mut prompt = event(HookEventType::BeforeAgent, "live-prompt");
            owner.mark_briefing_turn(&mut prompt).await?;
            assert_eq!(prompt.metadata[BRIEFING_TURN], true);
            let mut start = event(HookEventType::SessionStart, "live-start");
            let mut passive = HookResponse {
                context: Some("queued context".into()),
                ..HookResponse::default()
            };
            owner.process_response(&mut start, &mut passive).await?;
            let queued = variables(&pool).await?;
            assert_eq!(
                (
                    queued[BRIEFING_VARIABLE][0]["text"].as_str(),
                    passive.context
                ),
                (Some("queued context"), None)
            );
            assert_eq!(queued["unrelated"], true);

            let mut tool = event(HookEventType::BeforeTool, "live-tool");
            let adapter = GrokAdapter::new(EpochScope::Local);
            let unexpected_effect = |effect| Err(format!("unexpected paging effect: {effect:?}"));
            let mut denied = HookResponse {
                decision: HookDecision::Deny,
                ..HookResponse::default()
            };
            owner.flush_response(&mut tool, &mut denied).await?;
            assert!(denied.context.is_none());
            let refused = adapter
                .render_with_context(
                    "pre_tool_use",
                    &denied,
                    None,
                    ADDITIONAL_CONTEXT_LIMIT,
                    unexpected_effect,
                )
                .expect("render the denied response without paging");
            assert_eq!(refused["decision"], "deny");
            assert!(
                refused
                    .get("hookSpecificOutput")
                    .and_then(|output| output.get("additionalContext"))
                    .is_none()
            );
            assert_eq!(variables(&pool).await?, queued);

            let mut allowed = HookResponse::default();
            owner.flush_response(&mut tool, &mut allowed).await?;
            assert!(
                allowed
                    .context
                    .as_deref()
                    .is_some_and(|text| text.contains("queued context"))
            );
            let rendered = adapter
                .render_with_context(
                    "pre_tool_use",
                    &allowed,
                    None,
                    ADDITIONAL_CONTEXT_LIMIT,
                    unexpected_effect,
                )
                .expect("frame the staged page without paging it again");
            assert_eq!(rendered["continue"], true);
            assert_eq!(
                rendered["hookSpecificOutput"]["hookEventName"],
                "pre_tool_use"
            );
            assert_eq!(
                rendered["hookSpecificOutput"]["additionalContext"].as_str(),
                allowed.context.as_deref(),
            );
            assert_eq!(
                allowed.metadata[STAGED_EFFECTS]["grok_context_ids"],
                json!([queued[BRIEFING_VARIABLE][0]["id"]])
            );
            let prepared = variables(&pool).await?;
            assert_eq!(prepared[BRIEFING_VARIABLE], queued[BRIEFING_VARIABLE]);
            assert_eq!(prepared["unrelated"], true);

            let connection = pool.get().await?;
            let malformed = json!({ (BRIEFING_VARIABLE): {"unexpected": true}, "unrelated": true });
            connection
                .execute(
                    "UPDATE session_variables SET variables = $2 WHERE session_id = $1::text::uuid",
                    &[&SESSION, &malformed],
                )
                .await?;
            drop(connection);
            let mut retry_response = HookResponse {
                context: Some("untouched text".into()),
                ..HookResponse::default()
            };
            let original_response = retry_response.clone();
            assert!(matches!(
                owner
                    .process_response(&mut start, &mut retry_response)
                    .await,
                Err(PendingContextError::Storage { .. })
            ));
            assert_eq!(retry_response, original_response);
            assert_eq!(variables(&pool).await?, malformed);
            Ok(())
        })
}

const DIRECTIVE: &str = "Load the fixture plan guide.";

fn mailbox_component(id: Uuid) -> PendingComponent {
    PendingComponent {
        id: mailbox_component_id(&id.to_string()),
        text: "Mailbox fixture".into(),
        message_ids: vec![id.to_string()],
        parts: Vec::new(),
        staged_effects: Map::new(),
        plan_directive: None,
    }
}

#[test]
fn grok_stop_with_only_pending_mail_keeps_its_response_context() -> anyhow::Result<()> {
    let mut state = PendingState::default();
    state
        .briefing
        .enqueue(mailbox_component(Uuid::from_u128(1)));
    let mut variables = Map::new();
    state.write_variables(&mut variables)?;
    let mut response = HookResponse {
        context: Some("Stop context".into()),
        context_parts: vec![("stop".into(), "Stop context".into())],
        ..HookResponse::default()
    };
    let changed = prepare_response(
        &mut variables,
        &event(
            HookEventType::Stop,
            "1740000000000-00000000-0000-4000-8000-000000000001",
        ),
        &mut response,
        Uuid::parse_str(SESSION)?,
        false,
        &[],
    )?;
    assert!(!changed);
    assert_eq!(response.context.as_deref(), Some("Stop context"));
    assert_eq!(
        response.context_parts,
        [("stop".to_owned(), "Stop context".to_owned())]
    );
    Ok(())
}

fn mailbox_cap_database(
    session: Uuid,
    [first, second, third]: [Uuid; 3],
) -> anyhow::Result<RunDatabase> {
    let database = database()?;
    let mut client = connect_readwrite_without_grant(database.url())?;
    client.execute(
        "INSERT INTO inter_session_messages (id, from_session, to_session, content, sent_at)
         VALUES ($1, $4, $4, 'First fixture', now()),
                ($2, $4, $4, 'Second fixture', now()),
                ($3, $4, $4, 'Third fixture', now())",
        &[&first, &second, &third, &session],
    )?;
    Ok(database)
}

#[test]
fn grok_mailbox_cap_counts_queued_unacknowledged_messages() -> anyhow::Result<()> {
    let session = Uuid::parse_str(SESSION)?;
    let [first, second, third] = [1, 2, 3].map(Uuid::from_u128);
    let database = mailbox_cap_database(session, [first, second, third])?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-ingress-grok-mailbox-cap-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?;
        let owner = GrokPendingOwner::new(&pool);
        let expected = [
            mailbox_component_id(&first.to_string()),
            mailbox_component_id(&second.to_string()),
        ];
        let selected = owner
            .enqueue_mailbox(
                session,
                vec![mailbox_component(first), mailbox_component(second)],
                2,
                &|| true,
            )
            .await?;
        assert_eq!(
            selected.into_iter().map(|item| item.id).collect::<Vec<_>>(),
            expected
        );

        let selected = owner
            .enqueue_mailbox(session, vec![mailbox_component(third)], 2, &|| true)
            .await?;

        let stored = variables(&pool).await?;
        let briefing = stored[BRIEFING_VARIABLE]
            .as_array()
            .expect("briefing queue");
        assert_eq!(
            briefing
                .iter()
                .map(|item| item["id"].as_str().expect("briefing component ID"))
                .collect::<Vec<_>>(),
            expected
        );
        assert!(selected.is_empty());
        Ok(())
    })
}

#[test]
fn grok_mailbox_cap_counts_in_flight_delivery() -> anyhow::Result<()> {
    let session = Uuid::parse_str(SESSION)?;
    let [first, second, third] = [1, 2, 3].map(Uuid::from_u128);
    let database = mailbox_cap_database(session, [first, second, third])?;
    let mut components = PendingQueue::default();
    components.enqueue(mailbox_component(first));
    components.enqueue(mailbox_component(second));
    let state = PendingState {
        delivery: Some(PendingDelivery {
            envelope_id: "in-flight".into(),
            components,
        }),
        ..PendingState::default()
    };
    let mut queued = Map::new();
    state.write_variables(&mut queued)?;
    let mut client = connect_readwrite_without_grant(database.url())?;
    client.execute(
        "UPDATE session_variables SET variables = variables || $2 WHERE session_id = $1",
        &[&session, &Value::Object(queued)],
    )?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-ingress-grok-mailbox-in-flight-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?;
        let selected = GrokPendingOwner::new(&pool)
            .enqueue_mailbox(session, vec![mailbox_component(third)], 2, &|| true)
            .await?;
        let stored = variables(&pool).await?;
        let state = PendingState::from_variables(stored.as_object().expect("session variables"))?;
        assert!(state.briefing.pending().is_empty());
        assert_eq!(
            state
                .delivery
                .expect("in-flight delivery")
                .components
                .pending()
                .len(),
            2
        );
        assert!(selected.is_empty());
        Ok(())
    })
}

#[test]
fn grok_mailbox_prunes_delivered_and_missing_entries_before_the_cap() -> anyhow::Result<()> {
    let database = database()?;
    let session = Uuid::parse_str(SESSION)?;
    let delivered = Uuid::from_u128(1);
    let fresh = Uuid::from_u128(2);
    let mut state = PendingState::default();
    state.briefing.enqueue(mailbox_component(delivered));
    for id in (100_u128..).take(BRIEFING_MAX_COMPONENTS - 1) {
        state
            .briefing
            .enqueue(mailbox_component(Uuid::from_u128(id)));
    }
    let mut queued = Map::new();
    state.write_variables(&mut queued)?;
    let mut client = connect_readwrite_without_grant(database.url())?;
    client.execute(
        "UPDATE session_variables SET variables = variables || $2 WHERE session_id = $1",
        &[&session, &Value::Object(queued)],
    )?;
    client.execute(
        "INSERT INTO inter_session_messages (id, from_session, to_session, content, sent_at, delivered_at)
         VALUES ($1, $3, $3, 'Delivered fixture', now(), now()),
                ($2, $3, $3, 'Fresh fixture', now(), NULL)",
        &[&delivered, &fresh, &session],
    )?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-ingress-grok-mailbox-prune-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?;
        let fresh = mailbox_component(fresh);
        let selected = GrokPendingOwner::new(&pool)
            .enqueue_mailbox(
                session,
                vec![mailbox_component(delivered), fresh.clone()],
                2,
                &|| true,
            )
            .await?;
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].id, fresh.id);
        let stored = variables(&pool).await?;
        let briefing = stored[BRIEFING_VARIABLE]
            .as_array()
            .expect("briefing queue");
        assert_eq!(briefing.len(), 1);
        assert_eq!(briefing[0]["id"], fresh.id);
        Ok(())
    })
}

#[test]
fn grok_plan_filter_preserves_other_contributors_and_effects() -> anyhow::Result<()> {
    let database = database()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-ingress-grok-plan-filter-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            let owner = GrokPendingOwner::new(&pool);
            for (plan_mode, delivered, count) in
                [(false, false, 1), (true, false, 2), (true, true, 1)]
            {
                let state = json!({
                    "plan_mode": plan_mode,
                    "plan_skill_directive_delivered": delivered,
                    "unrelated": true,
                    (BRIEFING_VARIABLE): [
                        {
                            "id": "mixed",
                            "text": format!("{DIRECTIVE}\n\nKeep the notes.\n\n{DIRECTIVE}"),
                            "parts": [
                                ["skill:fixture-plan-guide", DIRECTIVE],
                                ["notes", "Keep the notes."],
                                ["quoted text", DIRECTIVE]
                            ],
                            "plan_directive": DIRECTIVE,
                            "staged_effects": {"session_variables": {
                                "plan_skill_directive_delivered": true, "other": "kept"
                            }}
                        },
                        {
                            "id": "duplicate",
                            "text": DIRECTIVE,
                            "parts": [["skill:fixture-plan-guide", DIRECTIVE]],
                            "plan_directive": DIRECTIVE,
                            "message_ids": ["fixture-message"],
                            "staged_effects": {"session_variables": {
                                "plan_skill_directive_delivered": true, "effect_only": true
                            }}
                        }
                    ]
                });
                pool.get()
                    .await?
                    .execute(
                        "UPDATE session_variables SET variables = $2 WHERE session_id = $1::text::uuid",
                        &[&SESSION, &state],
                    )
                    .await?;
                let mut tool = event(HookEventType::BeforeTool, "live-plan-filter");
                let mut response = HookResponse::default();
                owner.flush_response(&mut tool, &mut response).await?;
                let text = response.context.as_deref().unwrap_or_default();
                assert_eq!(text.matches(DIRECTIVE).count(), count);
                let notes = text.find("Keep the notes.").expect("other context survives");
                let quote = text.rfind(DIRECTIVE).expect("quoted context survives");
                assert!(notes < quote, "quoted contributor must remain after the notes");
                if plan_mode && !delivered {
                    let skill = text.find(DIRECTIVE).expect("fresh directive is delivered");
                    assert!(skill < notes, "tagged directive must remain before the notes");
                }
                let effects = &response.metadata[STAGED_EFFECTS];
                let updates = &effects["session_variables"];
                assert_eq!(updates["other"], "kept");
                assert_eq!(updates["effect_only"], true);
                assert_eq!(effects["pending_message_ids"], json!(["fixture-message"]));
                assert_eq!(
                    updates.get("plan_skill_directive_delivered"),
                    (plan_mode && !delivered).then_some(&Value::Bool(true))
                );
                let stored = variables(&pool).await?;
                assert_eq!(stored["plan_mode"], plan_mode);
                assert_eq!(stored["plan_skill_directive_delivered"], delivered);
                assert_eq!(stored["unrelated"], true);
            }
            Ok(())
        })
}

#[test]
fn grok_plan_filter_rechecks_final_effect_after_directive_page_ack() -> anyhow::Result<()> {
    let session = Uuid::parse_str(SESSION)?;
    let tool = event(HookEventType::BeforeTool, "live-final-plan-page");
    for plan_mode in [false, true] {
        let mut variables = Map::new();
        variables.insert("plan_mode".into(), json!(plan_mode));
        variables.insert(
            BRIEFING_VARIABLE.into(),
            json!([{
                "id": "page:6:prompt:2:2",
                "text": "Final payload.",
                "parts": [["notes", "Final payload."]],
                "plan_directive": DIRECTIVE,
                "staged_effects": {"session_variables": {
                    "plan_skill_directive_delivered": true,
                    "final_effect": "kept"
                }}
            }]),
        );
        let mut response = HookResponse::default();
        assert!(prepare_response(
            &mut variables,
            &tool,
            &mut response,
            session,
            false,
            &[],
        )?);
        let effects = &response.metadata[STAGED_EFFECTS];
        assert_eq!(effects["grok_context_ids"], json!(["page:6:prompt:2:2"]));
        let updates = &effects["session_variables"];
        assert_eq!(updates["final_effect"], "kept");
        assert_eq!(
            updates.get("plan_skill_directive_delivered"),
            plan_mode.then_some(&Value::Bool(true))
        );
    }
    Ok(())
}

/// Stash a synthetic rule's response and return the stored plan directive.
fn stashed_directive(delivered: Option<bool>, parts: &[(&str, &str)]) -> Option<String> {
    let mut response = HookResponse::default();
    response.add_context(
        parts
            .iter()
            .map(|(label, text)| ((*label).to_owned(), (*text).to_owned())),
        false,
    );
    let mut updates = serde_json::Map::new();
    updates.insert("fixture_rule_effect".into(), json!(true));
    if let Some(delivered) = delivered {
        updates.insert(PLAN_DELIVERED.into(), json!(delivered));
    }
    response.metadata.insert(
        STAGED_EFFECTS.into(),
        json!({ "session_variables": updates }),
    );
    let mut state = PendingState::default();
    let session = Uuid::parse_str(SESSION).expect("fixture session id");
    assert!(stash_response(
        &mut state,
        &event(HookEventType::BeforeAgent, "fixture-envelope"),
        &mut response,
        session,
    ));
    let [component] = state.briefing.pending() else {
        panic!("one staged briefing component");
    };
    component.plan_directive.clone()
}

/// grok_pending_context.py:412-413 with _is_plan_contributor (:210-211): a delivered plan
/// directive is recorded from the `skill:` part the rule's load effect contributed.
#[test]
fn grok_stash_records_the_delivered_skill_part_as_plan_directive() {
    assert_eq!(
        stashed_directive(
            Some(true),
            &[
                ("rule:fixture-router", "Fixture routing note"),
                ("skill:fixture-skill", "Load the fixture skill"),
            ],
        ),
        Some("Load the fixture skill".to_owned())
    );
}

/// Named divergence: Python marks only the part equal to the plan reference's directive
/// (:206-207, :412), which it names. Rust may not name a bundled reference (rule 16), and a
/// `skill:` part carries no rule provenance (gworkflows engine/effects.rs:79-85), so the first
/// `skill:` part is recorded even when another skill's part precedes the plan part.
#[test]
fn grok_stash_records_the_first_skill_part_ahead_of_the_plan_part() {
    assert_eq!(
        stashed_directive(
            Some(true),
            &[
                ("skill:fixture-other-skill", "Load the other fixture skill"),
                ("skill:fixture-skill", "Load the fixture skill"),
            ],
        ),
        Some("Load the other fixture skill".to_owned())
    );
}

/// Python records no directive when no part contributes it (:412, the `any` is false).
#[test]
fn grok_stash_without_a_skill_part_records_no_plan_directive() {
    assert_eq!(
        stashed_directive(
            Some(true),
            &[("rule:fixture-router", "Fixture routing note")]
        ),
        None
    );
}

/// Python's directive is empty unless the staged updates mark it delivered (:376-377).
#[test]
fn grok_stash_without_the_delivered_flag_records_no_plan_directive() {
    for delivered in [None, Some(false)] {
        assert_eq!(
            stashed_directive(
                delivered,
                &[("skill:fixture-skill", "Load the fixture skill")]
            ),
            None
        );
    }
}
