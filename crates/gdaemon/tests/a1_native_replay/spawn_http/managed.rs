use super::*;
use uuid::Uuid;

const AGENT: &str = "synthetic-managed-http";
const PERSONA: &str = "synthetic-persona-http";
const MANAGED_START_OBSERVATION_LIMIT: Duration = Duration::from_secs(30);

async fn install_start_state_fixture(db: &Client, state: &str) -> Result<(), String> {
    let trigger = match state {
        "success" => {
            "CREATE TRIGGER fixture_start_state BEFORE UPDATE OF status ON agent_runs
            FOR EACH ROW EXECUTE FUNCTION fixture_start_state('success')"
        }
        "queued" => {
            "CREATE TRIGGER fixture_start_state BEFORE UPDATE OF status ON agent_runs
            FOR EACH ROW EXECUTE FUNCTION fixture_start_state('queued')"
        }
        "blocked" => {
            "CREATE TRIGGER fixture_start_state BEFORE UPDATE OF status ON agent_runs
            FOR EACH ROW EXECUTE FUNCTION fixture_start_state('blocked')"
        }
        _ => unreachable!("unsupported start state fixture"),
    };
    db.batch_execute(
        "CREATE FUNCTION fixture_start_state() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             IF NEW.status = 'running' AND NEW.pid = 12345 THEN
                 IF TG_ARGV[0] = 'blocked' THEN
                     PERFORM pg_advisory_xact_lock(27401);
                 ELSE
                     NEW.status := TG_ARGV[0];
                     NEW.pid := NULL;
                 END IF;
             END IF;
             RETURN NEW;
         END;
         $$",
    )
    .await
    .map_err(|error| error.to_string())?;
    db.batch_execute(trigger)
        .await
        .map_err(|error| error.to_string())
}

#[test]
fn spawn_http_retains_run_ids_when_lease_is_lost_after_dispatch() {
    in_fresh_run(None, async |run| {
        let (request, _) = seed_managed(run).await?;
        install_start_state_fixture(run.db, "blocked").await?;
        let family = Box::leak(Box::new(AgentsFamily::new()));
        let (lease, receiver) = watch::channel(LeaseState::Active);
        let io = Arc::new(FakeIo::for_http(false));
        let (door, frames, _) =
            spawn_door_with_host(run, family, receiver, Some(Arc::clone(&io))).await?;
        let headers = [bearer(run.operator)];
        run.db
            .batch_execute("BEGIN; SELECT pg_advisory_xact_lock(27401)")
            .await
            .map_err(|error| error.to_string())?;
        let lose = async {
            let blocked =
                wait_for_blocked_with_timeout(run.db, 1, MANAGED_START_OBSERVATION_LIMIT).await;
            lease.send_replace(LeaseState::Lost);
            run.db
                .batch_execute("ROLLBACK")
                .await
                .map_err(|error| error.to_string())?;
            blocked
        };
        let (answer, blocked) = tokio::join!(exchange(&door, &request, &headers), lose);
        assert_eq!(blocked?, 1);
        assert_eq!(io.dispatches(), 1);
        assert!(frames.0.lock().expect("frame log").is_empty());
        let launch = io.last_launch().expect("host launch envelope");
        assert_eq!(answer.status, 503);
        let body = answer.json();
        assert_eq!(body["run_id"], launch.run_id.to_string());
        assert_eq!(
            body["child_session_id"],
            launch.child_session_id.to_string()
        );
        assert!(
            body["detail"]
                .as_str()
                .unwrap_or_default()
                .contains("check the run before retrying")
        );
        Ok(())
    });
}

#[test]
fn spawn_http_treats_a_run_that_already_succeeded_as_started() {
    in_fresh_run(None, async |run| {
        let (request, _) = seed_managed(run).await?;
        install_start_state_fixture(run.db, "success").await?;
        let family = Box::leak(Box::new(AgentsFamily::new()));
        let (_lease, receiver) = watch::channel(LeaseState::Active);
        let io = Arc::new(FakeIo::for_http(false));
        let (door, frames, _) =
            spawn_door_with_host(run, family, receiver, Some(Arc::clone(&io))).await?;
        let answer = exchange(&door, &request, &[bearer(run.operator)]).await;
        let launch = io.last_launch().expect("host launch envelope");
        assert_eq!(io.dispatches(), 1);
        assert_eq!(answer.status, 200);
        let body = answer.json();
        assert_eq!(body["run_id"], launch.run_id.to_string());
        assert_eq!(
            body["child_session_id"],
            launch.child_session_id.to_string()
        );
        assert!(body.get("pid").is_none());
        assert_eq!(frames.0.lock().expect("frame log").len(), 1);
        Ok(())
    });
}

#[test]
fn spawn_http_waits_for_a_queued_run_to_start() {
    in_fresh_run(None, async |run| {
        let (request, _) = seed_managed(run).await?;
        install_start_state_fixture(run.db, "queued").await?;
        let family = Box::leak(Box::new(AgentsFamily::new()));
        let (_lease, receiver) = watch::channel(LeaseState::Active);
        let io = Arc::new(FakeIo::for_http(false));
        let (door, _, _) =
            spawn_door_with_host(run, family, receiver, Some(Arc::clone(&io))).await?;
        let headers = [bearer(run.operator)];
        let request = exchange(&door, &request, &headers);
        tokio::pin!(request);
        let queue_visible = async {
            let mut poll = tokio::time::interval(Duration::from_millis(10));
            let (id, observed_at) = loop {
                poll.tick().await;
                let queued = run
                    .db
                    .query_opt(
                        "SELECT id, clock_timestamp() FROM agent_runs WHERE status = 'queued'",
                        &[],
                    )
                    .await
                    .map_err(|error| error.to_string())?;
                if let Some(row) = queued {
                    break (
                        row.get::<_, Uuid>(0),
                        row.get::<_, std::time::SystemTime>(1),
                    );
                }
            };
            // The route must finish a poll after the queued state is visible.
            loop {
                poll.tick().await;
                let observed: bool = run
                    .db
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                         WHERE datname = current_database() AND application_name = $1
                         AND query_start > $2 AND state = 'idle'
                         AND query = 'SELECT status, pid FROM agent_runs WHERE id = $1')",
                        &[&TEST_POOL, &observed_at],
                    )
                    .await
                    .map_err(|error| error.to_string())?
                    .get(0);
                if observed {
                    return Ok::<Uuid, String>(id);
                }
            }
        };
        let id = tokio::select! {
            answer = &mut request => panic!("spawn replied while still queued: {}", answer.status),
            result = tokio::time::timeout(MANAGED_START_OBSERVATION_LIMIT, queue_visible) => {
                result.map_err(|_| "queued run or its route poll did not become visible".to_string())??
            }
        };
        assert_eq!(
            run.db
                .execute(
                    "UPDATE agent_runs SET status = 'running', pid = 23456 WHERE id = $1",
                    &[&id]
                )
                .await
                .map_err(|error| error.to_string())?,
            1
        );
        let answer = request.await;
        assert_eq!(answer.status, 200);
        assert_eq!(answer.json()["run_id"], id.to_string());
        assert_eq!(answer.json()["pid"], 23456);
        assert_eq!(io.dispatches(), 1);
        Ok(())
    });
}

async fn seed_managed(run: &RunContext<'_>) -> Result<(Value, Seeded), String> {
    let case = spawn_case("agents_http_spawn_web_chat");
    let raw = recording(&case.name);
    let seeded = seed_recording(run, &case, &raw).await?;
    for (name, definition) in [
        (
            AGENT,
            json!({"name": AGENT, "surfaces": ["spawn"], "provider": "codex",
                   "model": "synthetic-model", "reasoning_effort": "medium",
                   "prompts": {"agent": "Synthetic managed preamble."},
                   "workflows": {"rule_selectors": {}}}),
        ),
        (
            PERSONA,
            json!({"name": PERSONA, "surfaces": ["persona"],
                   "prompts": {"persona": "Synthetic persona prompt."},
                   "workflows": {"rule_selectors": {}}}),
        ),
    ] {
        run.db
            .execute(
                "INSERT INTO agent_definitions (id, name, definition_json, source)
                 VALUES (gen_random_uuid(), $1, $2, 'custom')",
                &[&name, &definition],
            )
            .await
            .map_err(|error| error.to_string())?;
    }
    let mut request = raw["request"].clone();
    request["body"]["agent_name"] = json!(AGENT);
    request["body"]["web_chat"] = json!(false);
    request["body"]["claim"] = json!(true);
    request["body"]["checkout_mode"] = json!("none");
    Ok((request, seeded))
}

#[test]
fn spawn_http_remote_uncertainty_preserves_admitted_ids() {
    in_fresh_run(None, async |run| {
        let (mut request, seeded) = seed_managed(run).await?;
        let (io, node) = FakeIo::for_http_remote_in_doubt();
        run.db
            .execute(
                "INSERT INTO machines (id, hostname, owner_user_id)
                 VALUES ($1::text::uuid, 'synthetic-http-node', $2::text::uuid)",
                &[&node, &seed::TEST_USER],
            )
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(
            run.db
                .execute(
                    "INSERT INTO project_checkouts (machine_id, project_id, root_path)
                     SELECT $1::text::uuid, project_id, root_path FROM project_checkouts
                     WHERE project_id = $2::text::uuid AND machine_id = $3::text::uuid",
                    &[&node, &seeded.project_id, &MACHINE],
                )
                .await
                .map_err(|error| error.to_string())?,
            1
        );
        request["body"]["machine"] = json!(node);
        let family = Box::leak(Box::new(AgentsFamily::new()));
        let (_lease, receiver) = watch::channel(LeaseState::Active);
        let io = Arc::new(io);
        let (door, frames, _) =
            spawn_door_with_host(run, family, receiver, Some(Arc::clone(&io))).await?;
        let answer = exchange(&door, &request, &[bearer(run.operator)]).await;
        let launch = io.last_launch().expect("remote launch envelope");
        assert_eq!(io.dispatches(), 1);
        assert_eq!(launch.machine_id.to_string(), node);
        assert!(frames.0.lock().expect("frame log").is_empty());
        let body = answer.json();
        assert_eq!(body["error_code"], "spawn_in_doubt");
        assert_eq!(body["run_id"], launch.run_id.to_string());
        assert_eq!(
            body["terminal_id"],
            launch.terminal_id.expect("remote terminal ID").to_string()
        );
        assert_eq!(answer.status, 503);
        assert!(body.get("child_session_id").is_none());
        assert!(
            body["error"]
                .as_str()
                .unwrap_or_default()
                .contains("check the run before retrying")
        );
        Ok(())
    });
}

#[test]
fn spawn_http_bound_managed_host_gets_verified_launcher_identity() {
    in_fresh_run(None, async |run| {
        let (mut request, seeded) = seed_managed(run).await?;
        let other_case = spawn_case("agents_http_batch_web_chat");
        let other = seed_recording(run, &other_case, &recording(&other_case.name)).await?;
        assert_ne!(other.project_id, seeded.project_id);
        let family = Box::leak(Box::new(AgentsFamily::new()));
        let (_lease, receiver) = watch::channel(LeaseState::Active);
        let io = Arc::new(FakeIo::for_http(false));
        let (door, frames, _) =
            spawn_door_with_host(run, family, receiver, Some(Arc::clone(&io))).await?;
        let headers = [
            bearer(run.operator),
            ("x-gobby-project-id".to_owned(), other.project_id),
        ];

        let db_before = write_state(run.db).await?;
        for field in ["caller_session_id", "project_id", "origin_machine_id"] {
            request["body"][field] = json!("00000000-0000-4000-8000-000000000042");
            let rejected = exchange(&door, &request, &headers).await;
            assert_eq!(rejected.status, 422);
            assert_eq!(rejected.json()["detail"][0]["loc"], json!(["body", field]));
            assert_eq!(write_state(run.db).await?, db_before);
            assert_eq!(io.dispatches(), 0);
            request["body"]
                .as_object_mut()
                .expect("request object")
                .remove(field);
        }

        let answer = exchange(&door, &request, &headers).await;
        assert_eq!(answer.status, 200);
        let answer = answer.json();
        assert_eq!(answer["success"], true);
        assert_eq!(answer["claim"], true);
        assert_eq!(answer["checkout_mode"], "none");
        assert_eq!(answer["pid"], 12345);
        let id = answer["run_id"].as_str().expect("managed run id");
        let task = request["body"]["task_id"].as_str().expect("fixture task");
        let row = run
            .db
            .query_one(
                "SELECT p.source, p.project_id::text, p.machine_id::text, m.owner_user_id::text,
                        r.machine_id::text, r.child_session_id::text, t.claimed_by_session_id::text,
                        p.id::text
                 FROM agent_runs r JOIN sessions p ON p.id = r.parent_session_id
                 JOIN machines m ON m.id = p.machine_id JOIN tasks t ON t.id = $2::text::uuid
                 WHERE r.id = $1::text::uuid",
                &[&id, &task],
            )
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(row.get::<_, String>(0), "web_launcher");
        assert_eq!(row.get::<_, String>(1), seeded.project_id);
        assert_eq!(row.get::<_, String>(2), MACHINE);
        assert_eq!(row.get::<_, String>(3), seed::TEST_USER);
        assert_eq!(row.get::<_, String>(4), MACHINE);
        let child = answer["child_session_id"].as_str().expect("child session");
        assert_eq!(row.get::<_, String>(5), child);
        assert_eq!(row.get::<_, String>(6), child);
        assert_eq!(io.dispatches(), 1);
        let launch = io.last_launch().expect("host launch envelope");
        assert_eq!(launch.run_id.to_string(), id);
        assert_eq!(launch.child_session_id.to_string(), child);
        assert_eq!(
            launch.parent_session_id.to_string(),
            row.get::<_, String>(7)
        );
        assert_eq!(launch.project_id.to_string(), seeded.project_id);
        assert_eq!(launch.machine_id.to_string(), MACHINE);
        assert_eq!(frames.0.lock().expect("frame log").len(), 1);
        Ok(())
    });
}

#[test]
fn spawn_http_bound_managed_host_refuses_guarded_inputs_before_effects() {
    in_fresh_run(None, async |run| {
        let (request, seeded) = seed_managed(run).await?;
        let foreign: String = run
            .db
            .query_one(
                "WITH owner AS (INSERT INTO users (id, email, name, password_hash)
                  VALUES (gen_random_uuid(), 'foreign-http@example.test', 'Foreign', 'unused')
                  RETURNING id)
                 INSERT INTO machines (id, owner_user_id) SELECT gen_random_uuid(), id FROM owner
                 RETURNING id::text",
                &[],
            )
            .await
            .map_err(|error| error.to_string())?
            .get(0);
        let family = Box::leak(Box::new(AgentsFamily::new()));
        let (_lease, receiver) = watch::channel(LeaseState::Active);
        let io = Arc::new(FakeIo::for_http(false));
        let (door, frames, _) =
            spawn_door_with_host(run, family, receiver, Some(Arc::clone(&io))).await?;
        let headers = [bearer(run.operator)];
        let before = write_state(run.db).await?;
        for (key, value, status, message) in [
            (
                "machine",
                json!(foreign),
                400,
                "Target and origin have different owners",
            ),
            (
                "extra_write_paths",
                json!(["/absent/managed-http-secret"]),
                400,
                "Could not resolve an external write root",
            ),
            (
                "network",
                json!("unsupported-network"),
                422,
                "Input should be",
            ),
            (
                "agent_name",
                json!(PERSONA),
                400,
                "does not support the 'spawn' surface",
            ),
        ] {
            let mut request = request.clone();
            request["body"][key] = value;
            if key == "extra_write_paths" {
                request["body"]["write_paths_reason"] = json!("Synthetic audit reason");
            }
            let answer = exchange(&door, &request, &headers).await;
            assert_eq!(answer.status, status, "guard for {key}");
            let response = answer.json();
            if key == "machine" {
                assert_eq!(response["error_code"], "machine_not_owned");
                assert_eq!(response["error"], message);
            }
            if key == "extra_write_paths" {
                assert_eq!(response, json!({"detail": message}));
            }
            let body = response.to_string();
            assert!(body.contains(message), "guard for {key}");
            assert!(!body.contains("/absent/managed-http-secret"));
            assert!(!body.contains(run.home.to_str().expect("UTF-8 home")));
            assert_eq!(write_state(run.db).await?, before);
            assert_eq!(io.dispatches(), 0);
        }

        let preview = json!({"method": "POST", "path": PATHS[2], "query": {
            "task_id": request["body"]["task_id"], "agent_name": PERSONA,
        }});
        let answer = exchange(&door, &preview, &headers).await;
        assert_eq!(answer.status, 400);
        assert!(
            answer.json()["detail"]
                .as_str()
                .expect("error detail")
                .contains("does not support the 'spawn' surface")
        );
        assert_eq!(write_state(run.db).await?, before);
        assert_eq!(io.dispatches(), 0);

        run.db
            .execute(
                "DELETE FROM project_checkouts WHERE project_id = $1::text::uuid",
                &[&seeded.project_id],
            )
            .await
            .map_err(|error| error.to_string())?;
        let answer = exchange(&door, &request, &headers).await;
        assert_eq!(answer.status, 400);
        let body = answer.json().to_string();
        assert!(body.contains("checkout_unresolved"));
        assert!(!body.contains(run.home.to_str().expect("UTF-8 home")));
        assert_eq!(write_state(run.db).await?, before);
        assert_eq!(io.dispatches(), 0);
        assert!(frames.0.lock().expect("frame log").is_empty());
        Ok(())
    });
}

#[test]
fn spawn_http_refuses_an_existing_external_write_root_without_a_grant() {
    in_fresh_run(None, async |run| {
        let (mut request, _) = seed_managed(run).await?;
        let external = tempfile::tempdir_in(run.home).map_err(|error| error.to_string())?;
        let path = external.path().to_str().expect("UTF-8 external directory");
        request["body"]["extra_write_paths"] = json!([path]);
        request["body"]["write_paths_reason"] = json!("Synthetic audit reason");

        let family = Box::leak(Box::new(AgentsFamily::new()));
        let (_lease, receiver) = watch::channel(LeaseState::Active);
        let io = Arc::new(FakeIo::for_http(false));
        let (door, frames, _) =
            spawn_door_with_host(run, family, receiver, Some(Arc::clone(&io))).await?;
        let before = write_state(run.db).await?;

        // The operator API key has no session-bound external write grant.
        let answer = exchange(&door, &request, &[bearer(run.operator)]).await;
        assert_eq!(answer.status, 400);
        assert_eq!(
            answer.json(),
            json!({"detail": "External write paths require an authorized grant"})
        );
        assert_eq!(write_state(run.db).await?, before);
        assert_eq!(io.dispatches(), 0);
        assert!(frames.0.lock().expect("frame log").is_empty());
        Ok(())
    });
}

#[test]
fn spawn_http_bound_host_failure_releases_claim_and_publishes_no_task_update() {
    in_fresh_run(None, async |run| {
        let (request, _) = seed_managed(run).await?;
        let family = Box::leak(Box::new(AgentsFamily::new()));
        let (_lease, receiver) = watch::channel(LeaseState::Active);
        let io = Arc::new(FakeIo::for_http(true));
        let (door, frames, _) =
            spawn_door_with_host(run, family, receiver, Some(Arc::clone(&io))).await?;
        let answer = exchange(&door, &request, &[bearer(run.operator)]).await;
        assert_eq!(answer.status, 400);
        let launch = io.last_launch().expect("host launch envelope");
        assert_eq!(
            answer.json(),
            json!({"detail": "Agent launch failed before startup",
                   "run_id": launch.run_id, "child_session_id": launch.child_session_id})
        );
        let task = request["body"]["task_id"].as_str().expect("fixture task");
        let row = run
            .db
            .query_one(
                "SELECT t.claimed_by_session_id::text,
                        (SELECT count(*) FROM sessions WHERE source = 'web_launcher'),
                        (SELECT array_agg(status ORDER BY id) FROM agent_runs)
                 FROM tasks t WHERE id = $1::text::uuid",
                &[&task],
            )
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(row.get::<_, Option<String>>(0), None);
        assert_eq!(row.get::<_, i64>(1), 1, "launcher exists after the attempt");
        assert_eq!(row.get::<_, Vec<String>>(2), ["error"]);
        assert_eq!(io.dispatches(), 1);
        assert!(frames.0.lock().expect("frame log").is_empty());
        Ok(())
    });
}
