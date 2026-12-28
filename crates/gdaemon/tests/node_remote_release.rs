//! The operator's release of a run whose machine is gone (#27386), on the fixture of the
//! prompt-delivery failures.

use gobby_core::admission::Confinement;
use gobby_daemon::nodes::prompt_delivery_failure::replay_held_prompt_failure;
use gobby_daemon::nodes::remote_release::{self, ReleaseServices};

use super::exact_stop::{EFFECT_BOUND, expect_exact_frame, stop_reply};
use super::*;

const ISSUE: &str = "SELECT credential_generation FROM gobby_agent_auth.issue_principal(
    $1, 'agent_run', $2, $1, $3, clock_timestamp() + interval '10 minutes', 'fixture-password')";

fn operator() -> Caller {
    Caller::Browser {
        user_id: OWNER.to_string(),
    }
}

fn release_body() -> Value {
    json!({
        "run_id": RUN,
        "machine_id": NODE,
        "terminal_id": TERM,
        "attempt_generation": 1,
        "expected_host_epoch": EPOCH,
        "reason": "the machine was wiped",
    })
}

fn marker() -> Value {
    json!({
        "run_id": RUN,
        "machine_id": NODE,
        "terminal_id": TERM,
        "attempt_generation": 1,
        "expected_host_epoch": EPOCH,
        "workspace_held": true,
        "terminal_stop_pending": true,
    })
}

/// Give the run the hold that an absent but started run gets.
async fn hold(fixture: &Fixture, status: &str, marker: &Value) -> Result<()> {
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE agent_runs SET status = $2,
                 resume_metadata_json = jsonb_build_object('fixture', true, 'remote_stop', $3::jsonb)
             WHERE id = $1",
            &[&RUN, &status, marker],
        )
        .await?;
    Ok(())
}

async fn release(fixture: &Fixture, hub: &HubNodes, caller: Caller, body: &Value) -> Response {
    let request = Request::post("/api/nodes/runs/release")
        .extension(Admission::Admitted(caller))
        .body(Body::from(body.to_string()))
        .unwrap();
    let services = ReleaseServices {
        pool: &fixture.pool,
        nodes: hub,
        sessions: Arc::new(|_| {}),
    };
    remote_release::serve(request, &HUB.to_string(), Some(&services)).await
}

/// The whole run row and terminal row.
async fn rows(fixture: &Fixture) -> Result<(Value, Value)> {
    let row = fixture
        .pool
        .get()
        .await?
        .query_one(
            "SELECT to_jsonb(run), to_jsonb(terminal) FROM agent_runs run
             JOIN terminals terminal ON terminal.id = $2 WHERE run.id = $1",
            &[&RUN, &TERM],
        )
        .await?;
    Ok((row.get(0), row.get(1)))
}

async fn body_of(response: Response) -> Result<(StatusCode, Value)> {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await?;
    Ok((status, serde_json::from_slice(&bytes)?))
}

async fn refuses(fixture: &Fixture, hub: &HubNodes, body: &Value, code: &str) -> Result<Value> {
    let before = rows(fixture).await?;
    let (status, answer) = body_of(release(fixture, hub, operator(), body).await).await?;
    assert_eq!(status, StatusCode::CONFLICT, "{code}: {answer}");
    assert_eq!(answer["detail"], code);
    assert_eq!(rows(fixture).await?, before, "{code} changes nothing");
    Ok(answer)
}

/// Store a binding of the run whose role does not exist. `mark` is the SQL of its revocation
/// times.
async fn store_binding(fixture: &Fixture, execution: Uuid, mark: &str) -> Result<()> {
    let mut client = fixture.pool.get().await?;
    let seed = client.transaction().await?;
    seed.batch_execute("SET LOCAL ROLE gobby_agent_issuer")
        .await?;
    seed.execute(
        &format!(
            "INSERT INTO gobby_agent_auth.principal_bindings (
                 role_name, owner_kind, managed_execution_id, agent_run_id, session_id,
                 project_id, issuing_machine_id, expires_at, credential_generation,
                 revocation_requested_at, revoked_at
             ) VALUES ('fixture_' || replace($1::uuid::text, '-', ''), 'agent_run', $1, $2, $3,
                 $4, $5, clock_timestamp() + interval '10 minutes', 1, {mark})"
        ),
        &[&execution, &RUN, &CHILD, &PROJECT, &NODE],
    )
    .await?;
    seed.commit().await?;
    Ok(())
}

/// Wait until `count` other connections of this database wait for a lock. The pool's runtime role
/// may read `pg_blocking_pids`, but not another connection's `wait_event_type`.
async fn lock_waiters(tx: &tokio_postgres::Transaction<'_>, count: i64) -> Result<()> {
    tokio::time::timeout(EFFECT_BOUND, async {
        loop {
            tx.execute("SELECT pg_stat_clear_snapshot()", &[]).await?;
            let waiting: i64 = tx
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity
                     WHERE datname = current_database()
                       AND cardinality(pg_blocking_pids(pid)) > 0",
                    &[],
                )
                .await?
                .get(0);
            if waiting >= count {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?
}

#[tokio::test]
async fn only_the_operator_releases_a_run() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    hold(&fixture, "error", &marker()).await?;
    let hub = fixture.hub();
    let before = rows(&fixture).await?;
    let node_key = Caller::ApiKey {
        user_id: OWNER.to_string(),
        machine_id: NODE.to_string(),
        key_id: "node".into(),
    };
    let confined = Caller::BrowserConfined(Confinement {
        user_id: OWNER.to_string(),
        project_id: PROJECT.to_string(),
        session_id: None,
        run_id: None,
        expires_at: i64::MAX,
    });
    for caller in [
        node_key,
        confined,
        Caller::Internal {
            family: "fixture",
            on_behalf: Some(Box::new(operator())),
        },
    ] {
        let answer = release(&fixture, &hub, caller, &release_body()).await;
        assert_eq!(answer.status(), StatusCode::FORBIDDEN);
    }
    assert_eq!(rows(&fixture).await?, before);

    let hub_key = Caller::ApiKey {
        user_id: OWNER.to_string(),
        machine_id: HUB.to_string(),
        key_id: "hub".into(),
    };
    let (status, answer) = body_of(release(&fixture, &hub, hub_key, &release_body()).await).await?;
    assert_eq!(
        (status, answer),
        (StatusCode::OK, json!({"released": true}))
    );
    Ok(())
}

#[tokio::test]
async fn a_release_must_match_the_whole_hold() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    let hub = fixture.hub();
    refuses(&fixture, &hub, &release_body(), "remote_run_not_held").await?;

    hold(&fixture, "error", &marker()).await?;
    for (field, value) in [
        ("machine_id", json!(HUB)),
        ("terminal_id", json!(UNKNOWN_RUN)),
        ("attempt_generation", json!(2)),
        ("expected_host_epoch", json!("another-host")),
        ("expected_host_epoch", Value::Null),
    ] {
        let mut body = release_body();
        body[field] = value;
        refuses(&fixture, &hub, &body, "remote_stop_mismatch").await?;
    }
    let mut blank = release_body();
    blank["reason"] = json!("  ");
    let answer = release(&fixture, &hub, operator(), &blank).await;
    assert_eq!(answer.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let mut unreadable = marker();
    unreadable["attempt_generation"] = json!("1");
    hold(&fixture, "error", &unreadable).await?;
    refuses(&fixture, &hub, &release_body(), "remote_stop_unreadable").await?;
    Ok(())
}

#[tokio::test]
async fn a_release_waits_for_every_credential_to_be_revoked() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    hold(&fixture, "running", &marker()).await?;
    let hub = fixture.hub();
    let [requested, live, revoked] = [(); 3].map(|()| Uuid::new_v4());
    store_binding(&fixture, requested, "clock_timestamp(), NULL").await?;
    store_binding(&fixture, live, "NULL, NULL").await?;
    store_binding(&fixture, revoked, "clock_timestamp(), clock_timestamp()").await?;

    let answer = refuses(&fixture, &hub, &release_body(), "credentials_not_revoked").await?;
    let mut named: Vec<Uuid> = serde_json::from_value(answer["executions"].clone())?;
    named.sort_unstable();
    let mut expected = vec![requested, live];
    expected.sort_unstable();
    assert_eq!(named, expected, "the operator learns which to revoke");

    // The operator's `force-revoke-run`, once per named execution.
    for execution in named {
        fixture
            .pool
            .get()
            .await?
            .execute(
                "SELECT gobby_agent_auth.force_revoke_principal($1)",
                &[&execution],
            )
            .await?;
    }
    let answer = release(&fixture, &hub, operator(), &release_body()).await;
    assert_eq!(answer.status(), StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn a_connected_machine_is_never_released() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    hold(&fixture, "running", &marker()).await?;
    let hub = fixture.hub();
    let (connection, _close, _commands) = hub.registry.register(NODE);

    // The machine comes back while the release waits for the run row.
    let before = rows(&fixture).await?;
    let mut client = fixture.pool.get().await?;
    let gate = client.transaction().await?;
    gate.execute("SELECT 1 FROM agent_runs WHERE id = $1 FOR UPDATE", &[&RUN])
        .await?;
    let body = release_body();
    let (answer, waited) = tokio::join!(release(&fixture, &hub, operator(), &body), async {
        let waited = lock_waiters(&gate, 1).await;
        assert!(hub.registry.mark_live(NODE, connection));
        gate.rollback().await?;
        waited
    });
    waited?;
    drop(client);
    let (status, answer) = body_of(answer).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(answer["detail"], "remote_machine_connected");
    assert_eq!(rows(&fixture).await?, before);

    refuses(&fixture, &hub, &body, "remote_machine_connected").await?;
    Ok(())
}

#[tokio::test]
async fn an_issue_that_commits_first_stops_the_release() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    hold(&fixture, "running", &marker()).await?;
    let hub = fixture.hub();
    let mut client = fixture.pool.get().await?;
    let issue = client.transaction().await?;
    issue.query_one(ISSUE, &[&RUN, &CHILD, &NODE]).await?;
    let body = release_body();
    let (answer, waited) = tokio::join!(release(&fixture, &hub, operator(), &body), async {
        let waited = lock_waiters(&issue, 1).await;
        issue.commit().await?;
        waited
    });
    waited?;
    let (status, answer) = body_of(answer).await?;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["detail"], "credentials_not_revoked");
    assert_eq!(answer["executions"], json!([RUN]));
    Ok(())
}

#[tokio::test]
async fn a_release_that_commits_first_stops_the_issue() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    hold(&fixture, "running", &marker()).await?;
    let hub = fixture.hub();
    let mut client = fixture.pool.get().await?;
    let gate = client.transaction().await?;
    gate.execute("SELECT 1 FROM terminals WHERE id = $1 FOR UPDATE", &[&TERM])
        .await?;
    let body = release_body();
    let issuer = fixture.pool.get().await?;
    let (answer, issued, waited) = tokio::join!(
        release(&fixture, &hub, operator(), &body),
        async {
            // The release holds the execution lock by the time it waits for the terminal.
            lock_waiters(&gate, 1).await?;
            anyhow::Ok(issuer.query_one(ISSUE, &[&RUN, &CHILD, &NODE]).await)
        },
        async {
            let waited = lock_waiters(&gate, 2).await;
            gate.batch_execute("ROLLBACK").await?;
            waited
        }
    );
    waited?;
    assert_eq!(answer.status(), StatusCode::OK);
    let refused = issued?.expect_err("a released run gets no credential");
    assert_eq!(refused.code().map(|code| code.code()), Some("42501"));
    let bindings: i64 = issuer
        .query_one(
            "SELECT count(*) FROM gobby_agent_auth.principal_bindings WHERE agent_run_id = $1",
            &[&RUN],
        )
        .await?
        .get(0);
    assert_eq!(bindings, 0);
    Ok(())
}

#[tokio::test]
async fn a_release_records_the_operator_and_keeps_the_exact_stop() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    hold(&fixture, "running", &marker()).await?;
    let hub = fixture.hub();
    let (_, terminal) = rows(&fixture).await?;
    let answer = release(&fixture, &hub, operator(), &release_body()).await;
    assert_eq!(answer.status(), StatusCode::OK);

    let (run, terminal_after) = rows(&fixture).await?;
    assert_eq!(run["status"], "error", "a held active run fails with it");
    let error = run["error"].as_str().unwrap_or_default();
    assert!(error.contains("released by the operator"), "{error}");
    assert_eq!(terminal_after, terminal, "nothing proves the stop");
    let metadata = &run["resume_metadata_json"];
    assert_eq!(metadata["fixture"], true);
    let kept = &metadata["remote_stop"];
    for field in [
        "run_id",
        "machine_id",
        "terminal_id",
        "attempt_generation",
        "expected_host_epoch",
    ] {
        assert_eq!(kept[field], marker()[field], "{field}");
    }
    assert_eq!(kept["workspace_held"], false);
    assert_eq!(kept["terminal_stop_pending"], true);
    assert_eq!(kept["released"]["by"], OWNER.to_string());
    assert_eq!(kept["released"]["reason"], "the machine was wiped");
    assert!(kept["released"]["at"].is_string());

    refuses(&fixture, &hub, &release_body(), "remote_run_not_held").await?;
    Ok(())
}

#[tokio::test]
async fn a_returning_machine_gets_the_kept_stop_and_changes_no_status() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    hold(&fixture, "running", &marker()).await?;
    let hub = fixture.hub();
    let answer = release(&fixture, &hub, operator(), &release_body()).await;
    assert_eq!(answer.status(), StatusCode::OK);
    let (released, _) = rows(&fixture).await?;

    let (connection, _close, mut commands) = hub.registry.register(NODE);
    assert!(hub.registry.mark_live(NODE, connection));
    let services = PromptFailureServices {
        nodes: Some(&hub),
        ..fixture.services()
    };
    tokio::time::timeout(EFFECT_BOUND, async {
        let (replayed, ()) = tokio::join!(replay_held_prompt_failure(&services, RUN), async {
            let frame = expect_exact_frame(commands.recv().await);
            commands.resolve(stop_reply(frame.request_id, EPOCH));
        });
        replayed
    })
    .await??;

    expect_response(
        submit(failure(RUN), Some(&services)).await,
        StatusCode::OK,
        json!({ "failed": false }),
    )
    .await?;
    let (after, _) = rows(&fixture).await?;
    assert_eq!(
        after["resume_metadata_json"]["remote_stop"]["terminal_stop_pending"],
        false
    );
    for field in ["status", "error", "completed_at"] {
        assert_eq!(after[field], released[field], "a late report keeps {field}");
    }
    Ok(())
}
