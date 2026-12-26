use super::*;
use gobby_core::write_fence::WriteFence;

fn envelope(call: u32) -> String {
    format!("n-1767225600000-agy-redelivery-{call}")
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
    let (answer, _, _) = run_passes(hub, &delivery, (allow, reply), Some(Arc::clone(store)))?;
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

fn budget(admin: &mut postgres::Client, execution: i32) -> Result<Option<i32>> {
    Ok(admin
        .query_opt(
            "SELECT count FROM hook_force_continue_budgets
             WHERE session_id = $1::text::uuid AND execution_num = $2",
            &[&SESSION, &execution],
        )?
        .map(|row| row.get(0)))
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
        assert_eq!(budget(&mut admin, 7)?, Some(i32::try_from(call)?));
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
        "exhausted turn: call 11 receipt {}, call 12 receipt {}, budgets {:?}/{:?}",
        eleventh["_gobby_delivery_receipt"],
        twelfth["_gobby_delivery_receipt"],
        budget(&mut admin, 7)?,
        budget(&mut admin, 8)?,
    );
    Ok(())
}

#[test]
fn carried_receipt_charges_the_new_delivery_once() -> Result<()> {
    let hub = agy_hub()?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let store = receipt_store(&hub)?;
    let first = post_invocation(&hub, &store, 1, 7)?;
    assert!(forces(&first));
    assert_eq!(budget(&mut admin, 7)?, Some(1));

    age_receipt(&mut admin, 1)?;
    let second = post_invocation(&hub, &store, 2, 7)?;
    let charged = budget(&mut admin, 7)?;
    let repeated = post_invocation(&hub, &store, 2, 7)?;
    assert!(forces(&second));
    let receipt = &second["_gobby_delivery_receipt"];
    assert_eq!(receipt["original_envelope_id"], envelope(1));
    assert_eq!(receipt["delivery_generation"], 2);
    assert_eq!(&repeated["_gobby_delivery_receipt"], receipt);
    assert_eq!(
        [charged, budget(&mut admin, 7)?],
        [Some(2), Some(2)],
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
    age_receipt(&mut admin, 1)?;
    assert_eq!(
        admin.execute(
            "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
            &[&deployment],
        )?,
        1,
    );

    let blocked = post_invocation(&hub, &store, 2, 7)?;
    assert!(!forces(&blocked));
    assert!(blocked.get("_gobby_delivery_receipt").is_none());
    assert_eq!(budget(&mut admin, 7)?, Some(1));
    let row = admin.query_one(
        "SELECT current_envelope_id, delivery_generation, state
         FROM hook_receipt_effects WHERE original_envelope_id = $1",
        &[&envelope(1)],
    )?;
    assert_eq!(row.get::<_, String>(0), envelope(1));
    assert_eq!(row.get::<_, i32>(1), 1);
    assert_eq!(row.get::<_, String>(2), "prepared");
    Ok(())
}
