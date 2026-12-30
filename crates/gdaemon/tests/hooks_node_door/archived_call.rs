use gobby_core::write_fence::WriteFence;
use gobby_workflows::engine::observers::task_bindings::{AdmittedSession, BindingStart, start};
use gobby_workflows::event::{HookEvent, HookEventType, HookLifecycle, SessionSource};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::runtime::Runtime;

use super::*;

const DEPLOYMENT: &str = "node-archived-call";
const CALL: &str = "archived-read";
const OTHER_CALL: &str = "other-read";
const ENVELOPE: &str = "n-1767225600000-node-archived-call";

#[test]
fn node_archive_closes_only_its_matching_call_once() -> Result<()> {
    with_archive_door(|fixture, runtime, door| {
        let before = variables(fixture, SESSION_A)?;
        let peer_before = variables(fixture, SESSION_B)?;
        assert_pending(&before, CALL);
        assert_pending(&before, OTHER_CALL);
        assert_pending(&peer_before, CALL);

        send(runtime, door, NODE_B, SESSION_B, "ext-node-door-b");
        assert_eq!(variables(fixture, SESSION_B)?, peer_before);
        assert_eq!(variables(fixture, SESSION_A)?, before);

        let archived = send(runtime, door, NODE_A, SESSION_A, "ext-node-door-a");
        assert_eq!(archived["status"], 200);
        assert_eq!(archived["body"]["disposition"], "archived");
        let closed = variables(fixture, SESSION_A)?;
        assert_only_closed(&before, &closed);

        let repeated = send(runtime, door, NODE_A, SESSION_A, "ext-node-door-a");
        assert_eq!(repeated, archived);
        assert_eq!(variables(fixture, SESSION_A)?, closed);
        assert_eq!(variables(fixture, SESSION_B)?, peer_before);
        assert_no_receipt(fixture)?;
        Ok(())
    })
}

#[test]
fn node_archive_retains_the_call_when_the_store_refuses_then_closes_on_retry() -> Result<()> {
    with_archive_door(|fixture, runtime, door| {
        let before = variables(fixture, SESSION_A)?;
        assert_pending(&before, CALL);
        fixture.client.batch_execute(
            "CREATE FUNCTION refuse_archive_test_write() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN RAISE EXCEPTION 'test archive write refused'; END; $$;
             CREATE TRIGGER refuse_archive_test_write BEFORE UPDATE ON session_variables
             FOR EACH ROW EXECUTE FUNCTION refuse_archive_test_write();",
        )?;
        let retained = send(runtime, door, NODE_A, SESSION_A, "ext-node-door-a");
        fixture.client.batch_execute(
            "DROP TRIGGER refuse_archive_test_write ON session_variables;
             DROP FUNCTION refuse_archive_test_write();",
        )?;
        assert_eq!(retained["status"], 200);
        assert_eq!(retained["body"]["disposition"], "retain");
        assert_eq!(variables(fixture, SESSION_A)?, before);
        assert_no_receipt(fixture)?;

        let archived = send(runtime, door, NODE_A, SESSION_A, "ext-node-door-a");
        assert_eq!(archived["status"], 200);
        assert_eq!(archived["body"]["disposition"], "archived");
        assert_only_closed(&before, &variables(fixture, SESSION_A)?);
        assert_no_receipt(fixture)?;
        Ok(())
    })
}

fn with_archive_door(
    test: impl FnOnce(&mut Fixture, &Runtime, &FrontDoor) -> Result<()>,
) -> Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.client.execute(
        "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ($1, 1, 'fixture')",
        &[&DEPLOYMENT],
    )?;
    fixture.pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));

    // The archive route reads the newer turn before attempting the call write.
    fixture.client.execute(
        "INSERT INTO attention_states (entry_id, session_id, attention_id, payload)
         SELECT 'session:' || id, id, 'session:' || id,
                '{\"turn_lifecycle\": {\"started_at\": \"2026-01-01T01:00:00Z\"}}'::jsonb
         FROM sessions WHERE id IN ($1::text::uuid, $2::text::uuid)",
        &[&SESSION_A, &SESSION_B],
    )?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        record_call(&fixture.pool, NODE_A, SESSION_A, "ext-node-door-a", CALL).await?;
        record_call(
            &fixture.pool,
            NODE_A,
            SESSION_A,
            "ext-node-door-a",
            OTHER_CALL,
        )
        .await?;
        record_call(&fixture.pool, NODE_B, SESSION_B, "ext-node-door-b", CALL).await
    })?;
    let home = Home::new(Some(HUB));
    let (door, _hooks, _context) = runtime.block_on(composed_door(
        &home.path,
        keyed(NODE_A),
        Arc::clone(&fixture.pool),
    ));
    test(&mut fixture, &runtime, &door)
}

async fn record_call(
    pool: &Pool,
    machine: &str,
    session: &str,
    external_id: &str,
    call: &str,
) -> Result<()> {
    let event = HookEvent {
        event_type: HookEventType::BeforeTool,
        source: SessionSource::Claude,
        session_id: session.to_owned(),
        timestamp: OffsetDateTime::parse("2025-12-31T23:59:00Z", &Rfc3339)?,
        data: serde_json::Map::from_iter([("tool_name".to_owned(), json!("Read"))]),
        machine_id: Some(machine.to_owned()),
        cwd: None,
        user_id: None,
        project_id: Some(PROJECT.to_owned()),
        task_id: None,
        workflow_id: None,
        metadata: Default::default(),
        lifecycle: HookLifecycle {
            request_id: Some(call.to_owned()),
            ..Default::default()
        },
    };
    let admitted = AdmittedSession {
        session_id: session.parse()?,
        execution_machine_id: machine.parse()?,
        project_id: PROJECT.parse()?,
        source: "claude",
        external_id,
    };
    assert_eq!(start(pool, admitted, &event).await?, BindingStart::Accepted);
    Ok(())
}

fn send(
    runtime: &Runtime,
    door: &FrontDoor,
    machine: &str,
    session: &str,
    external: &str,
) -> Value {
    let body = json!({
        "v": 1,
        "envelope_id": ENVELOPE,
        "envelope": {
            "schema_version": 1,
            "enqueued_at": "2026-01-01T00:00:00Z",
            "response_capability": "hook-response.v1",
            "source": "claude",
            "hook_type": "PostToolUse",
            "input_data": {
                "machine_id": machine,
                "session_id": external,
                "hook_event_name": "PostToolUse",
                "tool_name": "Read",
                "tool_use_id": CALL,
                "tool_input": {},
                "tool_response": {},
            },
            "headers": {"X-Gobby-Session-Id": session},
        },
        "age_seconds": 3600.0,
        "processed": false,
        "live": false,
    });
    let key = bearer();
    let request = post(
        REPLAY,
        body.to_string().as_bytes(),
        &[("authorization", &key)],
    );
    runtime.block_on(async { observe(door.handle(request, peer(), false).await).await })
}

fn variables(fixture: &mut Fixture, session: &str) -> Result<Value> {
    let row = fixture.client.query_one(
        "SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid",
        &[&session],
    )?;
    Ok(serde_json::from_str(row.get::<_, &str>(0))?)
}

fn assert_pending(variables: &Value, call: &str) {
    let key = format!("claude:{call}");
    assert_eq!(variables["task_tool_bindings"][key]["pending"], true);
}

fn assert_only_closed(before: &Value, after: &Value) {
    let key = format!("claude:{CALL}");
    assert_eq!(after["task_tool_bindings"][&key]["pending"], false);
    let mut expected = before.clone();
    let call = &mut expected["task_tool_bindings"][key];
    call["aliases"] = json!([]);
    call["pending"] = json!(false);
    call["background"] = json!(false);
    assert_eq!(
        after, &expected,
        "archive settlement changes only the matched call"
    );
}

fn assert_no_receipt(fixture: &mut Fixture) -> Result<()> {
    let row = fixture.client.query_one(
        "SELECT count(*) FROM hook_receipt_effects WHERE original_envelope_id = $1",
        &[&ENVELOPE],
    )?;
    assert_eq!(row.get::<_, i64>(0), 0);
    Ok(())
}
