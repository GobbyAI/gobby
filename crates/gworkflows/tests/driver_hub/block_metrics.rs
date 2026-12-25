use super::*;

fn block_rule(id: u128, name: &str, priority: i32) -> StoredRule {
    StoredRule {
        id: Uuid::from_u128(id),
        name: name.into(),
        priority,
        definition: Some(json!({
            "event": "turn_end",
            "mandatory": true,
            "effects": [{"type": "block", "reason": "Synthetic block"}],
        })),
        ..note_row()
    }
}

async fn stop(driver: &impl RuleDriver, session: Option<Uuid>) -> HookDecision {
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook = event(SessionSource::Codex);
    let mut admission = Admission(0);
    driver
        .evaluate(input(&mut hook, session, &classes, &mut admission))
        .await
        .expect("evaluate the fixture Stop")
        .response
        .decision
}

pub(super) async fn assert_metrics(pool: &Pool, session: Option<Uuid>, expected: &[(&str, bool)]) {
    let client = pool.get().await.expect("fixture metrics reader");
    let rows = client
        .query(
            "SELECT name, success, result, latency_ms, session_id::text, project_id::text, \
             metadata_json::jsonb ->> 'evaluation_mode' AS mode \
             FROM metrics_events WHERE event_type = 'rule_eval' ORDER BY id",
            &[],
        )
        .await
        .expect("read durable rule metrics");
    assert_eq!(rows.len(), expected.len(), "one metric per blocked rule");
    for (row, (name, lookahead)) in rows.iter().zip(expected) {
        assert_eq!(row.get::<_, String>("name"), *name);
        assert!(!row.get::<_, bool>("success"));
        assert_eq!(row.get::<_, String>("result"), "block");
        assert_eq!(
            row.get::<_, Option<String>>("session_id"),
            session.map(|id| id.to_string())
        );
        assert_eq!(row.get::<_, Option<String>>("project_id"), None);
        assert_eq!(
            row.get::<_, Option<String>>("mode").as_deref(),
            lookahead.then_some("lookahead")
        );
        let latency = row.get::<_, f32>("latency_ms");
        assert!(latency.is_finite() && latency >= 0.0, "measured latency");
    }
}

#[test]
fn a_block_writes_one_durable_rule_metric() {
    let Some(db) = migrated_database() else {
        return;
    };
    let session = Uuid::from_u128(42);
    seed_step_fixture(db.url(), session);
    let pool = fixture_pool(db.url());
    let driver = hub_subject(
        &pool,
        Arc::new(Probe::default()),
        vec![note_row(), block_rule(2, "fixture-one-block", 20)],
    );
    fixture_runtime().block_on(async {
        assert_eq!(stop(&driver, Some(session)).await, HookDecision::Block);
        assert_metrics(&pool, Some(session), &[("fixture-one-block", false)]).await;
    });
}

#[test]
fn a_block_without_a_session_still_writes_a_metric() {
    let Some(db) = migrated_database() else {
        return;
    };
    let pool = fixture_pool(db.url());
    let driver = hub_subject(
        &pool,
        Arc::new(Probe::default()),
        vec![block_rule(2, "fixture-unbound-block", 20)],
    );
    fixture_runtime().block_on(async {
        assert_eq!(stop(&driver, None).await, HookDecision::Block);
        assert_metrics(&pool, None, &[("fixture-unbound-block", false)]).await;
    });
}

#[test]
fn a_second_block_is_counted_as_lookahead() {
    let Some(db) = migrated_database() else {
        return;
    };
    let session = Uuid::from_u128(42);
    seed_step_fixture(db.url(), session);
    let pool = fixture_pool(db.url());
    let driver = hub_subject(
        &pool,
        Arc::new(Probe::default()),
        vec![
            block_rule(2, "fixture-first-block", 10),
            block_rule(3, "fixture-lookahead-block", 20),
        ],
    );
    fixture_runtime().block_on(async {
        assert_eq!(stop(&driver, Some(session)).await, HookDecision::Block);
        assert_metrics(
            &pool,
            Some(session),
            &[
                ("fixture-first-block", false),
                ("fixture-lookahead-block", true),
            ],
        )
        .await;
    });
}

#[test]
fn a_suppressed_stop_still_counts_both_blocking_rules() {
    let Some(db) = migrated_database() else {
        return;
    };
    let session = Uuid::from_u128(42);
    seed_step_fixture(db.url(), session);
    let pool = fixture_pool(db.url());
    let driver = subject_with_store(
        vec![
            block_rule(2, "fixture-suppressed-first", 10),
            block_rule(3, "fixture-suppressed-second", 20),
        ],
        Arc::new(Probe::default()),
        Arc::new(lifecycle_rewrite::subject(
            lifecycle_rewrite::Seams::default(),
        )),
        HubDriverStore::new(&pool),
    );
    fixture_runtime().block_on(async {
        let client = pool.get().await.expect("fixture client");
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables, updated_at) \
                 VALUES ($1, '{\"_handoff_turn_end_pending\":true}', CURRENT_TIMESTAMP) \
                 ON CONFLICT (session_id) DO UPDATE SET variables = EXCLUDED.variables",
                &[&session],
            )
            .await
            .expect("seed pending handoff");
        assert_eq!(stop(&driver, Some(session)).await, HookDecision::Allow);
        assert_metrics(
            &pool,
            Some(session),
            &[
                ("fixture-suppressed-first", false),
                ("fixture-suppressed-second", false),
            ],
        )
        .await;
    });
}

#[test]
fn a_repeated_tool_call_counts_the_retry_limit_rule_as_lookahead() {
    let Some(db) = migrated_database() else {
        return;
    };
    let session = Uuid::from_u128(42);
    seed_step_fixture(db.url(), session);
    let pool = fixture_pool(db.url());
    let driver = subject_with_store(
        vec![
            StoredRule {
                definition: Some(json!({
                    "event": "before_tool",
                    "mandatory": true,
                    "effects": [{"type": "block", "reason": "Fixture original block"}],
                })),
                ..block_rule(2, "fixture-original-block", 10)
            },
            StoredRule {
                definition: Some(json!({
                    "event": "before_tool",
                    "mandatory": true,
                    "retry_limit": true,
                    "when": "block_state.get('consecutive_tool_blocks', 0) >= 1",
                    "effects": [{"type": "block", "reason": "Fixture retry limit"}],
                })),
                ..block_rule(3, "fixture-retry-limit", 20)
            },
        ],
        Arc::new(Probe::default()),
        Arc::new(lifecycle_rewrite::subject(
            lifecycle_rewrite::Seams::default(),
        )),
        HubDriverStore::new(&pool),
    );
    fixture_runtime().block_on(async {
        let classes = ToolClassPolicy::default();
        for rule_name in ["fixture-original-block", "fixture-retry-limit"] {
            let mut hook = event(SessionSource::Claude);
            hook.event_type = HookEventType::BeforeTool;
            hook.data = json!({"tool_name": "Read", "tool_input": {"file_path": "/fixture/note"}})
                .as_object()
                .expect("fixture tool input")
                .clone();
            let mut admission = Admission::default();
            let response = driver
                .evaluate(input(&mut hook, Some(session), &classes, &mut admission))
                .await
                .expect("evaluate the fixture call")
                .response;
            assert_eq!(response.decision, HookDecision::Block);
            assert!(
                response
                    .reason
                    .as_deref()
                    .unwrap_or_default()
                    .contains(rule_name)
            );
        }
        assert_metrics(
            &pool,
            Some(session),
            &[
                ("fixture-original-block", false),
                ("fixture-retry-limit", true),
            ],
        )
        .await;
    });
}

#[test]
fn a_rejected_metric_insert_preserves_the_block_audit_and_decision() {
    let Some(db) = migrated_database() else {
        return;
    };
    let session = Uuid::from_u128(42);
    seed_step_fixture(db.url(), session);
    let pool = fixture_pool(db.url());
    let driver = hub_subject(
        &pool,
        Arc::new(Probe::default()),
        vec![block_rule(2, "fixture-metric-rejection", 20)],
    );
    fixture_runtime().block_on(async {
        let client = pool.get().await.expect("fixture client");
        client
            .batch_execute(
                "RESET ROLE; ALTER TABLE metrics_events ADD CONSTRAINT fixture_reject_metric \
                 CHECK (event_type <> 'rule_eval') NOT VALID",
            )
            .await
            .expect("reject metrics only in the isolated database");
        assert_eq!(stop(&driver, Some(session)).await, HookDecision::Block);
        let audit = client
            .query_one("SELECT rule_id, result FROM workflow_audit_log", &[])
            .await
            .expect("exactly one block audit survives");
        assert_eq!(audit.get::<_, String>(0), "fixture-metric-rejection");
        assert_eq!(audit.get::<_, String>(1), "block");
        assert_metrics(&pool, Some(session), &[]).await;
        // Identity allocation survives the failed transaction and proves the insert was tried.
        let attempt = client
            .query_one("SELECT is_called FROM metrics_events_id_seq", &[])
            .await
            .expect("inspect isolated identity sequence");
        assert!(attempt.get::<_, bool>(0), "the metric insert was attempted");
    });
}
