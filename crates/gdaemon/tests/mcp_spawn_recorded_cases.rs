//! Replays of the recorded `spawn_agent` calls: task admission, the project cap and resumes.
//! The recordings launch Claude; the stand-in here is a Codex seat, which needs no composer.

use super::*;

const AG1: &str = include_str!("../../../tests/contracts/agents_launch/cases/ag1_spawn.json");
const REMOTE: &str =
    include_str!("../../../tests/contracts/agents_launch/cases/remote_spawn_tool.json");
const RETYPED: &str = "synthetic-retyped-seat";

/// The recorded answer of case `id`, with its placeholders replaced by the fixture's ids.
fn recorded(recording: &str, id: &str) -> Result<Value> {
    let recording: Value = serde_json::from_str(recording)?;
    let case = recording["cases"]
        .as_array()
        .expect("recorded cases")
        .iter()
        .find(|case| case["id"] == id)
        .expect(id);
    let result = &case["expect"]["result"];
    let answer = result.get("spawn").unwrap_or(result).to_string();
    let answer = [
        ("@session:seat@", CALLER),
        ("@session:target@", CALLER),
        ("@task:work@", TASK),
        ("@task:main@", TASK),
    ]
    .iter()
    .fold(answer, |text, (name, value)| text.replace(name, value));
    Ok(serde_json::from_str(&answer)?)
}

/// Every recorded field is in `answer`; a recorded `@uuid:n@` stands for any id.
fn assert_recorded(answer: &Value, expected: &Value) {
    for (field, value) in expected.as_object().expect("a recorded answer") {
        if value.as_str().is_some_and(|id| id.starts_with("@uuid:")) {
            read_id(answer, field);
        } else {
            assert_eq!(&answer[field], value, "{field} in {answer}");
        }
    }
}

async fn set_task(pool: &Pool, closed: bool) -> Result<()> {
    let client = pool.get().await?;
    client
        .execute(
            "UPDATE tasks SET claimed_by_session_id = NULL,
                closed_at = CASE WHEN $2 THEN now() END,
                closed_reason = CASE WHEN $2 THEN 'done' END
             WHERE id = $1::text::uuid",
            &[&TASK, &closed],
        )
        .await?;
    // A trigger sets the bucket after the update, so its own RETURNING shows the old one.
    let row = client
        .query_one(
            "SELECT state_bucket FROM tasks WHERE id = $1::text::uuid",
            &[&TASK],
        )
        .await?;
    assert_eq!(
        row.get::<_, String>(0),
        if closed { "closed" } else { "open" }
    );
    Ok(())
}

/// The caller becomes an ended seat of `machine`, and its run ends with it.
async fn end_seat(pool: &Pool, machine: &str) -> Result<()> {
    let client = pool.get().await?;
    client
        .execute(
            "UPDATE agent_runs SET status = 'cancelled', completed_at = now(),
                machine_id = $2::text::uuid
             WHERE child_session_id = $1::text::uuid",
            &[&CALLER, &machine],
        )
        .await?;
    client
        .execute(
            "UPDATE sessions SET status = 'expired', machine_id = $2::text::uuid,
                workspace_path = c.root_path
             FROM project_checkouts c WHERE sessions.id = $1::text::uuid
               AND c.machine_id = $2::text::uuid AND c.project_id = sessions.project_id",
            &[&CALLER, &machine],
        )
        .await?;
    Ok(())
}

fn resume_arguments(reference: &str) -> Value {
    let mut args = spawn_arguments();
    args["resume_session_id"] = json!(reference);
    args
}

/// The one launch went to the node and carries the seat's own provider thread.
fn assert_node_resume(io: &FakeIo, agent: &str) {
    assert_eq!(io.hub.load(Ordering::SeqCst), 0);
    let payloads = io.payloads.lock().unwrap();
    let [payload] = payloads.as_slice() else {
        panic!("{} node launches", payloads.len());
    };
    let payload = serde_json::to_value(payload).expect("the payload serializes");
    assert_eq!(payload["agent_name"], agent);
    assert_eq!(payload["resume_session_id"], "spawn-caller");
    let launch = io.last_launch().expect("a launch");
    assert_eq!(launch.machine_id.to_string(), NODE);
    assert_eq!(launch.child_session_id.to_string(), CALLER);
}

#[test]
fn an_open_task_is_claimed_or_left_as_recorded() -> Result<()> {
    for (id, claim) in [("ag1-claim-task", true), ("ag1-unclaimed-task", false)] {
        fixture(FakeIo::default(), async |pool, registry, _| {
            set_task(pool, false).await?;
            let mut args = spawn_arguments();
            args["task_id"] = json!(TASK);
            args["claim"] = json!(claim);
            let answer = call(registry, PARENT, args).await?;
            assert_recorded(&answer, &recorded(AG1, id)?);
            wait_for_status(pool, read_id(&answer, "run_id"), "running").await?;
            let holder: Option<Uuid> = pool
                .get()
                .await?
                .query_one(
                    "SELECT claimed_by_session_id FROM tasks WHERE id = $1::text::uuid",
                    &[&TASK],
                )
                .await?
                .get(0);
            assert_eq!(
                holder,
                claim.then(|| read_id(&answer, "child_session_id")),
                "{id}"
            );
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn a_closed_task_is_refused_with_every_recorded_field() -> Result<()> {
    for (recording, id, machine) in [
        (AG1, "ag1-closed-task-refused", None),
        (REMOTE, "remote-closed-task-refused", Some(NODE)),
    ] {
        fixture(FakeIo::default(), async |pool, registry, io| {
            set_task(pool, true).await?;
            let before = launch_rows(pool).await?;
            let mut args = spawn_arguments();
            args["task_id"] = json!(TASK);
            if let Some(machine) = machine {
                args["machine"] = json!(machine);
            }
            assert_eq!(
                call(registry, PARENT, args).await?,
                recorded(recording, id)?,
                "{id}"
            );
            assert_eq!(launch_rows(pool).await?, before, "{id}");
            assert_eq!(io.dispatches(), 0, "{id}");
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn an_allowed_closed_task_launches_remotely_and_stays_unclaimed() -> Result<()> {
    fixture(FakeIo::default(), async |pool, registry, io| {
        set_task(pool, true).await?;
        let mut args = spawn_arguments();
        args["machine"] = json!(NODE);
        args["task_id"] = json!(TASK);
        args["allow_closed_task"] = json!(true);
        let answer = call(registry, PARENT, args).await?;
        assert_recorded(&answer, &recorded(REMOTE, "remote-closed-task-allowed")?);
        let row = pool
            .get()
            .await?
            .query_one(
                "SELECT t.claimed_by_session_id, r.task_id::text FROM tasks t
                 JOIN agent_runs r ON r.id = $2 WHERE t.id = $1::text::uuid",
                &[&TASK, &read_id(&answer, "run_id")],
            )
            .await?;
        assert_eq!(row.get::<_, Option<Uuid>>(0), None);
        assert_eq!(row.get::<_, Option<String>>(1).as_deref(), Some(TASK));
        assert_eq!(io.node.load(Ordering::SeqCst), 1);
        Ok(())
    })
}

#[test]
fn the_project_cap_refuses_the_second_remote_spawn() -> Result<()> {
    fixture(FakeIo::default(), async |pool, registry, io| {
        end_seat(pool, MACHINE).await?;
        pool.get()
            .await?
            .execute(
                "INSERT INTO config_store (key, value) VALUES ('max_active_agents', '1')
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                &[],
            )
            .await?;
        let mut args = spawn_arguments();
        args["machine"] = json!(NODE);
        let first = call(registry, PARENT, args.clone()).await?;
        let mut expected = recorded(REMOTE, "remote-project-cap-reached")?;
        let earlier = expected
            .as_object_mut()
            .expect("a recorded refusal")
            .remove("earlier")
            .expect("the first answer");
        assert_recorded(&first, &earlier[0]);

        // The recorded call names no caller, so none of the runs counts as its own.
        let error = expected["error"].as_str().expect("a refusal text");
        expected["error"] = json!(error.replace("0 of these", "1 of these"));
        let before = launch_rows(pool).await?;
        assert_eq!(call(registry, PARENT, args).await?, expected);
        assert_eq!(launch_rows(pool).await?, before);
        assert_eq!(io.dispatches(), 1);
        Ok(())
    })
}

#[test]
fn a_machine_at_its_agent_limit_refuses_before_any_row() -> Result<()> {
    fixture(FakeIo::default(), async |pool, registry, io| {
        end_seat(pool, MACHINE).await?;
        let mut args = spawn_arguments();
        args["machine"] = json!(NODE);
        let first = call(registry, PARENT, args.clone()).await?;
        // The run is over, so the project has room. Its terminal still occupies the machine.
        let run = read_id(&first, "run_id");
        pool.get()
            .await?
            .batch_execute(&format!(
                "UPDATE agent_runs SET status = 'cancelled', completed_at = now()
                 WHERE id = '{run}';
                 INSERT INTO config_store (key, value) VALUES ('max_active_agents', '1')
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value"
            ))
            .await?;

        let recording =
            include_str!("../../../tests/contracts/agents_launch/cases/remote_spawn.json");
        let mut expected = recorded(recording, "remote-machine-cap-reached")?;
        let error = expected["error"].as_str().expect("a refusal text");
        expected["error"] = json!(error.replace("@remote-machine@", NODE));
        let before = launch_rows(pool).await?;
        assert_eq!(call(registry, PARENT, args).await?, expected);
        assert_eq!(launch_rows(pool).await?, before);
        assert_eq!(io.dispatches(), 1);
        Ok(())
    })
}

#[test]
fn a_parent_at_the_depth_limit_is_refused_with_its_code_on_the_way_to_a_node() -> Result<()> {
    fixture(FakeIo::default(), async |pool, registry, io| {
        pool.get()
            .await?
            .batch_execute(&format!(
                "UPDATE sessions SET agent_depth = 5 WHERE id = '{CALLER}';
                 UPDATE agent_definitions SET definition_json = jsonb_set(
                     definition_json, '{{spawnable_agents}}', '[\"synthetic-open-recipient\"]'::jsonb
                 ) WHERE name = 'synthetic-open-recipient'"
            ))
            .await?;
        let recording =
            include_str!("../../../tests/contracts/agents_launch/cases/remote_spawn.json");
        let mut expected = recorded(recording, "remote-spawn-refused")?;
        // The recording's runner allows no depth at all; the native limit is five.
        let error = expected["error"]
            .as_str()
            .expect("a refusal text")
            .replace('0', "5");
        expected["error"] = json!(error);
        let before = launch_rows(pool).await?;
        let mut args = spawn_arguments();
        args["parent_session_id"] = json!(CALLER);
        assert_eq!(
            call(registry, PARENT, args.clone()).await?,
            json!({"success": false, "error": error})
        );
        args["machine"] = json!(NODE);
        assert_eq!(call(registry, PARENT, args).await?, expected);
        assert_eq!(launch_rows(pool).await?, before);
        assert_eq!(io.dispatches(), 0);
        Ok(())
    })
}

#[test]
fn a_disabled_sandbox_refuses_before_any_row() -> Result<()> {
    let settings = Map::from_iter([("agent_sandbox.enabled".into(), json!(false))]);
    let io = FakeIo {
        sandbox_settings: Some(Arc::new(settings)),
        ..FakeIo::default()
    };
    fixture(io, async |pool, registry, io| {
        let recording =
            include_str!("../../../tests/contracts/agents_launch/cases/remote_spawn.json");
        let expected = recorded(recording, "remote-sandbox-required")?;
        let before = launch_rows(pool).await?;
        for machine in [MACHINE, NODE] {
            let mut args = spawn_arguments();
            args["machine"] = json!(machine);
            let answer = call(registry, PARENT, args).await?;
            for field in ["success", "error_code", "stage"] {
                assert_eq!(answer[field], expected[field], "{field} on {machine}");
            }
        }
        assert_eq!(launch_rows(pool).await?, before);
        assert_eq!(io.dispatches(), 0);
        Ok(())
    })
}

#[test]
fn an_ended_seat_resumes_with_the_recorded_answer() -> Result<()> {
    fixture(FakeIo::default(), async |pool, registry, _| {
        end_seat(pool, MACHINE).await?;
        let answer = call(registry, PARENT, resume_arguments(CALLER)).await?;
        assert_recorded(&answer, &recorded(AG1, "ag1-resume-expired")?);
        Ok(())
    })
}

#[test]
fn a_live_seat_or_one_of_another_project_is_refused_on_its_own_machine() -> Result<()> {
    const OTHER: &str = "91000000-0000-4000-8000-000000000002";
    for (id, change) in [
        (
            "remote-resume-live-target-refused",
            "UPDATE sessions SET status = 'active' WHERE id = $1::text::uuid",
        ),
        (
            "remote-resume-other-project-refused",
            "UPDATE sessions SET project_id = '91000000-0000-4000-8000-000000000002'
             WHERE id = $1::text::uuid",
        ),
    ] {
        fixture(FakeIo::default(), async |pool, registry, io| {
            end_seat(pool, NODE).await?;
            let client = pool.get().await?;
            client
                .execute(
                    "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'spawn-other')",
                    &[&OTHER],
                )
                .await?;
            client.execute(change, &[&CALLER]).await?;
            drop(client);
            let before = launch_rows(pool).await?;
            assert_eq!(
                call(registry, PARENT, resume_arguments(CALLER)).await?,
                recorded(REMOTE, id)?,
                "{id}"
            );
            assert_eq!(launch_rows(pool).await?, before, "{id}");
            assert_eq!(io.dispatches(), 0, "{id}");
            Ok(())
        })?;
    }
    Ok(())
}

/// The seat's machine wins over the parent's, and over one the call names.
#[test]
fn a_resume_goes_to_the_machine_that_owns_the_seat() -> Result<()> {
    for named in [None, Some(MACHINE)] {
        fixture(FakeIo::default(), async |pool, registry, io| {
            end_seat(pool, NODE).await?;
            let mut args = resume_arguments("#1");
            if let Some(machine) = named {
                args["machine"] = json!(machine);
            }
            let answer = call(registry, PARENT, args).await?;
            assert_recorded(&answer, &recorded(REMOTE, "remote-resume-by-reference")?);
            assert_node_resume(io, "synthetic-open-recipient");
            Ok(())
        })?;
    }
    Ok(())
}

/// A seat whose machine cannot be reached is refused; it never starts on another machine.
#[test]
fn a_resume_on_an_unreachable_machine_is_refused() -> Result<()> {
    let io = FakeIo {
        node_offline: true,
        ..FakeIo::default()
    };
    fixture(io, async |pool, registry, io| {
        end_seat(pool, NODE).await?;
        let before = launch_rows(pool).await?;
        let answer = call(registry, PARENT, resume_arguments(CALLER)).await?;
        assert_eq!(answer["success"], false);
        assert_eq!(answer["error_code"], "node_offline");
        assert_eq!(answer["stage"], "none");
        assert_eq!(launch_rows(pool).await?, before);
        assert_eq!(io.dispatches(), 0);
        Ok(())
    })
}

/// The caller must still own the seat's machine.
#[test]
fn a_resume_on_a_machine_of_another_owner_is_refused() -> Result<()> {
    fixture(FakeIo::default(), async |pool, registry, io| {
        end_seat(pool, NODE).await?;
        pool.get()
            .await?
            .batch_execute(&format!(
                "INSERT INTO users (id, email, name, password_hash) VALUES
                    ('94000000-0000-4000-8000-000000000002', 'other@example.test', 'Other',
                     'synthetic');
                 UPDATE machines SET owner_user_id = '94000000-0000-4000-8000-000000000002'
                    WHERE id = '{NODE}';"
            ))
            .await?;
        let before = launch_rows(pool).await?;
        let answer = call(registry, PARENT, resume_arguments(CALLER)).await?;
        assert_eq!(answer["success"], false);
        assert_eq!(answer["error_code"], "machine_not_owned");
        assert_eq!(answer["stage"], "none");
        assert_eq!(launch_rows(pool).await?, before);
        assert_eq!(io.dispatches(), 0);
        Ok(())
    })
}

/// Another definition takes over a seat only when it holds the retype capability.
#[test]
fn a_retype_needs_the_destination_definitions_capability() -> Result<()> {
    for (capabilities, granted) in [
        (json!(["accept_resume_retype"]), true),
        (json!(["*"]), true),
        (json!(["synthetic:other"]), false),
        (json!([]), false),
    ] {
        fixture(FakeIo::default(), async |pool, registry, io| {
            end_seat(pool, NODE).await?;
            pool.get()
                .await?
                .execute(
                    "INSERT INTO agent_definitions (id, name, enabled, definition_json, source)
                     VALUES (gen_random_uuid(), $1, true, $2, 'custom')",
                    &[
                        &RETYPED,
                        &json!({
                            "name": RETYPED,
                            "surfaces": ["spawn"],
                            "provider": "codex",
                            "model": "synthetic-model",
                            "capabilities": capabilities,
                            "prompts": {"agent": "Synthetic retyped seat."},
                            "workflows": {"rule_selectors": {}},
                        }),
                    ],
                )
                .await?;
            let before = launch_rows(pool).await?;
            let mut args = resume_arguments(CALLER);
            args["agent"] = json!(RETYPED);
            args["machine"] = json!(NODE);
            let answer = call(registry, PARENT, args).await?;
            if granted {
                assert_recorded(&answer, &recorded(REMOTE, "remote-resume-retype-by-grant")?);
                assert_node_resume(io, RETYPED);
            } else {
                assert_eq!(answer["success"], false, "{capabilities}");
                assert_eq!(answer["error_code"], "resume_refused", "{capabilities}");
                assert_eq!(launch_rows(pool).await?, before, "{capabilities}");
                assert_eq!(io.dispatches(), 0, "{capabilities}");
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// A resume that names no task keeps the last run's open task and its claim choice.
#[test]
fn a_resume_inherits_the_last_runs_open_task_and_claim_choice() -> Result<()> {
    for (closed, stored_claim, still_held) in [
        (false, true, false),
        (false, true, true),
        (false, false, false),
        (true, true, false),
    ] {
        fixture(FakeIo::default(), async |pool, registry, _| {
            end_seat(pool, MACHINE).await?;
            set_task(pool, closed).await?;
            let client = pool.get().await?;
            if still_held {
                client
                    .execute(
                        "UPDATE tasks SET claimed_by_session_id = $2::text::uuid
                         WHERE id = $1::text::uuid",
                        &[&TASK, &CALLER],
                    )
                    .await?;
            }
            client
                .execute(
                    "UPDATE agent_runs SET task_id = $2::text::uuid,
                        resume_metadata_json = COALESCE(resume_metadata_json, '{}') || $3
                     WHERE child_session_id = $1::text::uuid",
                    &[&CALLER, &TASK, &json!({"claim": stored_claim})],
                )
                .await?;
            drop(client);
            let answer = call(registry, PARENT, resume_arguments(CALLER)).await?;
            assert_eq!(answer["success"], true, "{answer}");
            assert_eq!(answer["claim"], stored_claim);
            let run = read_id(&answer, "run_id");
            wait_for_status(pool, run, "running").await?;
            let row = pool
                .get()
                .await?
                .query_one(
                    "SELECT r.task_id::text, t.claimed_by_session_id::text,
                        r.resume_metadata_json -> 'claim' FROM agent_runs r
                     JOIN tasks t ON t.id = $2::text::uuid WHERE r.id = $1",
                    &[&run, &TASK],
                )
                .await?;
            // The next resume reads the choice from this run.
            assert_eq!(row.get::<_, Option<Value>>(2), Some(json!(stored_claim)));
            let (task, holder): (Option<String>, Option<String>) = (row.get(0), row.get(1));
            assert_eq!(task.as_deref(), (!closed).then_some(TASK));
            assert_eq!(
                holder.as_deref(),
                (!closed && stored_claim).then_some(CALLER)
            );
            Ok(())
        })?;
    }
    Ok(())
}
