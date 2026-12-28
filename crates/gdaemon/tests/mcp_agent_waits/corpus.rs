use super::*;

const AGENT_CASES: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/agents_completion/cases/wait_for_agent.json"
));
const OUTPUT_CASES: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/agents_launch/cases/wait_for_output.json"
));
const CHILD: &str = "72000000-0000-4000-8000-000000000041";
const OTHER_CHILD: &str = "72000000-0000-4000-8000-000000000042";
const STAMP: &str = "2099-01-01T00:00:00+00:00";

fn expected(case: &Value) -> Value {
    serde_json::from_str(
        &case["expect"]["result"]
            .to_string()
            .replace("@parent@", SESSION)
            .replace("@run@", ACTIVE)
            .replace("@missing-run@", MISSING)
            .replace("@other-run@", FINISHED)
            .replace("@session:child@", CHILD)
            .replace("@session:other-child@", OTHER_CHILD)
            .replace("2026-11-23T12:00:00+00:00", STAMP),
    )
    .expect("bind exact recorded response to fixture rows")
}

#[test]
fn native_agent_subscription_replays_recorded_results() -> anyhow::Result<()> {
    let corpus: Value = serde_json::from_str(AGENT_CASES)?;
    let cases = corpus["cases"].as_array().expect("recorded cases");
    let mut replayed = 0;
    for case in cases {
        let id = case["id"].as_str().expect("case id");
        let input = &case["input"];
        fixture(async |pool, registry, database| {
            prepare(&pool, database, input).await;
            let reference = if input["run_ref"] == "missing" {
                MISSING
            } else {
                ACTIVE
            };
            let dispatch = match input.get("caller") {
                Some(Value::Null) => None,
                Some(value) if value == "child" => Some(CHILD),
                _ => Some(SESSION),
            };
            let count = input["calls"].as_u64().unwrap_or(1);
            let expected = expected(case);
            for _ in 0..count {
                let response = if input["settle_during_subscription"] == true {
                    settle_during_wait(&pool, &registry, None, Some(STAMP)).await
                } else {
                    call_in(
                        &registry,
                        dispatch,
                        "wait_for_agent",
                        json!({"run_id": reference}),
                        dispatch.map(|session| caller(session, PROJECT)),
                    )
                    .await
                };
                assert_eq!(response, expected, "{id}");
            }
            // A failed backend read cannot write a subscriber despite its schema outage.
            let subscriptions = subscriptions(&pool).await;
            if expected["notification_registered"] == true {
                assert_eq!(
                    subscriptions,
                    [(
                        expected["run_id"].as_str().expect("run id").to_owned(),
                        SESSION.to_owned()
                    )],
                    "{id}"
                );
            } else {
                assert!(subscriptions.is_empty(), "{id}");
            }
        })?;
        replayed += 1;
    }
    assert_eq!(replayed, 12);
    Ok(())
}

async fn prepare(pool: &Pool, database: &RunDatabase, input: &Value) {
    let client = pool.get().await.expect("corpus connection");
    client
        .batch_execute(&format!(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
             VALUES ('{CHILD}', 'agent-waits-child', '{MACHINE}', 'claude', '{PROJECT}', 41, 'active'),
                    ('{OTHER_CHILD}', 'agent-waits-other-child', '{MACHINE}', 'claude', '{PROJECT}', 42, 'active');
             UPDATE agent_runs SET started_at = '{STAMP}', updated_at = '{STAMP}'
             WHERE id IN ('{ACTIVE}', '{FINISHED}');"
        ))
        .await
        .expect("bind synthetic timeline");
    if input["run"]["status"] == "success" {
        client
            .execute(
                "UPDATE agent_runs SET status = 'success', completed_at = $1::text::timestamptz
                 WHERE id = $2::text::uuid",
                &[&STAMP, &ACTIVE],
            )
            .await
            .expect("fixture already completed");
    }
    if input["run"]["terminal"] == true {
        bind_terminal(&client).await;
    }
    if input["caller"] == "child" {
        client
            .execute(
                "UPDATE agent_runs SET provider = 'droid', child_session_id = $1::text::uuid
                 WHERE id = $2::text::uuid",
                &[&CHILD, &ACTIVE],
            )
            .await
            .expect("fixture headless caller");
    }
    if let Some(parked) = input["parked"].as_array() {
        let metadata = if parked.len() > 1 {
            json!({
                "daemon_stop_resume_consumed_by_run_id": FINISHED,
                "daemon_stop_resume_consumed_at": STAMP,
            })
        } else {
            json!({})
        };
        client
            .execute(
                "UPDATE agent_runs SET status = 'cancelled', terminal_reason = 'daemon_stop',
                 child_session_id = $1::text::uuid, completed_at = $2::text::timestamptz,
                 resume_metadata_json = $3 WHERE id = $4::text::uuid",
                &[&CHILD, &STAMP, &metadata, &ACTIVE],
            )
            .await
            .expect("fixture original parked run");
        if parked.len() > 1 {
            client
                .execute(
                    "UPDATE agent_runs SET status = 'running', child_session_id = $1::text::uuid,
                     completed_at = NULL WHERE id = $2::text::uuid",
                    &[&OTHER_CHILD, &FINISHED],
                )
                .await
                .expect("fixture active successor");
        }
    }
    let refuse_write = input["subscription_write"] == "fails";
    let unavailable = input["registry"] == false;
    if !refuse_write && !unavailable {
        return;
    }
    // The pooled runtime role can seed rows. Fault injection needs the isolated
    // database owner because it changes the disposable schema.
    let (owner, connection) = tokio_postgres::connect(database.url(), tokio_postgres::NoTls)
        .await
        .expect("isolated schema owner connection");
    let driver = tokio::spawn(connection);
    if refuse_write {
        owner
            .batch_execute(&format!(
                "ALTER TABLE completion_subscribers ADD CONSTRAINT corpus_refuses_subscription
                 CHECK (session_id <> '{SESSION}');"
            ))
            .await
            .expect("fixture subscription write refusal");
    }
    if unavailable {
        owner
            .batch_execute("ALTER TABLE agent_runs RENAME TO unavailable_run_rows")
            .await
            .expect("fixture unavailable agent completion backend");
    }
    drop(owner);
    driver
        .await
        .expect("schema owner driver")
        .expect("schema owner connection closed");
}

async fn bind_terminal(client: &tokio_postgres::Client) {
    client
        .batch_execute(&format!(
            "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                 project_id, agent_run_id, locator, locator_key, host_epoch)
             VALUES ('{TERMINAL}', 'native', 'gobby', 'live', 'agent-wait-corpus', '{MACHINE}',
                 '{PROJECT}', '{ACTIVE}', '{{\"host_terminal_id\": \"agent-wait-slot\"}}'::jsonb,
                 'native:agent-wait-epoch:agent-wait-slot', 'agent-wait-epoch');
             UPDATE agent_runs SET terminal_id = '{TERMINAL}' WHERE id = '{ACTIVE}';"
        ))
        .await
        .expect("fixture has live output");
}

#[test]
fn native_output_refusals_replay_through_the_registry() -> anyhow::Result<()> {
    let corpus: Value = serde_json::from_str(OUTPUT_CASES)?;
    let mut replayed = 0;
    for case in corpus["cases"].as_array().expect("recorded output cases") {
        let id = case["id"].as_str().expect("recorded case id");
        if !matches!(
            id,
            "wait-output-invalid-run"
                | "wait-output-no-terminal"
                | "wait-output-runtime-unavailable"
                | "wait-output-invalid-pattern"
        ) {
            continue;
        }
        fixture(async |pool, registry, _| {
            if matches!(
                id,
                "wait-output-runtime-unavailable" | "wait-output-invalid-pattern"
            ) {
                let client = pool.get().await.expect("terminal fixture connection");
                bind_terminal(&client).await;
            }
            let mut arguments = case["input"]["arguments"].clone();
            arguments["run_id"] = json!(if id == "wait-output-invalid-run" {
                MISSING
            } else {
                ACTIVE
            });
            let response = call(&registry, "wait_for_output", arguments).await;
            let mut expected = expected(case);
            if id == "wait-output-invalid-pattern" {
                assert_eq!(expected["error"], "invalid_pattern");
                expected["message"] = json!("invalid or unsupported regular expression");
            }
            assert_eq!(response, expected, "{id}");
            assert!(subscriptions(&pool).await.is_empty(), "{id}");
        })?;
        replayed += 1;
    }
    assert_eq!(replayed, 4);
    Ok(())
}
