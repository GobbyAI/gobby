use super::*;
use gobby_core::write_fence::WriteFence;

fn envelope(call: u32) -> String {
    let timestamp = 1_767_225_500_000 + i64::from(call);
    format!("n-{timestamp}-agy-redelivery-{call}")
}

fn receipt_store(hub: &Hub) -> Result<Arc<dyn ReceiptPreparation>> {
    let now = "2026-01-01T00:00:00Z".parse::<chrono::DateTime<chrono::Utc>>()?;
    Ok(Arc::new(HubReceiptPreparation::new(
        Arc::clone(&hub.pool),
        Arc::new(move || now),
    )))
}

fn post_invocation(
    hub: &Hub,
    store: &Arc<dyn ReceiptPreparation>,
    call: u32,
    execution: i32,
) -> Result<Value> {
    invoke(
        hub,
        store,
        call,
        "PostInvocation",
        json!({"executionNum": execution}),
        deny,
    )
}

fn invoke(
    hub: &Hub,
    store: &Arc<dyn ReceiptPreparation>,
    call: u32,
    kind: &'static str,
    fields: Value,
    reply: Reply,
) -> Result<Value> {
    let delivery = agy(hub, kind, fields).envelope(&envelope(call));
    invoke_delivery(hub, store, &delivery, reply)
}

fn invoke_delivery(
    hub: &Hub,
    store: &Arc<dyn ReceiptPreparation>,
    delivery: &Delivery,
    reply: Reply,
) -> Result<Value> {
    let (answer, _, _) = run_passes(hub, delivery, (allow, reply), Some(Arc::clone(store)))?;
    let (response, _) = answer.map_err(|error| anyhow::anyhow!("{error:?}"))?;
    Ok(response)
}

fn age_receipt(admin: &mut postgres::Client, original_call: u32) -> Result<()> {
    let changed = admin.execute(
        "UPDATE hook_receipt_effects
         SET transition_at = transition_at - interval '16 seconds'
         WHERE original_envelope_id = $1 AND state = 'prepared'",
        &[&envelope(original_call)],
    )?;
    ensure!(changed == 1, "call {original_call} has a prepared receipt");
    Ok(())
}

fn budget(admin: &mut postgres::Client, session: &str) -> Result<i64> {
    let row = admin.query_one(
        "SELECT COALESCE(SUM(count), 0) FROM hook_force_continue_budgets
         WHERE session_id = $1::text::uuid",
        &[&session],
    )?;
    Ok(row.get(0))
}

fn assert_receipt_unchanged(admin: &mut postgres::Client, call: u32) -> Result<()> {
    let row = admin.query_one(
        "SELECT original_envelope_id, current_envelope_id, delivery_generation, state
         FROM hook_receipt_effects WHERE session_id = $1::text::uuid",
        &[&SESSION],
    )?;
    assert_eq!(row.get::<_, String>(0), envelope(call));
    assert_eq!(row.get::<_, String>(1), envelope(call));
    assert_eq!(row.get::<_, i32>(2), 1);
    assert_eq!(row.get::<_, String>(3), "prepared");
    Ok(())
}

fn assert_continuation_unavailable(
    hub: &Hub,
    store: &Arc<dyn ReceiptPreparation>,
    call: u32,
) -> Result<()> {
    let delivery = agy(hub, "PostInvocation", json!({"executionNum": 7})).envelope(&envelope(call));
    let (answer, _, _) = run_passes(hub, &delivery, (allow, deny), Some(Arc::clone(store)))?;
    assert!(
        matches!(answer, Err(AdapterExecutionError::Unavailable { .. })),
        "the continuation needs the fenced receipt store: {answer:?}",
    );
    Ok(())
}

fn forces(response: &Value) -> bool {
    response["terminationBehavior"] == "force_continue"
}

#[test]
fn redelivered_post_invocation_stays_within_the_turn_limit() -> Result<()> {
    let hub = agy_hub()?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let store = receipt_store(&hub)?;
    for call in 1..=10 {
        let response = post_invocation(&hub, &store, call, 7)?;
        let receipt = &response["_gobby_delivery_receipt"];
        assert_eq!(
            receipt["original_envelope_id"],
            envelope(call),
            "call {call}"
        );
        assert_eq!(receipt["delivery_generation"], 1, "call {call}");
        assert!(forces(&response), "call {call} should force continuation");
        assert_eq!(budget(&mut admin, SESSION)?, i64::from(call));
    }

    // Only the eighth call is eligible for carry-forward. Both later deliveries
    // arrive during the same user turn, including a fresh execution number.
    age_receipt(&mut admin, 8)?;
    let eleventh = post_invocation(&hub, &store, 11, 7)?;
    age_receipt(&mut admin, 8)?;
    let twelfth = post_invocation(&hub, &store, 12, 8)?;
    assert_eq!(
        [forces(&eleventh), forces(&twelfth)],
        [false, false],
        "exhausted turn: call 11 receipt {}, call 12 receipt {}, total budget {}",
        eleventh["_gobby_delivery_receipt"],
        twelfth["_gobby_delivery_receipt"],
        budget(&mut admin, SESSION)?,
    );
    assert_eq!(eleventh["injectSteps"], unforced()["injectSteps"]);
    assert_eq!(twelfth["injectSteps"], unforced()["injectSteps"]);
    Ok(())
}

#[test]
fn carried_receipt_charges_the_new_delivery_once() -> Result<()> {
    let hub = agy_hub()?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let store = receipt_store(&hub)?;
    let first = post_invocation(&hub, &store, 1, 7)?;
    assert!(forces(&first));
    assert_eq!(budget(&mut admin, SESSION)?, 1);

    age_receipt(&mut admin, 1)?;
    let second = post_invocation(&hub, &store, 2, 7)?;
    let charged = budget(&mut admin, SESSION)?;
    let repeated = post_invocation(&hub, &store, 2, 7)?;
    assert!(forces(&second));
    let receipt = &second["_gobby_delivery_receipt"];
    assert_eq!(receipt["original_envelope_id"], envelope(1));
    assert_eq!(receipt["delivery_generation"], 2);
    assert_eq!(&repeated["_gobby_delivery_receipt"], receipt);
    assert_eq!(
        [charged, budget(&mut admin, SESSION)?],
        [2, 2],
        "a new delivery spends one slot even when it carries an older receipt",
    );
    Ok(())
}

fn invocation_fields(number: u32) -> Value {
    // The 1.1.18 recording uses these fields for both invocation hooks and
    // provides no executionNum in either hook.
    json!({
        "artifactDirectoryPath": "/fixture/agy/artifacts",
        "initialNumSteps": 1,
        "invocationNum": number,
        "modelName": "fixture-model",
        "transcriptPath": "/fixture/agy/transcript_full.jsonl",
    })
}

#[test]
fn recorded_invocation_shape_gets_ten_continuations_without_an_execution_number() -> Result<()> {
    let hub = agy_hub()?;
    let store = receipt_store(&hub)?;
    let mut observed = Vec::new();
    for invocation in 0..=10 {
        let fields = invocation_fields(invocation);
        let pre = invocation * 2 + 1;
        invoke(&hub, &store, pre, "PreInvocation", fields.clone(), allow)?;
        let response = invoke(&hub, &store, pre + 1, "PostInvocation", fields, deny)?;
        observed.push(forces(&response));
    }
    assert_eq!(
        observed,
        [
            true, true, true, true, true, true, true, true, true, true, false
        ],
        "the recorded provider payload has a per-turn continuation limit",
    );
    Ok(())
}

#[test]
fn only_a_new_pre_invocation_zero_resets_the_budget() -> Result<()> {
    let hub = agy_hub()?;
    let store = receipt_store(&hub)?;
    invoke(
        &hub,
        &store,
        1,
        "PreInvocation",
        invocation_fields(0),
        allow,
    )?;
    for call in 2..=11 {
        assert!(forces(&post_invocation(&hub, &store, call, 7)?));
    }

    let mut observed = Vec::new();
    for (pre, fields) in [
        (12, json!({})),
        (14, json!({"invocationNum": null})),
        (16, json!({"invocationNum": "0"})),
        (18, invocation_fields(1)),
    ] {
        invoke(&hub, &store, pre, "PreInvocation", fields, allow)?;
        observed.push(forces(&post_invocation(&hub, &store, pre + 1, 7)?));
    }

    let next_turn = 20;
    invoke(
        &hub,
        &store,
        next_turn,
        "PreInvocation",
        invocation_fields(0),
        allow,
    )?;
    for call in 21..=30 {
        observed.push(forces(&post_invocation(&hub, &store, call, 7)?));
    }
    invoke(
        &hub,
        &store,
        next_turn,
        "PreInvocation",
        invocation_fields(0),
        allow,
    )?;
    observed.push(forces(&post_invocation(&hub, &store, 31, 7)?));

    assert_eq!(
        observed,
        [
            false, false, false, false, true, true, true, true, true, true, true, true, true, true,
            false
        ],
        "only the first delivery of a genuine new turn can refill the budget",
    );
    Ok(())
}

#[test]
fn stop_and_post_invocation_share_the_user_turn_budget() -> Result<()> {
    let hub = agy_hub()?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let store = receipt_store(&hub)?;
    invoke(
        &hub,
        &store,
        1,
        "PreInvocation",
        invocation_fields(0),
        allow,
    )?;
    let mut observed = Vec::new();
    for call in 2..=13 {
        let continued = if call % 2 == 0 {
            forces(&invoke(
                &hub,
                &store,
                call,
                "PostInvocation",
                invocation_fields(call / 2 - 1),
                deny,
            )?)
        } else {
            let response = invoke(
                &hub,
                &store,
                call,
                "Stop",
                json!({"executionNum": call, "fullyIdle": true, "terminationReason": "STOP"}),
                deny,
            )?;
            response["decision"] == "continue"
        };
        observed.push((continued, budget(&mut admin, SESSION)?));
    }
    let within_limit = observed[..10]
        .iter()
        .copied()
        .eq((1..=10).map(|count| (true, count)));
    assert!(
        within_limit && !observed[10].0 && !observed[11].0,
        "both hook kinds share a ten-slot budget: {observed:?}",
    );
    Ok(())
}

#[test]
fn an_older_turn_start_does_not_refill_the_current_turn() -> Result<()> {
    let hub = agy_hub()?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let store = receipt_store(&hub)?;
    let start = |call| {
        invoke(
            &hub,
            &store,
            call,
            "PreInvocation",
            invocation_fields(0),
            allow,
        )
    };
    start(1)?;
    for call in 2..=3 {
        assert!(forces(&post_invocation(&hub, &store, call, 7)?));
    }
    start(4)?;
    let reset = budget(&mut admin, SESSION)?;
    assert!(forces(&post_invocation(&hub, &store, 5, 7)?));
    let before_replay = budget(&mut admin, SESSION)?;
    start(1)?;
    let after_replay = budget(&mut admin, SESSION)?;
    assert!(forces(&post_invocation(&hub, &store, 6, 7)?));
    assert_eq!(
        [
            reset,
            before_replay,
            after_replay,
            budget(&mut admin, SESSION)?
        ],
        [0, 1, 1, 2],
        "an older envelope cannot reset a newer turn",
    );
    Ok(())
}

#[test]
fn a_new_charge_renews_the_budget_prune_age() -> Result<()> {
    let hub = agy_hub()?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let store: Arc<dyn ReceiptPreparation> = Arc::new(HubReceiptPreparation::new(
        Arc::clone(&hub.pool),
        Arc::new(chrono::Utc::now),
    ));
    assert!(forces(&post_invocation(&hub, &store, 1, 7)?));
    assert_eq!(budget(&mut admin, SESSION)?, 1);
    let aged = admin.execute(
        "UPDATE hook_force_continue_budgets SET updated_at = updated_at - interval '25 hours'
         WHERE session_id = $1::text::uuid",
        &[&SESSION],
    )?;
    assert_eq!(aged, 1);
    assert!(forces(&post_invocation(&hub, &store, 2, 8)?));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let pruned = runtime.block_on(gobby_ingress::maintenance::prune_hook_receipts(
        &hub.pool,
        chrono::Utc::now(),
        10,
    ))?;
    assert_eq!(
        (pruned.budgets_deleted, budget(&mut admin, SESSION)?),
        (0, 2),
        "charging a fresh delivery renews the same budget row before pruning",
    );
    Ok(())
}

#[test]
fn an_empty_turn_start_keeps_its_delivery_receipt_and_resets_once() -> Result<()> {
    let hub = agy_hub()?;
    let store = receipt_store(&hub)?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    assert!(forces(&post_invocation(&hub, &store, 1, 7)?));
    assert_eq!(budget(&mut admin, SESSION)?, 1);

    let original = envelope(2);
    let start = agy(&hub, "PreInvocation", invocation_fields(0)).envelope(&original);
    let response = invoke_delivery(&hub, &store, &start, allow)?;
    let receipt = &response["_gobby_delivery_receipt"];
    assert_eq!(receipt["original_envelope_id"], original);
    let receipt_id = receipt["receipt_id"]
        .as_str()
        .context("turn start receipt")?;
    let after_start = budget(&mut admin, SESSION)?;

    let rows = admin.query(
        "SELECT receipt_id::text FROM hook_receipt_effects
         WHERE session_id = $1::text::uuid AND original_envelope_id = $2",
        &[&SESSION, &original],
    )?;
    assert_eq!(rows.len(), 1, "only the ordinary receipt proves the start");
    assert_eq!(rows[0].get::<_, String>(0), receipt_id);
    // Same delivery predicates as Python's prepare_hook_receipt lookup.
    let current = admin
        .query_one(
            "SELECT receipt_id::text FROM hook_receipt_effects
             WHERE current_envelope_id = $1 AND state IN ('prepared', 'acknowledged')
             ORDER BY created_at ASC LIMIT 1",
            &[&original],
        )?
        .get::<_, String>(0);
    assert_eq!(current, receipt_id);

    assert!(forces(&post_invocation(&hub, &store, 3, 7)?));
    let after_charge = budget(&mut admin, SESSION)?;
    let repeated = invoke_delivery(&hub, &store, &start, allow)?;
    assert_eq!(repeated["_gobby_delivery_receipt"], *receipt);
    assert_eq!(
        (after_start, after_charge, budget(&mut admin, SESSION)?),
        (0, 1, 1),
        "the original start resets the budget exactly once",
    );
    Ok(())
}

#[test]
fn a_new_turn_in_another_session_leaves_the_existing_budget() -> Result<()> {
    const OTHER: &str = "33333333-4444-4555-8666-777777777777";
    const OTHER_EXTERNAL: &str = "agy-redelivery-other-conversation";
    let hub = agy_hub()?;
    hub.session(OTHER, OTHER_EXTERNAL, HUB, "agy", PROJECT)?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let store = receipt_store(&hub)?;
    assert!(forces(&post_invocation(&hub, &store, 1, 7)?));
    let mut fields = invocation_fields(0);
    fields["conversationId"] = json!(OTHER_EXTERNAL);
    let other = agy(&hub, "PreInvocation", fields)
        .header(OTHER)
        .envelope(&envelope(2));
    let (answer, passes, _) = run_passes(&hub, &other, (allow, allow), Some(Arc::clone(&store)))?;
    answer.map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let other_session = uuid(OTHER)?;
    assert!(
        passes
            .iter()
            .any(|pass| pass.session_id == Some(other_session))
    );
    assert_eq!(budget(&mut admin, SESSION)?, 1);
    assert!(forces(&post_invocation(&hub, &store, 3, 7)?));
    assert_eq!(budget(&mut admin, SESSION)?, 2);
    Ok(())
}

#[test]
fn a_lost_receipt_lease_cannot_charge_or_carry_a_continuation() -> Result<()> {
    let hub = agy_hub()?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let deployment = "agy-redelivery-receipt-fixture";
    admin.execute(
        "INSERT INTO deployment_runtime
         (deployment_token, fencing_epoch, grant_signing_secret) VALUES ($1, 1, 'fixture')",
        &[&deployment],
    )?;
    hub.pool.rebind_fence(WriteFence::new(deployment, 1));
    let store = receipt_store(&hub)?;
    assert!(forces(&post_invocation(&hub, &store, 1, 7)?));
    assert_eq!(budget(&mut admin, SESSION)?, 1);
    assert_receipt_unchanged(&mut admin, 1)?;
    age_receipt(&mut admin, 1)?;
    assert_eq!(
        admin.execute(
            "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
            &[&deployment],
        )?,
        1,
    );

    assert_continuation_unavailable(&hub, &store, 2)?;
    assert_eq!(budget(&mut admin, SESSION)?, 1);
    assert_receipt_unchanged(&mut admin, 1)?;
    Ok(())
}

#[test]
fn a_revoked_receipt_lease_can_neither_reset_nor_charge() -> Result<()> {
    let hub = agy_hub()?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let deployment = "agy-revoked-receipt-fixture";
    admin.execute(
        "INSERT INTO deployment_runtime
         (deployment_token, fencing_epoch, grant_signing_secret) VALUES ($1, 1, 'fixture')",
        &[&deployment],
    )?;
    hub.pool.rebind_fence(WriteFence::new(deployment, 1));
    let store = receipt_store(&hub)?;
    assert!(forces(&post_invocation(&hub, &store, 1, 7)?));
    assert_eq!(budget(&mut admin, SESSION)?, 1);
    assert_receipt_unchanged(&mut admin, 1)?;
    hub.pool.revoke_fence();

    let start = agy(&hub, "PreInvocation", invocation_fields(0)).envelope(&envelope(2));
    let (reset, _, _) = run_passes(&hub, &start, (allow, allow), Some(Arc::clone(&store)))?;
    match reset {
        Err(AdapterExecutionError::Unavailable { .. }) => {}
        Ok((response, _)) => assert!(response.get("_gobby_delivery_receipt").is_none()),
        Err(error) => {
            anyhow::bail!("unexpected turn-start result under a revoked lease: {error:?}")
        }
    }
    assert_continuation_unavailable(&hub, &store, 3)?;
    assert_eq!(budget(&mut admin, SESSION)?, 1);
    assert_receipt_unchanged(&mut admin, 1)?;
    Ok(())
}
