//! Replay the spawn rows with a dead Python backend and a guarded hub.

use super::*;
use crate::mcp_registry_hook::mcp_spawn_agent::FakeIo;
use gobby_agents::family::AgentsFamily;
use gobby_core::family::{FramePublisher, LeaseState, PublishRefused};
use gobby_core::write_fence::WriteFence;
use gobby_daemon::agent_spawn::SpawnHost;
use std::sync::Mutex;
use tokio::sync::watch;

const PATHS: [&str; 3] = [
    "/api/agents/spawn",
    "/api/agents/spawn/batch",
    "/api/agents/spawn/prompt-preview",
];
const TEST_POOL: &str = "gobby-gdaemon-spawn-http-replay";

#[path = "spawn_http/boundaries.rs"]
mod boundaries;
#[path = "spawn_http/managed.rs"]
mod managed;

#[derive(Default)]
struct Frames(Mutex<Vec<String>>);

impl FramePublisher for Frames {
    fn publish_frames(&self, _filter: &Value, frames: Vec<String>) -> Result<(), PublishRefused> {
        self.0.lock().expect("frame log").extend(frames);
        Ok(())
    }
}

fn cases() -> Vec<Case> {
    corpus::load_manifest(&v3_manifest())
        .expect("v3 corpus")
        .into_iter()
        .filter(|case| {
            case.family == "agents_http"
                && case.request.as_ref().is_some_and(|request| {
                    request["method"] == "POST"
                        && request["path"]
                            .as_str()
                            .is_some_and(|path| PATHS.contains(&path))
                })
        })
        .collect()
}

async fn spawn_door(
    run: &RunContext<'_>,
    family: &'static AgentsFamily,
    lease: watch::Receiver<LeaseState>,
) -> Result<(FrontDoor, Arc<Frames>, Arc<Pool>), String> {
    spawn_door_with_host(run, family, lease, None).await
}

async fn spawn_door_with_host(
    run: &RunContext<'_>,
    family: &'static AgentsFamily,
    lease: watch::Receiver<LeaseState>,
    io: Option<Arc<FakeIo>>,
) -> Result<(FrontDoor, Arc<Frames>, Arc<Pool>), String> {
    let pool = Arc::new(
        Pool::build(
            run.run_url,
            PoolSettings {
                max_size: 10,
                application_name: TEST_POOL.into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .map_err(|error| error.to_string())?,
    );
    pool.rebind_fence(WriteFence::new(
        &gobby_core::grant::deployment_token(run.home),
        seed::FENCING_EPOCH,
    ));
    // Key usage is updated independently of the request. Keep its checkouts out
    // of the spawn pool observed by the batch cancellation and concurrency tests.
    let auth_pool = Arc::new(
        Pool::build(
            run.run_url,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-spawn-http-replay-auth".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .map_err(|error| error.to_string())?,
    );
    auth_pool.rebind_fence(WriteFence::new(
        &gobby_core::grant::deployment_token(run.home),
        seed::FENCING_EPOCH,
    ));
    let resolver = Arc::new(PostgresKeyResolver::new(auth_pool));
    let authority = Arc::new(HubAgentAuthority::new(Arc::clone(&pool)));
    let auth = AuthState::new(
        FRONT_DOOR_SECRET.to_owned(),
        Some(resolver),
        run.home.join("bootstrap.yaml"),
    )
    .map_err(|error| error.to_string())?;
    let mut state = FrontDoorState::new(
        DEAD_BACKEND.parse().expect("a closed backend port"),
        BackendState::Down,
        Arc::new(auth),
    )
    .with_credential_home(run.home.to_path_buf())
    .with_session_cookies(Arc::new(SessionCookieVerifier::new(Arc::clone(&pool))))
    .with_agent_authority(authority.clone())
    .with_browser_testing(
        BrowserTestingOwner::Native,
        Arc::clone(run.class_b),
        authority,
    );
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let frames = Arc::new(Frames::default());
    let mut extensions = ContextExtensions::new();
    gobby_daemon::agent_spawn_http::install(&mut extensions);
    if let Some(io) = io {
        let host = SpawnHost::new(
            Arc::clone(&pool),
            MACHINE.parse().expect("fixture machine UUID"),
            io,
            Duration::from_millis(50),
        )
        .map_err(|error| error.to_string())?;
        let (sender, receiver) = watch::channel(Some(Arc::new(host)));
        extensions.insert(receiver);
        extensions.insert(sender);
    }
    state.context = Arc::new(FamilyContext::new(ContextParts {
        publisher: frames.clone(),
        backend: None,
        lease: Some(lease),
        budget: None,
        serve_pool: Some(Arc::clone(&pool)),
        config,
        home: run.home.to_path_buf(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions,
    }));
    <AgentsFamily as RouteFamily<FrontDoorState>>::start(family, &state.context)
        .await
        .map_err(|error| format!("start agents: {error:?}"))?;
    let families: &[&dyn RouteFamily<FrontDoorState>] = &[family];
    let routes = BTreeMap::from([("agents".to_owned(), RouteBackend::Native)]);
    let table = RouteTable::new(families, &routes, &state);
    Ok((FrontDoor::new(state, table), frames, pool))
}

async fn seed_definition(db: &Client) -> Result<(), String> {
    let definition = json!({"name": "default", "prompts": {"agent": "Synthetic seat."},
                            "workflows": {"rule_selectors": {}}});
    db.execute(
        "INSERT INTO agent_definitions (id, name, definition_json) \
         VALUES (gen_random_uuid(), 'default', $1::text::jsonb)",
        &[&definition.to_string()],
    )
    .await
    .map_err(|error| error.to_string())?;
    Ok(())
}

async fn seed_recording(run: &RunContext<'_>, case: &Case, raw: &Value) -> Result<Seeded, String> {
    let mut steps = Vec::new();
    for step in raw["seed"].as_array().into_iter().flatten() {
        if step.get("sql").is_some() {
            continue;
        }
        let mut step = step.clone();
        if let Some(principal) = step.get_mut("principal").and_then(Value::as_object_mut) {
            // The admission bearer is minted against the actual seeded session.
            principal.remove("fixed_session");
        }
        steps.push(step);
    }
    let seeded = seed::seed_case(run.db, run.home, run.run_url, &case.name, &steps).await?;
    let directory = v3_manifest().with_file_name("seeds");
    for sql in raw["seed"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|step| step["sql"].as_str())
    {
        let statement = std::fs::read_to_string(directory.join(sql))
            .map_err(|error| format!("read {sql}: {error}"))?;
        run.db
            .batch_execute(&statement)
            .await
            .map_err(|error| format!("seed {sql}: {error}"))?;
    }
    Ok(seeded)
}

async fn minted_key(db: &Client) -> Result<String, String> {
    let mut key_seed = [0; 32];
    rand::thread_rng().fill_bytes(&mut key_seed);
    let key = api_key_format::encode(&key_seed);
    db.execute(
        "INSERT INTO api_keys (id, user_id, machine_id, key_hash, key_hint, label) \
         VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3, $4, 'spawn test')",
        &[
            &seed::TEST_USER,
            &MACHINE,
            &api_key_format::hash(&key),
            &api_key_format::hint(&key),
        ],
    )
    .await
    .map_err(|error| error.to_string())?;
    Ok(key)
}

async fn replay(run: &RunContext<'_>, door: &FrontDoor, case: &Case) -> Result<(), String> {
    let raw = recording(&case.name);
    let seeded = seed_recording(run, case, &raw).await?;
    let recipe = Recipe {
        door,
        db: run.db,
        class_b: run.class_b,
        home: run.home,
        operator: run.operator,
        break_glass: run.break_glass,
        seeded: &seeded,
    };
    let headers = match raw["credential"].as_str().unwrap_or("none") {
        "api_key:minted" => vec![bearer(&minted_key(run.db).await?)],
        other => match recipe.headers(other).await? {
            Minted::Headers(headers) => headers,
            Minted::Proxied(reason) => return Err(format!("mint credential: {reason}")),
        },
    };
    let mut before = Vec::new();
    for entry in &case.db_delta {
        before.push(snapshot(run.db, entry).await?);
    }
    let answer = exchange(door, &raw["request"], &headers).await;
    let expected_status = raw["response"]["status"].as_u64().expect("recorded status");
    if u64::from(answer.status) != expected_status {
        return Err(format!(
            "/response/status: recorded {expected_status} observed {}",
            answer.status
        ));
    }
    let window = open_window();
    let mut deltas = Vec::new();
    for (entry, before) in case.db_delta.iter().zip(before) {
        let after = snapshot(run.db, entry).await?;
        deltas.push(
            table_delta(&before, &after, entry, &window).map_err(|error| format!("{error:?}"))?,
        );
    }
    let observed = answer.document(case.cors_headers)?;
    match compare(case, &observed, &deltas, &[], run.run_url, false)? {
        Some(difference) => Err(difference),
        None => Ok(()),
    }
}

#[test]
fn spawn_http_replays_every_recorded_route_and_admission_row() {
    let cases = cases();
    assert_eq!(
        cases.len(),
        38,
        "all three spawn routes and their admission rows"
    );
    in_fresh_run(None, async |run| {
        let family = Box::leak(Box::new(AgentsFamily::new()));
        let (_lease, receiver) = watch::channel(LeaseState::Active);
        let (door, _, _) = spawn_door(run, family, receiver).await?;
        seed_definition(run.db).await?;
        let mut differences = Vec::new();
        for case in &cases {
            if let Err(error) = replay(run, &door, case).await {
                differences.push(format!("{}: {error}", case.name));
            }
        }
        assert!(differences.is_empty(), "{}", differences.join("\n"));
        Ok(())
    });
}

fn spawn_case(name: &str) -> Case {
    cases()
        .into_iter()
        .find(|case| case.name == name)
        .expect("spawn recording exists")
}

#[test]
fn spawn_http_batch_validates_every_item_before_starting_any() {
    in_fresh_run(None, async |run| {
        let case = spawn_case("agents_http_spawn_web_chat");
        let raw = recording(&case.name);
        seed_recording(run, &case, &raw).await?;
        let family = Box::leak(Box::new(AgentsFamily::new()));
        let (_lease, receiver) = watch::channel(LeaseState::Active);
        let (door, _, _) = spawn_door(run, family, receiver).await?;
        let state = write_state(run.db).await?;
        let request = json!({
            "method": "POST", "path": PATHS[1], "body": {"spawns": [
                raw["request"]["body"], {"extra": true},
            ]},
        });
        let answer = exchange(&door, &request, &[bearer(run.operator)]).await;
        assert_eq!(answer.status, 422);
        assert_eq!(
            answer.json(),
            json!({"detail": [
                {"type": "missing", "loc": ["body", "spawns", 1, "task_id"],
                 "msg": "Field required", "input": {"extra": true}},
                {"type": "extra_forbidden", "loc": ["body", "spawns", 1, "extra"],
                 "msg": "Extra inputs are not permitted", "input": true},
            ]})
        );
        assert_eq!(write_state(run.db).await?, state);
        Ok(())
    });
}

async fn write_state(db: &Client) -> Result<Value, String> {
    db.query_one(
        "SELECT jsonb_build_array(
            (SELECT jsonb_agg(to_jsonb(t) ORDER BY id) FROM tasks t),
            (SELECT jsonb_agg(to_jsonb(s) ORDER BY id) FROM sessions s),
            (SELECT jsonb_agg(to_jsonb(r) ORDER BY id) FROM agent_runs r),
            (SELECT jsonb_agg(to_jsonb(t) ORDER BY id) FROM terminals t),
            (SELECT jsonb_agg(to_jsonb(v) ORDER BY session_id) FROM session_variables v)
        )",
        &[],
    )
    .await
    .map(|row| row.get(0))
    .map_err(|error| error.to_string())
}

#[test]
fn spawn_http_preview_stays_read_only_without_the_lease() {
    in_fresh_run(None, async |run| {
        let case = spawn_case("agents_http_prompt_preview");
        let raw = recording(&case.name);
        seed_recording(run, &case, &raw).await?;
        seed_definition(run.db).await?;
        let family = Box::leak(Box::new(AgentsFamily::new()));
        let (_lease, receiver) = watch::channel(LeaseState::Lost);
        let (door, frames, _) = spawn_door(run, family, receiver).await?;
        let state = write_state(run.db).await?;
        let answer = exchange(&door, &raw["request"], &[bearer(run.operator)]).await;
        assert_eq!(answer.status, 200);
        assert_eq!(answer.json(), raw["response"]["body"]);
        assert_eq!(write_state(run.db).await?, state);
        assert!(frames.0.lock().expect("frame log").is_empty());
        Ok(())
    });
}

#[test]
fn spawn_http_preview_gives_the_prompt_of_an_unstored_default() {
    in_fresh_run(None, async |run| {
        let case = spawn_case("agents_http_prompt_preview");
        let raw = recording(&case.name);
        seed_recording(run, &case, &raw).await?;
        let family = Box::leak(Box::new(AgentsFamily::new()));
        let (_lease, receiver) = watch::channel(LeaseState::Active);
        let (door, _, _) = spawn_door(run, family, receiver).await?;
        let answer = exchange(&door, &raw["request"], &[bearer(run.operator)]).await;
        assert_eq!(answer.status, 200);
        let mut expected = raw["response"]["body"].clone();
        expected["preamble"] = json!("Work from the supplied task prompt.");
        assert_eq!(answer.json(), expected);
        Ok(())
    });
}

#[test]
fn spawn_http_refuses_managed_options_on_web_chat_before_effects() {
    in_fresh_run(None, async |run| {
        let case = spawn_case("agents_http_spawn_web_chat");
        let raw = recording(&case.name);
        seed_recording(run, &case, &raw).await?;
        let family = Box::leak(Box::new(AgentsFamily::new()));
        let (_lease, receiver) = watch::channel(LeaseState::Active);
        let (door, frames, _) = spawn_door(run, family, receiver).await?;
        let state = write_state(run.db).await?;
        let headers = [bearer(run.operator)];
        for (key, value, detail) in [
            (
                "machine",
                json!(MACHINE),
                "machine requires a managed agent spawn; web_chat is unsupported",
            ),
            (
                "extra_write_paths",
                json!(["/synthetic/grant"]),
                "External write grants require a managed agent spawn",
            ),
            (
                "network",
                json!("none"),
                "network requires a managed agent spawn; web_chat is unsupported",
            ),
        ] {
            let mut request = raw["request"].clone();
            request["body"]["claim"] = json!(true);
            request["body"][key] = value;
            let answer = exchange(&door, &request, &headers).await;
            assert_eq!(answer.status, 400, "web chat with {key}");
            assert_eq!(answer.json(), json!({"detail": detail}));
            assert_eq!(write_state(run.db).await?, state);
        }
        assert!(frames.0.lock().expect("frame log").is_empty());
        Ok(())
    });
}

#[test]
fn spawn_http_web_chat_claim_broadcasts_once_and_preserves_the_owner() {
    in_fresh_run(None, async |run| {
        let case = spawn_case("agents_http_spawn_web_chat");
        let raw = recording(&case.name);
        seed_recording(run, &case, &raw).await?;
        let family = Box::leak(Box::new(AgentsFamily::new()));
        let (_lease, receiver) = watch::channel(LeaseState::Active);
        let (door, frames, _) = spawn_door(run, family, receiver).await?;
        let headers = [bearer(run.operator)];
        let mut request = raw["request"].clone();
        request["body"]["claim"] = json!(true);
        let task_id = request["body"]["task_id"]
            .as_str()
            .expect("recorded task id");
        let first = exchange(&door, &request, &headers).await;
        assert_eq!(first.status, 200);
        let first = first.json();
        let session = first["conversation_id"].as_str().expect("conversation id");
        assert_eq!(first["claim"], true);
        let second = exchange(&door, &request, &headers).await;
        assert_eq!(second.status, 200);
        let second = second.json();
        assert_eq!(second["claim"], true);
        assert_ne!(second["conversation_id"], session);

        let owner: Option<String> = run
            .db
            .query_one(
                "SELECT claimed_by_session_id::text FROM tasks WHERE id = $1::text::uuid",
                &[&task_id],
            )
            .await
            .map_err(|error| error.to_string())?
            .get(0);
        assert_eq!(owner.as_deref(), Some(session));
        let frames = frames.0.lock().expect("frame log");
        let values: Vec<Value> = frames
            .iter()
            .map(|frame| serde_json::from_str(frame).expect("JSON frame"))
            .collect();
        assert_eq!(
            values,
            [json!({"type": "task_updated", "task_id": task_id})]
        );
        Ok(())
    });
}

#[test]
fn spawn_http_rejects_writes_after_lease_loss_and_after_epoch_replacement() {
    in_fresh_run(None, async |run| {
        let case = spawn_case("agents_http_spawn_web_chat");
        let raw = recording(&case.name);
        seed_recording(run, &case, &raw).await?;
        let family = Box::leak(Box::new(AgentsFamily::new()));
        let (lease, receiver) = watch::channel(LeaseState::Active);
        let (door, frames, _) = spawn_door(run, family, receiver).await?;
        let headers = [bearer(run.operator)];
        let mut request = raw["request"].clone();
        request["body"]["claim"] = json!(true);
        let state = write_state(run.db).await?;

        lease.send_replace(LeaseState::Lost);
        let refusal = exchange(&door, &request, &headers).await;
        assert_eq!(refusal.status, 503);
        assert_eq!(
            refusal.json(),
            json!({"detail": "Active daemon lease required"})
        );
        assert_eq!(write_state(run.db).await?, state);

        lease.send_replace(LeaseState::Active);
        run.db
            .execute(
                "UPDATE deployment_runtime SET fencing_epoch = fencing_epoch + 1",
                &[],
            )
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(exchange(&door, &request, &headers).await.status, 503);
        assert_eq!(write_state(run.db).await?, state);
        assert!(frames.0.lock().expect("frame log").is_empty());
        Ok(())
    });
}

#[test]
fn spawn_http_batch_keeps_per_item_results_in_request_order() {
    in_fresh_run(None, async |run| {
        let case = spawn_case("agents_http_spawn_web_chat");
        let raw = recording(&case.name);
        seed_recording(run, &case, &raw).await?;
        let family = Box::leak(Box::new(AgentsFamily::new()));
        let (_lease, receiver) = watch::channel(LeaseState::Active);
        let (door, _, _) = spawn_door(run, family, receiver).await?;
        let headers = [bearer(run.operator)];
        let mut first = raw["request"]["body"].clone();
        first["prompt"] = json!("first");
        let mut last = first.clone();
        last["prompt"] = json!("last");
        let mut request = json!({
            "method": "POST", "path": PATHS[1], "body": {"spawns": [
                first, {"task_id": "missing-task", "claim": false}, last,
            ]},
        });
        let answer = exchange(&door, &request, &headers).await;
        assert_eq!(answer.status, 200);
        let result = answer.json();
        assert_eq!(result["succeeded"], 2);
        assert_eq!(result["failed"], 1);
        let rows = result["results"].as_array().expect("batch results");
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["prompt"], "first");
        assert_eq!(
            rows[1],
            json!({"success": false, "error": "Task 'missing-task' not found"})
        );
        assert_eq!(rows[2]["prompt"], "last");
        assert_ne!(rows[0]["conversation_id"], rows[2]["conversation_id"]);

        let state = write_state(run.db).await?;
        request["body"]["spawns"] = json!(vec![raw["request"]["body"].clone(); 21]);
        let answer = exchange(&door, &request, &headers).await;
        assert_eq!(answer.status, 400);
        assert_eq!(
            answer.json(),
            json!({"detail": "Maximum 20 spawns per batch"})
        );
        assert_eq!(write_state(run.db).await?, state);
        Ok(())
    });
}

async fn blocked_by_fixture(db: &Client) -> Result<i64, tokio_postgres::Error> {
    db.simple_query("SELECT pg_stat_clear_snapshot()").await?;
    db.query_one(
        "SELECT count(*) FROM pg_stat_activity
         WHERE application_name = $1 AND pg_backend_pid() = ANY(pg_blocking_pids(pid))",
        &[&TEST_POOL],
    )
    .await
    .map(|row| row.get(0))
}

async fn wait_for_blocked(db: &Client, minimum: i64) -> Result<i64, String> {
    wait_for_blocked_with_timeout(db, minimum, Duration::from_secs(3)).await
}

async fn wait_for_blocked_with_timeout(
    db: &Client,
    minimum: i64,
    limit: Duration,
) -> Result<i64, String> {
    tokio::time::timeout(limit, async {
        loop {
            let count = blocked_by_fixture(db)
                .await
                .map_err(|error| error.to_string())?;
            if count >= minimum {
                return Ok(count);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| format!("expected {minimum} requests to wait on the fixture lock"))?
}

async fn block_task_lookup(db: &Client) -> Result<(), String> {
    db.batch_execute("BEGIN; LOCK TABLE tasks IN ACCESS EXCLUSIVE MODE")
        .await
        .map_err(|error| error.to_string())
}

#[test]
fn spawn_http_batch_shares_five_slots_across_requests() {
    in_fresh_run(None, async |run| {
        let case = spawn_case("agents_http_spawn_web_chat");
        let raw = recording(&case.name);
        seed_recording(run, &case, &raw).await?;
        let family = Box::leak(Box::new(AgentsFamily::new()));
        let (_lease, receiver) = watch::channel(LeaseState::Active);
        let (door, _, pool) = spawn_door(run, family, receiver).await?;
        // Warm the pool before the barrier so connection setup cannot hide extra items.
        let mut connections = Vec::new();
        for _ in 0..10 {
            connections.push(pool.get().await.map_err(|error| error.to_string())?);
        }
        drop(connections);
        let headers = [bearer(run.operator)];
        let request = json!({
            "method": "POST", "path": PATHS[1], "body": {
                "spawns": vec![raw["request"]["body"].clone(); 4],
            },
        });
        block_task_lookup(run.db).await?;
        let check = async {
            let waiters = wait_for_blocked(run.db, 5).await;
            // Fail immediately if a sixth item reaches the same barrier while five hold it.
            let excess =
                tokio::time::timeout(Duration::from_millis(400), wait_for_blocked(run.db, 6)).await;
            // The locked queries keep their pool connections checked out. Any item
            // entering the lookup also occupies a connection before waiting on SQL.
            let status = pool.status();
            let active = status.size - status.available;
            run.db.batch_execute("ROLLBACK").await?;
            Ok::<_, tokio_postgres::Error>((waiters, excess, active))
        };
        let (first, second, held) = tokio::join!(
            exchange(&door, &request, &headers),
            exchange(&door, &request, &headers),
            check,
        );
        let (first_count, excess, final_count) = held.map_err(|error| error.to_string())?;
        assert_eq!(first.status, 200, "first native batch");
        assert_eq!(second.status, 200, "second native batch");
        assert_eq!(first_count?, 5);
        assert!(excess.is_err(), "a sixth batch item reached the lookup");
        assert_eq!(final_count, 5, "neither batch starts a sixth item");
        assert_eq!(first.json()["succeeded"], 4);
        assert_eq!(second.json()["succeeded"], 4);
        Ok(())
    });
}

async fn wait_for_idle_pool(db: &Client) -> Result<(), String> {
    tokio::time::timeout(Duration::from_secs(3), async {
        let mut probes = tokio::time::interval(Duration::from_millis(10));
        loop {
            probes.tick().await;
            let active: i64 = db
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity
                     WHERE datname = current_database() AND application_name = $1
                     AND state <> 'idle'",
                    &[&TEST_POOL],
                )
                .await?
                .get(0);
            if active == 0 {
                return Ok::<_, tokio_postgres::Error>(());
            }
        }
    })
    .await
    .map_err(|_| "cancelled batch left database work in flight".to_owned())?
    .map_err(|error| error.to_string())
}

#[test]
fn spawn_http_cancels_batch_items_with_the_request() {
    in_fresh_run(None, async |run| {
        let case = spawn_case("agents_http_spawn_web_chat");
        let raw = recording(&case.name);
        seed_recording(run, &case, &raw).await?;
        let family = Box::leak(Box::new(AgentsFamily::new()));
        let (_lease, receiver) = watch::channel(LeaseState::Active);
        let (door, frames, pool) = spawn_door(run, family, receiver).await?;
        let state = write_state(run.db).await?;
        let sessions_before = web_chat_sessions(run.db).await?.len();
        let headers = [bearer(run.operator)];
        let request = json!({
            "method": "POST", "path": PATHS[1], "body": {
                "spawns": vec![raw["request"]["body"].clone(); 7],
            },
        });
        block_task_lookup(run.db).await?;
        let before = pool.status();
        let reached = {
            let response = exchange(&door, &request, &headers);
            tokio::pin!(response);
            tokio::select! {
                value = wait_for_blocked(run.db, 5) => value,
                answer = &mut response => Err(format!("batch answered {} before unblocking", answer.status)),
            }
        };
        let after_drop = pool.status();
        run.db
            .batch_execute("ROLLBACK")
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(reached?, 5);
        assert_eq!(
            after_drop.size - after_drop.available,
            before.size - before.available,
            "dropping the HTTP future releases all five blocked checkouts",
        );
        wait_for_idle_pool(run.db).await?;
        assert_eq!(write_state(run.db).await?, state);
        assert!(frames.0.lock().expect("frame log").is_empty());
        let retry = exchange(&door, &request, &headers).await;
        assert_eq!(retry.status, 200);
        assert_eq!(retry.json()["succeeded"], 7);
        assert_eq!(web_chat_sessions(run.db).await?.len(), sessions_before + 7);
        Ok(())
    });
}

#[test]
fn spawn_http_rechecks_the_ingress_epoch_after_task_lookup() {
    in_fresh_run(None, async |run| {
        let case = spawn_case("agents_http_spawn_web_chat");
        let raw = recording(&case.name);
        let seeded = seed_recording(run, &case, &raw).await?;
        run.db
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id,
                  status, seq_num, agent_depth)
                 VALUES (gen_random_uuid(), 'saved-launcher', $1::text::uuid, 'web_launcher',
                  $2::text::uuid, 'active', 1, 0)",
                &[&MACHINE, &seeded.project_id],
            )
            .await
            .map_err(|error| error.to_string())?;
        let state = write_state(run.db).await?;
        let headers = [bearer(run.operator)];
        for web_chat in [true, false] {
            run.db
                .execute(
                    "UPDATE deployment_runtime SET fencing_epoch = $1",
                    &[&seed::FENCING_EPOCH],
                )
                .await
                .map_err(|error| error.to_string())?;
            let family = Box::leak(Box::new(AgentsFamily::new()));
            let (_lease, receiver) = watch::channel(LeaseState::Active);
            let (door, frames, _) = spawn_door(run, family, receiver).await?;
            let mut request = raw["request"].clone();
            request["body"]["web_chat"] = json!(web_chat);
            request["body"]["claim"] = json!(true);
            block_task_lookup(run.db).await?;
            let replace = async {
                let reached = wait_for_blocked(run.db, 1).await;
                run.db
                    .batch_execute(
                        "UPDATE deployment_runtime SET fencing_epoch = fencing_epoch + 1; COMMIT",
                    )
                    .await
                    .map_err(|error| error.to_string())?;
                reached
            };
            let (answer, reached) = tokio::join!(exchange(&door, &request, &headers), replace);
            assert_eq!(answer.status, 503);
            assert_eq!(
                answer.json(),
                json!({"detail": "Active daemon lease required"})
            );
            assert_eq!(reached?, 1);
            assert_eq!(write_state(run.db).await?, state);
            assert!(frames.0.lock().expect("frame log").is_empty());
        }
        Ok(())
    });
}

#[test]
fn spawn_http_losing_the_lease_while_claim_waits_leaves_task_and_frames_untouched() {
    in_fresh_run(None, async |run| {
        let case = spawn_case("agents_http_spawn_web_chat");
        let raw = recording(&case.name);
        seed_recording(run, &case, &raw).await?;
        let family = Box::leak(Box::new(AgentsFamily::new()));
        let (lease, receiver) = watch::channel(LeaseState::Active);
        let (door, frames, _) = spawn_door(run, family, receiver).await?;
        let headers = [bearer(run.operator)];
        let mut request = raw["request"].clone();
        request["body"]["claim"] = json!(true);
        let task_id = request["body"]["task_id"]
            .as_str()
            .expect("recorded task id");
        run.db
            .batch_execute("BEGIN")
            .await
            .map_err(|error| error.to_string())?;
        let before: Value = run
            .db
            .query_one(
                "SELECT to_jsonb(t) FROM tasks t WHERE id = $1::text::uuid FOR UPDATE",
                &[&task_id],
            )
            .await
            .map_err(|error| error.to_string())?
            .get(0);
        let lose = async {
            let reached = wait_for_blocked(run.db, 1).await;
            let sessions = web_chat_sessions(run.db).await;
            lease.send_replace(LeaseState::Lost);
            run.db
                .batch_execute("ROLLBACK")
                .await
                .map_err(|error| error.to_string())?;
            Ok::<_, String>((reached, sessions?))
        };
        let (answer, crossing) = tokio::join!(exchange(&door, &request, &headers), lose);
        let (reached, committed_sessions) = crossing?;
        assert_eq!(answer.status, 503);
        assert_eq!(reached?, 1);
        assert_eq!(
            committed_sessions.len(),
            1,
            "registration preceded the claim"
        );
        assert_eq!(
            answer.json(),
            json!({"detail": "Active daemon lease required", "conversation_id": committed_sessions[0]})
        );
        assert_eq!(web_chat_sessions(run.db).await?, committed_sessions);
        let after: Value = run
            .db
            .query_one(
                "SELECT to_jsonb(t) FROM tasks t WHERE id = $1::text::uuid",
                &[&task_id],
            )
            .await
            .map_err(|error| error.to_string())?
            .get(0);
        assert_eq!(after, before);
        assert!(frames.0.lock().expect("frame log").is_empty());
        Ok(())
    });
}

async fn web_chat_sessions(db: &Client) -> Result<Vec<String>, String> {
    db.query(
        "SELECT id::text FROM sessions WHERE session_type = 'web_chat' ORDER BY id",
        &[],
    )
    .await
    .map(|rows| rows.into_iter().map(|row| row.get(0)).collect())
    .map_err(|error| error.to_string())
}
