use super::*;
use gobby_core::postgres_pool::LockTarget;
use gobby_sessions::mutate::SessionLock;
use uuid::Uuid;

const BODY_LIMIT: usize = 2 * 1024 * 1024;

async fn post_bytes(door: &FrontDoor, operator: &str, bytes: Vec<u8>) -> (u16, Value) {
    let request = Request::builder()
        .method(Method::POST)
        .uri(PATHS[0])
        .header("host", HOST)
        .header("authorization", format!("Bearer {operator}"))
        .header("content-type", "application/json")
        .body(Body::from(bytes))
        .expect("HTTP fixture");
    let response = door
        .handle(request, PEER.parse().expect("fixture peer"), false)
        .await;
    let status = response.status().as_u16();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[test]
fn spawn_http_rejects_malformed_and_oversize_bodies_before_effects() {
    in_fresh_run(None, async |run| {
        let case = spawn_case("agents_http_spawn_web_chat");
        let raw = recording(&case.name);
        seed_recording(run, &case, &raw).await?;
        let family = Box::leak(Box::new(AgentsFamily::new()));
        let (_lease, receiver) = watch::channel(LeaseState::Active);
        let (door, frames, _) = spawn_door(run, family, receiver).await?;
        let before = write_state(run.db).await?;

        let (status, response) = post_bytes(&door, run.operator, br#"{"task_id":"#.to_vec()).await;
        assert_eq!(status, 422);
        assert_eq!(
            response,
            json!({"detail": [{"type": "json_invalid", "loc": ["body", 11],
                   "msg": "JSON decode error", "input": {}, "ctx": {"error": "Expecting value"}}]})
        );
        let mut large = raw["request"]["body"].clone();
        large["claim"] = json!(true);
        large["prompt"] = json!("x".repeat(BODY_LIMIT));
        let bytes = serde_json::to_vec(&large).map_err(|error| error.to_string())?;
        let (status, response) = post_bytes(&door, run.operator, bytes).await;
        assert_eq!(status, 413);
        assert_eq!(response, json!({"detail": "Request body too large"}));
        assert_eq!(write_state(run.db).await?, before);
        assert!(frames.0.lock().expect("frame log").is_empty());
        Ok(())
    });
}

async fn wait_for_first_web_chat(db: &Client) -> Result<Vec<String>, String> {
    tokio::time::timeout(Duration::from_secs(3), async {
        let mut probes = tokio::time::interval(Duration::from_millis(10));
        loop {
            probes.tick().await;
            let sessions = web_chat_sessions(db).await?;
            if !sessions.is_empty() {
                return Ok(sessions);
            }
        }
    })
    .await
    .map_err(|_| "first batch item never committed its session".to_owned())?
}

#[test]
fn spawn_http_web_chat_refuses_a_contended_machine_without_effects() {
    in_fresh_run(None, async |run| {
        let case = spawn_case("agents_http_spawn_web_chat");
        let raw = recording(&case.name);
        seed_recording(run, &case, &raw).await?;
        let family = Box::leak(Box::new(AgentsFamily::new()));
        let (_lease, receiver) = watch::channel(LeaseState::Active);
        let (door, frames, _) = spawn_door(run, family, receiver).await?;
        let before = write_state(run.db).await?;
        let headers = [bearer(run.operator)];
        let mut request = raw["request"].clone();
        request["body"]["claim"] = json!(true);
        run.db
            .batch_execute("BEGIN")
            .await
            .map_err(|error| error.to_string())?;
        run.db
            .query_one(
                "SELECT id FROM machines WHERE id = $1::text::uuid FOR NO KEY UPDATE",
                &[&MACHINE],
            )
            .await
            .map_err(|error| error.to_string())?;
        let answer =
            tokio::time::timeout(Duration::from_secs(3), exchange(&door, &request, &headers)).await;
        run.db
            .batch_execute("ROLLBACK")
            .await
            .map_err(|error| error.to_string())?;
        let answer = answer.map_err(|_| "web chat waited for the machine row".to_owned())?;
        assert_eq!(answer.status, 503);
        assert_eq!(
            answer.json(),
            json!({"detail": "Local machine or project is busy"})
        );
        assert_eq!(write_state(run.db).await?, before);
        assert!(frames.0.lock().expect("frame log").is_empty());
        Ok(())
    });
}

#[test]
fn spawn_http_batch_keeps_one_ingress_epoch_across_later_items() {
    in_fresh_run(None, async |run| {
        let first_case = spawn_case("agents_http_spawn_web_chat");
        let first = recording(&first_case.name);
        seed_recording(run, &first_case, &first).await?;
        let late_case = spawn_case("agents_http_batch_web_chat");
        let late = recording(&late_case.name);
        let seeded = seed_recording(run, &late_case, &late).await?;
        let project: Uuid = seeded.project_id.parse().expect("fixture project id");
        let keys = SessionLock::Sequence(project).keys();
        let family = Box::leak(Box::new(AgentsFamily::new()));
        let (_lease, receiver) = watch::channel(LeaseState::Active);
        let (door, frames, pool) = spawn_door(run, family, receiver).await?;
        let held = &keys[0];
        run.db
            .batch_execute("BEGIN")
            .await
            .map_err(|error| error.to_string())?;
        run.db
            .query_one("SELECT pg_advisory_xact_lock(hashtext($1))", &[held])
            .await
            .map_err(|error| error.to_string())?;
        let mut items = vec![first["request"]["body"].clone()];
        items.extend(vec![late["request"]["body"]["spawns"][0].clone(); 6]);
        let request = json!({"method": "POST", "path": PATHS[1], "body": {"spawns": items}});
        let headers = [bearer(run.operator)];
        let replace = async {
            let observed = wait_for_first_web_chat(run.db).await;
            let waiting = wait_for_blocked(run.db, 1).await;
            let deployment = gobby_core::grant::deployment_token(run.home);
            let next_epoch = seed::FENCING_EPOCH + 1;
            // The test changes the stored generation before releasing the sequence lock.
            // An item that wrongly captures a fresh fence can therefore commit under it.
            let replaced = run
                .db
                .execute(
                    "UPDATE deployment_runtime SET fencing_epoch = $1 WHERE deployment_token = $2",
                    &[&next_epoch, &deployment],
                )
                .await;
            pool.rebind_fence(WriteFence::new(&deployment, next_epoch));
            run.db
                .batch_execute("COMMIT")
                .await
                .map_err(|error| error.to_string())?;
            assert_eq!(replaced.map_err(|error| error.to_string())?, 1);
            Ok::<_, String>((observed?, waiting?))
        };
        let (answer, checkpoint) = tokio::join!(exchange(&door, &request, &headers), replace);
        assert_eq!(answer.status, 200);
        let (committed, waiting) = checkpoint?;
        assert_eq!(committed.len(), 1);
        assert!(waiting >= 1, "one late item was held inside admission");
        let answer = answer.json();
        assert_eq!(answer["succeeded"], 1);
        assert_eq!(answer["failed"], 6);
        let rows = answer["results"].as_array().expect("ordered batch results");
        assert_eq!(rows[0]["conversation_id"], committed[0]);
        for row in &rows[1..] {
            assert_eq!(
                row,
                &json!({"success": false, "error": "Active daemon lease required"})
            );
        }
        assert_eq!(web_chat_sessions(run.db).await?, committed);
        assert!(frames.0.lock().expect("frame log").is_empty());
        Ok(())
    });
}
