//! Recorded review-round behavior with synthetic principals and isolated PostgreSQL.

use std::os::unix::fs::{DirBuilderExt, symlink};
use std::process::Command;

use gobby_core::json::{Json, RAW_CANONICAL, dumps};

use super::*;

const TOOLS: &[(&str, bool, &[&str])] = &[
    (
        "prepare_plan_review_round",
        false,
        &["plan_path", "round_number"],
    ),
    ("get_plan_review_snapshot", true, &["evidence_id"]),
    (
        "bind_static_review_seats",
        false,
        &["evidence_id", "writer_session_id", "coordinator_session_id"],
    ),
    (
        "validate_plan_review_coverage",
        true,
        &[
            "evidence_id",
            "lane_results",
            "candidate_dispositions",
            "shadow_manifest_status",
        ],
    ),
    (
        "finalize_plan_review_evidence",
        false,
        &["evidence_id", "round_result"],
    ),
    ("expire_plan_review_evidence", false, &["evidence_id"]),
    (
        "checkpoint_plan_review_lesson_mint",
        false,
        &["evidence_id", "status", "detail"],
    ),
    ("verify_plan_unchanged", true, &["evidence_id", "plan_path"]),
];

#[test]
fn review_rounds_publish_the_recorded_surface_without_flipping_routes() -> Result<()> {
    let registry = registry(pool("postgresql://test@127.0.0.1:1/test")?)?;
    let routing = BackendTable::compiled_default(&registry);
    let listing = recording("list_tools_gobby_plans")?;
    let recorded = listing["response"]["result"]["structuredContent"]["tools"]
        .as_array()
        .context("recorded listing")?;
    for (name, read_only, required) in TOOLS {
        let entry = registry.tool(SERVER, name).with_context(|| *name)?;
        assert_eq!(routing.backend(SERVER, name), Backend::Proxy, "{name}");
        assert_eq!(entry.read_only(), *read_only, "{name}");
        assert_eq!(entry.input_schema()["type"], "object", "{name}");
        assert_eq!(entry.input_schema()["required"], json!(required), "{name}");
        assert!(recorded.iter().any(|tool| tool["name"] == *name), "{name}");
    }
    Ok(())
}

struct ReviewFixture {
    checkout: Fixture,
    participants: [String; 3],
}

impl ReviewFixture {
    fn create(hub: &Hub) -> Result<Self> {
        Self::create_with_session(hub, None)
    }

    fn create_with_session(hub: &Hub, session: Option<Uuid>) -> Result<Self> {
        let sample = recording("get_plan_review_snapshot_ok")?;
        let file = sample["seed"]
            .as_array()
            .context("snapshot seed")?
            .iter()
            .find(|step| step.get("file").is_some())
            .context("recorded plan file")?;
        let project = Uuid::new_v4().to_string();
        let seed = json!({
            "name": format!("review-fixture-{project}"),
            "fixture_session_id": session,
            "seed": [file]
        });
        let checkout = Fixture::seed(&hub.harness, &project, &seed)?;
        let reviewer = checkout.context.session_id.clone().context("reviewer")?;
        let participants = [
            reviewer,
            Uuid::new_v4().to_string(),
            Uuid::new_v4().to_string(),
        ];
        let root = checkout.root().canonicalize()?;
        let root = root.to_str().context("checkout root")?;
        for session in &participants[1..] {
            hub.harness.execute(
                "INSERT INTO sessions
                 (id, external_id, machine_id, source, project_id, status, workspace_path)
                 VALUES ($1::text::uuid, $1, $2::text::uuid, 'codex', $3::text::uuid, 'active', $4)",
                &[session, &SEED_MACHINE_ID, &project, &root],
            );
        }
        let task = Uuid::new_v4().to_string();
        hub.harness.execute(
            "INSERT INTO tasks
             (id, project_id, title, priority, task_type, review_status, category, seq_num, path_cache)
             VALUES ($1::text::uuid, $2::text::uuid, 'Synthetic plan root',
                     2, 'epic', 'pending', 'code', 1, '1')",
            &[&task, &project],
        );
        Ok(Self {
            checkout,
            participants,
        })
    }

    fn context(&self, participant: usize) -> ToolContext {
        let mut context = self.checkout.context.clone();
        let session = self.participants[participant].clone();
        if let Some(ToolCaller::Session { session_id, .. }) = &mut context.caller {
            *session_id = session.clone();
        }
        context.session_id = Some(session);
        context
    }

    fn project(&self) -> &str {
        self.checkout.context.project_id.as_deref().unwrap()
    }

    fn plan(&self) -> PathBuf {
        self.checkout.root().join(FILE)
    }

    fn call(
        &self,
        hub: &Hub,
        registry: &ToolRegistry,
        participant: usize,
        tool: &str,
        arguments: Value,
    ) -> Result<Value> {
        Ok(hub.runtime.block_on(registry.call(
            SERVER,
            tool,
            self.context(participant),
            arguments,
        ))?)
    }

    fn prepare(&self, hub: &Hub, registry: &ToolRegistry) -> Result<Value> {
        self.call(
            hub,
            registry,
            0,
            "prepare_plan_review_round",
            json!({"plan_path": FILE, "round_number": 2}),
        )
    }

    fn binding(&self, evidence: &Value) -> Value {
        json!({
            "evidence_id": evidence,
            "writer_session_id": self.participants[1],
            "coordinator_session_id": self.participants[2]
        })
    }

    fn rows(&self, hub: &Hub) -> Vec<Value> {
        hub.harness
            .query(
                "SELECT to_jsonb(evidence)::text FROM plan_review_evidence evidence
                 WHERE project_id = $1::text::uuid ORDER BY evidence_id",
                &[&self.project()],
            )
            .iter()
            .map(|row| serde_json::from_str(row.get::<_, &str>(0)).unwrap())
            .collect()
    }
}

fn checkpoint(evidence: &str, reviewer: &str, hash: &Value, result: &Value) -> Result<Vec<u8>> {
    let payload = json!({
        "evidence_id": evidence,
        "round_number": 2,
        "plan_hash": hash,
        "session_id": reviewer,
        "round_result": result
    });
    let body = dumps(&Json::from(&payload), RAW_CANONICAL)
        .map_err(|error| anyhow::anyhow!("encode fixture checkpoint: {error:?}"))?;
    let mut text = b"\n\n**Round 2** `kind: verification`\n\n- verdict: needs_review\n\n```json plan-review-round\n".to_vec();
    text.extend(body.as_bytes());
    text.extend(b"\n```\n");
    Ok(text)
}

fn recorded_start(hub: &Hub, fixture: &ReviewFixture, case: &Value, args: &Value) -> Result<()> {
    let steps = case["seed"].as_array().context("recorded seed")?;
    let requested = case["invocation"]["tool"].as_str().context("tool name")?;
    let called = |name: &str| {
        steps.iter().any(|step| {
            step["http"]["path"]
                .as_str()
                .is_some_and(|path| path.rsplit('/').next() == Some(name))
        })
    };
    if !called("prepare_plan_review_round") {
        return Ok(());
    }
    let bound = called("bind_static_review_seats");
    let evidence = args["evidence_id"].as_str().context("recorded evidence")?;
    let captured = recording("get_plan_review_snapshot_ok")?;
    let expected = &captured["response"]["result"];
    let append = steps.iter().find_map(|step| {
        let http = &step["http"];
        (http["path"].as_str()?.rsplit('/').next() == Some("append_plan_changelog_round"))
            .then_some(&http["body"]["round_result"])
    });
    let mut sections = expected["sections"]
        .as_array()
        .context("recorded sections")?
        .clone();
    let plan = fixture.plan().canonicalize()?;
    let path = plan.to_str().context("plan path")?;
    let snapshot = if append.is_some() {
        let text = steps
            .iter()
            .find_map(|step| step["file"]["text"].as_str())
            .context("recorded pre-checkpoint plan")?;
        let deliverable = text.find("### 1.1 ").context("recorded deliverable")?;
        let verification = text
            .find("## V1 ")
            .context("recorded verification section")?;
        sections[2]["section_hash"] = json!(format!(
            "{:x}",
            Sha256::digest(&text.as_bytes()[deliverable..verification])
        ));
        sections.push(json!({
            "section_id": "V1",
            "section_hash": format!("{:x}", Sha256::digest(&text.as_bytes()[verification..]))
        }));
        text.as_bytes().to_vec()
    } else {
        let snapshot = fs::read(&plan)?;
        let text = std::str::from_utf8(&snapshot)?;
        let deliverable = text.find("### 1.1 ").context("recorded deliverable")?;
        sections[2]["section_hash"] =
            json!(format!("{:x}", Sha256::digest(&snapshot[deliverable..])));
        snapshot
    };
    let hash = format!("{:x}", Sha256::digest(&snapshot));
    let sections = json!(sections).to_string();
    let reviewer = &fixture.participants[0];
    let writer = bound.then_some(fixture.participants[1].as_str());
    let coordinator = bound.then_some(fixture.participants[2].as_str());
    hub.harness.execute(
        "INSERT INTO plan_review_evidence
         (evidence_id, project_id, plan_path, source_plan_path, plan_hash,
          section_manifest, snapshot, round_number, session_id,
          static_writer_session_id, static_coordinator_session_id, lease_expires_at)
         VALUES ($1::text::uuid, $2::text::uuid, $3, $4, $5, $6::text::jsonb, $7, 2,
                 $8::text::uuid, $9::text::uuid, $10::text::uuid,
                 CASE WHEN $9 IS NULL THEN now() + interval '1 hour' END)",
        &[
            &evidence,
            &fixture.project(),
            &FILE,
            &path,
            &hash,
            &sections,
            &snapshot,
            reviewer,
            &writer,
            &coordinator,
        ],
    );
    if let Some(result) = append {
        let mut with_checkpoint = std::str::from_utf8(&snapshot)?
            .trim_end()
            .as_bytes()
            .to_vec();
        with_checkpoint.extend(checkpoint(evidence, reviewer, &json!(hash), result)?);
        fs::write(plan, with_checkpoint)?;
    }
    if requested == "apply_plan_review_repairs" {
        let result = append.context("recorded rejection checkpoint")?.to_string();
        hub.harness.execute(
            "UPDATE plan_review_evidence SET finalized_at = now(), round_result = $2::text::jsonb
             WHERE evidence_id = $1::text::uuid",
            &[&evidence, &result],
        );
    }
    if requested == "checkpoint_plan_review_lesson_mint" {
        hub.harness.execute(
            "UPDATE plan_review_evidence
             SET finalized_at = now(), approved_at = now(),
                 round_result = '{\"verdict\": \"approved\", \"findings\": []}'::jsonb,
                 approval_result = '{\"verdict\": \"approved\", \"findings\": []}'::jsonb,
                 lesson_mint_status = 'pending'
             WHERE evidence_id = $1::text::uuid",
            &[&evidence],
        );
    }
    Ok(())
}

#[path = "review_manifests.rs"]
mod review_manifests;

#[test]
fn review_rounds_list_recent_own_project_evidence() -> Result<()> {
    let hub = Hub::open()?;
    let registry = hub.registry(2, false)?;
    let own = ReviewFixture::create(&hub)?;
    let other = ReviewFixture::create(&hub)?;
    let initial = own.prepare(&hub, &registry)?;
    let expired = initial["evidence_id"]
        .as_str()
        .context("initial evidence")?;
    let expiry = own.call(
        &hub,
        &registry,
        0,
        "expire_plan_review_evidence",
        json!({"evidence_id": expired, "spawn_failed": true}),
    )?;
    assert_eq!(expiry["ok"], true, "{expiry}");
    let current = own.call(
        &hub,
        &registry,
        0,
        "prepare_plan_review_round",
        json!({"plan_path": FILE, "round_number": 3}),
    )?;
    let current = current["evidence_id"]
        .as_str()
        .context("current evidence")?;
    let foreign = other.prepare(&hub, &registry)?;
    assert_eq!(foreign["ok"], true, "{foreign}");
    let list = |args| own.call(&hub, &registry, 0, "list_plan_review_evidence", args);

    let recent = list(json!({}))?;
    let rows = recent["evidence"]
        .as_array()
        .context("recent evidence rows")?;
    assert_eq!(rows.len(), 2, "{recent}");
    assert_eq!(rows[0]["evidence_id"], current);
    assert_eq!(rows[1]["evidence_id"], expired);
    assert!(rows[0].get("snapshot").is_none());
    assert_eq!(list(json!({"limit": 1}))?["evidence"], json!([rows[0]]));
    assert_eq!(
        list(json!({"plan_path": own.plan(), "live": true}))?["evidence"],
        json!([rows[0]])
    );
    let unmatched = own.plan().with_file_name("unmatched.md");
    fs::copy(own.plan(), &unmatched)?;
    assert_eq!(
        list(json!({"plan_path": unmatched}))?["evidence"],
        json!([])
    );
    hub.harness.teardown();
    Ok(())
}

#[test]
fn review_rounds_replay_python_replies_and_row_effects() -> Result<()> {
    let hub = Hub::open()?;
    let registry = hub.registry(2, false)?;
    for suffix in [
        "prepare_plan_review_round_outside_root",
        "prepare_plan_review_round_symlinked_path",
        "get_plan_review_snapshot_ok",
        "get_plan_review_snapshot_refused",
        "bind_static_review_seats_ok",
        "bind_static_review_seats_refused",
        "validate_plan_review_coverage_ok",
        "validate_plan_review_coverage_refused",
        "finalize_plan_review_evidence_ok",
        "finalize_plan_review_evidence_refused",
        "expire_plan_review_evidence_ok",
        "expire_plan_review_evidence_refused",
        "checkpoint_plan_review_lesson_mint_ok",
        "checkpoint_plan_review_lesson_mint_refused",
        "verify_plan_unchanged_ok",
        "verify_plan_unchanged_refused",
    ] {
        replay_recording(&hub, &registry, suffix).with_context(|| suffix.to_owned())?;
    }
    hub.harness.teardown();
    Ok(())
}

fn replay_recording(hub: &Hub, registry: &ToolRegistry, suffix: &str) -> Result<()> {
    let fixture = ReviewFixture::create(hub)?;
    let case = recording(suffix)?;
    let tool = case["invocation"]["tool"].as_str().context("tool name")?;
    let participant = usize::from(case["credential"] == "session:beta");
    let mut args = case["invocation"]["arguments"].clone();
    let mut expected = case["response"]
        .get("result")
        .unwrap_or(&case["response"])
        .clone();
    if let Some(path) = args["plan_path"].as_str() {
        let root = fixture.checkout.root().canonicalize()?;
        let root = root.to_str().context("checkout root")?;
        args["plan_path"] = json!(path.replace("@checkout@", root));
    }
    if tool == "prepare_plan_review_round" {
        args["project"] = json!(fixture.project());
        if suffix.ends_with("symlinked_path") {
            symlink(fixture.plan(), args["plan_path"].as_str().context("link")?)?;
        }
    }
    if tool == "bind_static_review_seats" {
        args = fixture.binding(&args["evidence_id"]);
        if expected["ok"] == true {
            expected["reviewer_session_id"] = json!(fixture.participants[0]);
            expected["writer_session_id"] = json!(fixture.participants[1]);
            expected["coordinator_session_id"] = json!(fixture.participants[2]);
        }
    }
    recorded_start(hub, &fixture, &case, &args)?;
    let before = fixture.rows(hub);
    let reply = fixture.call(hub, registry, participant, tool, args);
    if suffix == "validate_plan_review_coverage_refused" {
        assert_eq!(expected["error"], "evidence_not_found");
        let error = reply.expect_err("archived coverage arguments must be refused");
        assert!(
            matches!(
                error.downcast_ref::<ToolError>(),
                Some(ToolError::InvalidArguments(message))
                    if message.contains("section_ids_checked")
                        && message.contains("cross_lane_interaction_complete")
                        && message.contains("routing_decisions")
            ),
            "{error}"
        );
        assert_eq!(fixture.rows(hub), before, "{suffix}");
        return Ok(());
    }
    let mut actual = reply?;
    if expected["ok"] == false {
        expected.as_object_mut().unwrap().remove("success");
    }
    compare_reply(&expected, &mut actual)?;
    assert_eq!(actual, expected, "{suffix}");
    let after = fixture.rows(hub);
    assert_eq!(before.len(), after.len(), "{suffix}");
    if expected["ok"] == false {
        assert_eq!(before, after, "{suffix}");
        return Ok(());
    }
    match tool {
        "finalize_plan_review_evidence" => {
            assert!(after[0]["finalized_at"].is_string());
            assert_eq!(after[0]["round_result"], expected["round_result"]);
        }
        "expire_plan_review_evidence" => {
            assert!(after[0]["expired_at"].is_string());
        }
        "checkpoint_plan_review_lesson_mint" => {
            assert_eq!(
                after[0]["lesson_mint_status"],
                expected["lesson_mint_status"]
            );
            assert_eq!(
                after[0]["lesson_mint_detail"],
                expected["lesson_mint_detail"]
            );
        }
        "bind_static_review_seats" => {
            assert_eq!(
                after[0]["static_writer_session_id"],
                fixture.participants[1]
            );
            assert_eq!(
                after[0]["static_coordinator_session_id"],
                fixture.participants[2]
            );
        }
        _ => assert_eq!(before, after, "{suffix}"),
    }
    Ok(())
}

#[test]
fn stage_bound_round_prepares_without_granting_a_reviewer_seat() -> Result<()> {
    let hub = Hub::open()?;
    let fixture = ReviewFixture::create(&hub)?;
    let registry = hub.registry(2, false)?;
    let task: String = hub
        .harness
        .query(
            "SELECT id::text FROM tasks WHERE project_id = $1::text::uuid AND seq_num = 1",
            &[&fixture.project()],
        )
        .first()
        .context("synthetic root task")?
        .get(0);
    let args = json!({
        "plan_path": fixture.plan(),
        "round_number": 1,
        "task_id": task,
        "stage": "review",
    });
    let prepared = fixture.call(
        &hub,
        &registry,
        0,
        "prepare_plan_review_round",
        args.clone(),
    )?;
    assert_eq!(prepared["ok"], true, "{prepared}");
    assert_eq!(
        fixture.call(&hub, &registry, 0, "prepare_plan_review_round", args)?,
        prepared
    );
    let initial = fixture.rows(&hub);
    assert_eq!(initial.len(), 1);
    assert_eq!(initial[0]["evidence_id"], prepared["evidence_id"]);
    assert_eq!(initial[0]["task_id"], task);
    assert_eq!(initial[0]["stage"], "review");
    assert!(initial[0]["session_id"].is_null());

    let mut finalize =
        recording("finalize_plan_review_evidence_ok")?["invocation"]["arguments"].clone();
    finalize["evidence_id"] = prepared["evidence_id"].clone();
    let refused = fixture.call(
        &hub,
        &registry,
        0,
        "finalize_plan_review_evidence",
        finalize,
    )?;
    assert_eq!(refused["error"], "binding_pending", "{refused}");
    assert_eq!(fixture.rows(&hub), initial);
    hub.harness.teardown();
    Ok(())
}

#[test]
fn review_prepare_validates_with_one_database_connection() -> Result<()> {
    let hub = Hub::open()?;
    let fixture = ReviewFixture::create(&hub)?;
    let pool = Pool::build(
        hub.harness.database_url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-review-prepare-single-connection".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?
    .with_fence(WriteFence::new(TOKEN, 2));
    let occupied_slot = hub.runtime.block_on(pool.get())?;
    let registry = registry(pool)?;
    let prepared = fixture.prepare(&hub, &registry)?;
    drop(occupied_slot);
    assert_eq!(prepared["ok"], true, "{prepared}");
    let rows = fixture.rows(&hub);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["evidence_id"], prepared["evidence_id"]);
    hub.harness.teardown();
    Ok(())
}

#[test]
fn review_prepare_refuses_plan_bytes_changed_before_publication() -> Result<()> {
    let hub = Hub::open()?;
    let fixture = ReviewFixture::create(&hub)?;
    let registry = hub.registry(2, false)?;
    let lock_pool = pool(hub.harness.database_url())?;
    let plan = fixture.plan();
    let original = fs::read(&plan)?;
    let mut changed = original.clone();
    changed.extend_from_slice(b"\n<!-- Synthetic edit before publication -->\n");
    let key = format!("plan_review_evidence:{}:{FILE}", fixture.project());
    let lock_held = tokio::sync::Notify::new();

    let answer = hub.runtime.block_on(async {
        let edit = lock_pool.transaction(None, async |tx| {
            tx.query_one("SELECT pg_advisory_xact_lock(hashtext($1))", &[&key])
                .await?;
            lock_held.notify_one();
            loop {
                let waiter: bool = tx
                    .query_one(
                        "SELECT EXISTS (
                             SELECT 1 FROM pg_locks
                             WHERE locktype = 'advisory' AND NOT granted
                               AND pg_backend_pid() = ANY(pg_blocking_pids(pid))
                         )",
                        &[],
                    )
                    .await?
                    .get(0);
                if waiter {
                    break;
                }
                tokio::task::yield_now().await;
            }
            fs::write(&plan, &changed)?;
            Ok::<_, anyhow::Error>(())
        });
        let prepare = async {
            lock_held.notified().await;
            registry
                .call(
                    SERVER,
                    "prepare_plan_review_round",
                    fixture.context(0),
                    json!({"plan_path": FILE, "round_number": 2}),
                )
                .await
        };
        let (edit, prepare) = tokio::time::timeout(Duration::from_secs(8), async {
            tokio::join!(edit, prepare)
        })
        .await
        .context("observe prepare waiting on the plan lock")?;
        edit.map_err(|error| anyhow::anyhow!("edit synthetic plan while prepare waits: {error}"))?;
        Ok::<_, anyhow::Error>(prepare?)
    })?;
    assert_eq!(answer["error"], "invalid_plan_path", "{answer}");
    assert_eq!(fs::read(&plan)?, changed);
    assert!(fixture.rows(&hub).is_empty());

    fs::write(plan, original)?;
    let retry = fixture.prepare(&hub, &registry)?;
    assert_eq!(retry["ok"], true, "{retry}");
    assert_eq!(fixture.rows(&hub).len(), 1);
    hub.harness.teardown();
    Ok(())
}

#[test]
fn review_write_serializes_with_live_authority_after_the_plan_lock() -> Result<()> {
    let hub = Hub::open()?;
    let registry = hub.registry(2, false)?;
    let lock_pool = pool(hub.harness.database_url())?;
    for (authority_lock, authority) in [
        (
            "SELECT id FROM sessions WHERE id = $1::text::uuid FOR UPDATE",
            "session",
        ),
        (
            "SELECT id FROM machines WHERE id = $1::text::uuid FOR UPDATE",
            "machine",
        ),
    ] {
        let fixture = ReviewFixture::create(&hub)?;
        let prepared = fixture.prepare(&hub, &registry)?;
        assert_eq!(prepared["ok"], true, "{prepared}");
        let key = format!("plan_review_evidence:{}:{FILE}", fixture.project());
        let authority_id = if authority == "session" {
            fixture.participants[0].as_str()
        } else {
            SEED_MACHINE_ID
        };
        let lock_held = tokio::sync::Notify::new();
        let reply = hub.runtime.block_on(async {
            let hold = lock_pool.transaction(None, async |tx| {
                tx.query_one("SELECT pg_advisory_lock(hashtext($1))", &[&key])
                    .await?;
                lock_held.notify_one();
                for advisory in [true, false] {
                    loop {
                        let waiter: bool = tx
                            .query_one(
                                "SELECT EXISTS (
                                     SELECT 1 FROM pg_locks WHERE NOT granted
                                       AND (locktype = 'advisory') = $1
                                       AND pg_backend_pid() = ANY(pg_blocking_pids(pid))
                                 )",
                                &[&advisory],
                            )
                            .await?
                            .get(0);
                        if waiter {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                    if advisory {
                        tx.query_one(authority_lock, &[&authority_id]).await?;
                        tx.query_one("SELECT pg_advisory_unlock(hashtext($1))", &[&key])
                            .await?;
                    }
                }
                Ok::<_, anyhow::Error>(())
            });
            let expire = async {
                lock_held.notified().await;
                registry
                    .call(
                        SERVER,
                        "expire_plan_review_evidence",
                        fixture.context(0),
                        json!({"evidence_id": prepared["evidence_id"], "spawn_failed": true}),
                    )
                    .await
            };
            tokio::time::timeout(Duration::from_secs(8), async {
                tokio::pin!(hold, expire);
                tokio::select! {
                    biased;
                    result = &mut hold => {
                        result.map_err(|error| {
                            anyhow::anyhow!("hold live {authority} authority: {error}")
                        })?;
                    }
                    result = &mut expire => {
                        anyhow::bail!("review write finished before the {authority} wait: {result:?}");
                    }
                }
                Ok::<_, anyhow::Error>(expire.await?)
            })
            .await
            .with_context(|| format!("observe the plan wait followed by the {authority} row wait"))?
        })?;
        assert_eq!(reply["ok"], true, "{reply}");
        assert!(fixture.rows(&hub)[0]["expired_at"].is_string());
    }
    hub.harness.teardown();
    Ok(())
}

#[test]
fn review_coverage_preserves_missing_and_oversized_citation_refusals() -> Result<()> {
    let hub = Hub::open()?;
    let fixture = ReviewFixture::create(&hub)?;
    let registry = hub.registry(2, false)?;
    let case = recording("validate_plan_review_coverage_ok")?;
    let mut args = case["invocation"]["arguments"].clone();
    recorded_start(&hub, &fixture, &case, &args)?;
    let before = fixture.rows(&hub);
    let source = "synthetic-citation.md";
    for lane in args["lane_results"]
        .as_array_mut()
        .context("review lanes")?
    {
        lane["source_citations"][0]["path"] = json!(source);
    }
    let tool = "validate_plan_review_coverage";
    let missing = fixture.call(&hub, &registry, 0, tool, args.clone())?;
    assert_eq!(missing["error"], "source_drift", "{missing}");
    assert_eq!(fixture.rows(&hub), before);

    fs::File::create(fixture.checkout.root().join(source))?
        .set_len(gobby_plans::guarded_files::MAX_CHECKOUT_SOURCE_BYTES + 1)?;
    let oversized = fixture.call(&hub, &registry, 0, tool, args)?;
    assert_eq!(oversized["error"], "invalid_source_path", "{oversized}");
    assert_eq!(fixture.rows(&hub), before);
    hub.harness.teardown();
    Ok(())
}

#[test]
fn review_rounds_create_an_immutable_snapshot_and_bind_explicit_participants() -> Result<()> {
    let hub = Hub::open()?;
    let fixture = ReviewFixture::create(&hub)?;
    let registry = hub.registry(2, false)?;
    let original = fs::read_to_string(fixture.plan())?;
    let prepared = fixture.prepare(&hub, &registry)?;
    assert_eq!(prepared["ok"], true, "{prepared}");
    assert_eq!(fixture.prepare(&hub, &registry)?, prepared);
    let evidence = &prepared["evidence_id"];
    assert!(evidence.is_string(), "{prepared}");
    let initial = fixture.rows(&hub);
    assert_eq!(initial.len(), 1);
    assert_eq!(initial[0]["session_id"], fixture.participants[0]);
    assert!(initial[0]["static_writer_session_id"].is_null());
    assert!(initial[0]["static_coordinator_session_id"].is_null());
    assert_eq!(
        initial[0]["plan_hash"],
        format!("{:x}", Sha256::digest(original.as_bytes()))
    );
    for (writer, coordinator) in [
        (
            fixture.participants[0].clone(),
            fixture.participants[2].clone(),
        ),
        (Uuid::new_v4().to_string(), fixture.participants[2].clone()),
    ] {
        let reply = fixture.call(
            &hub,
            &registry,
            0,
            "bind_static_review_seats",
            json!({"evidence_id": evidence, "writer_session_id": writer, "coordinator_session_id": coordinator}),
        )?;
        assert_eq!(reply["error"], "invalid_seats", "{reply}");
        assert_eq!(fixture.rows(&hub), initial);
    }
    let bound = fixture.call(
        &hub,
        &registry,
        0,
        "bind_static_review_seats",
        fixture.binding(evidence),
    )?;
    assert_eq!(bound["ok"], true, "{bound}");
    assert_eq!(bound["reviewer_session_id"], fixture.participants[0]);
    assert_eq!(bound["writer_session_id"], fixture.participants[1]);
    assert_eq!(bound["coordinator_session_id"], fixture.participants[2]);
    assert_eq!(
        fixture.call(
            &hub,
            &registry,
            0,
            "bind_static_review_seats",
            fixture.binding(evidence)
        )?,
        bound
    );
    let stored = fixture.rows(&hub);
    assert_eq!(
        stored[0]["static_writer_session_id"],
        fixture.participants[1]
    );
    assert_eq!(
        stored[0]["static_coordinator_session_id"],
        fixture.participants[2]
    );
    assert!(stored[0]["lease_expires_at"].is_null());
    assert_eq!(stored[0]["plan_hash"], initial[0]["plan_hash"]);
    assert_eq!(stored[0]["snapshot"], initial[0]["snapshot"]);
    let live_attempt = fixture.prepare(&hub, &registry)?;
    assert_eq!(
        live_attempt["error"], "review_round_active",
        "{live_attempt}"
    );
    assert_eq!(fixture.rows(&hub), stored);
    fs::write(
        fixture.plan(),
        format!("{original}\nChanged after capture.\n"),
    )?;
    let snapshot = fixture.call(
        &hub,
        &registry,
        0,
        "get_plan_review_snapshot",
        json!({"evidence_id": evidence}),
    )?;
    assert_eq!(snapshot["snapshot"], original);
    assert_eq!(snapshot["plan_hash"], initial[0]["plan_hash"]);
    assert_eq!(fixture.rows(&hub), stored);
    let probe = Command::new("uv")
        .args([
            "run",
            "--no-sync",
            "python",
            "-I",
            "-c",
            "import json, os, sys
from gobby.plans.review_evidence_store import PlanReviewEvidenceStore
from gobby.storage.hub.postgres import PostgresHubDatabase
hub = PostgresHubDatabase(os.environ['DATABASE_URL'])
try:
    row = PlanReviewEvidenceStore(hub).require(sys.argv[1])
    print(json.dumps({'hash': row.plan_hash, 'snapshot': row.snapshot.decode(),
        'reviewer': row.session_id, 'writer': row.static_writer_session_id,
        'coordinator': row.static_coordinator_session_id, 'stage': row.stage,
        'task': row.task_id, 'lease_cleared': row.lease_expires_at is None}))
finally:
    hub.close()",
            evidence.as_str().context("evidence UUID")?,
        ])
        .env("DATABASE_URL", hub.harness.database_url())
        .env("GOBBY_TEST_PROTECT", "1")
        .output()?;
    assert!(
        probe.status.success(),
        "Python evidence read failed: {}",
        probe.status
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&probe.stdout)?,
        json!({
            "hash": snapshot["plan_hash"], "snapshot": original,
            "reviewer": fixture.participants[0], "writer": fixture.participants[1],
            "coordinator": fixture.participants[2], "stage": null, "task": null,
            "lease_cleared": true
        })
    );
    hub.harness.teardown();
    Ok(())
}

#[test]
fn review_rounds_refuse_unsafe_or_invalid_capture_without_writing() -> Result<()> {
    let hub = Hub::open()?;
    let fixture = ReviewFixture::create(&hub)?;
    let registry = hub.registry(2, false)?;
    let original = fs::read(fixture.plan())?;
    let victim = fixture.checkout.root().join("outside.md");
    fs::write(&victim, &original)?;
    let link = fixture.checkout.root().join(".gobby/plans/link.md");
    symlink(&victim, &link)?;
    for path in [&victim, &link] {
        let reply = fixture.call(
            &hub,
            &registry,
            0,
            "prepare_plan_review_round",
            json!({"plan_path": path, "round_number": 2}),
        )?;
        assert_eq!(reply["error"], "invalid_plan_path", "{reply}");
        assert!(fixture.rows(&hub).is_empty());
    }
    let substitution = fixture.call(
        &hub,
        &registry,
        0,
        "prepare_plan_review_round",
        json!({"plan_path": FILE, "round_number": 2, "session_id": fixture.participants[1]}),
    )?;
    assert_eq!(substitution["error"], "unauthorized_seat", "{substitution}");
    assert!(fixture.rows(&hub).is_empty());
    let recovery = fixture
        .checkout
        .root()
        .join(".gobby/.project-update-recovery");
    fs::DirBuilder::new().mode(0o700).create(&recovery)?;
    fs::write(recovery.join("pending"), b"interrupted metadata update")?;
    let pending = fixture.prepare(&hub, &registry)?;
    assert_refused(&pending, "pending project recovery");
    assert!(fixture.rows(&hub).is_empty());
    assert_eq!(fs::read(fixture.plan())?, original);
    fs::remove_file(recovery.join("pending"))?;
    fs::remove_dir(recovery)?;
    fs::write(
        fixture.plan(),
        "## Missing contract metadata and deliverables\n",
    )?;
    let invalid = fixture.prepare(&hub, &registry)?;
    assert_eq!(invalid["error"], "plan_validation_failed", "{invalid}");
    assert!(fixture.rows(&hub).is_empty());
    assert_eq!(fs::read(&victim)?, original);
    hub.harness.teardown();
    Ok(())
}

#[test]
fn review_rounds_foreign_evidence_is_indistinguishable_from_unknown() -> Result<()> {
    let hub = Hub::open()?;
    let fixture = ReviewFixture::create(&hub)?;
    let foreign = ReviewFixture::create(&hub)?;
    let registry = hub.registry(2, false)?;
    let denied = foreign.call(
        &hub,
        &registry,
        0,
        "prepare_plan_review_round",
        json!({"plan_path": FILE, "round_number": 2, "project": fixture.project()}),
    )?;
    assert_refused(&denied, "foreign project capture");
    assert!(fixture.rows(&hub).is_empty());
    assert!(foreign.rows(&hub).is_empty());
    let captured = fixture.prepare(&hub, &registry)?;
    assert_eq!(captured["ok"], true, "{captured}");
    let untouched = fixture.rows(&hub);
    let row = &captured["evidence_id"];
    let absent = json!(Uuid::new_v4());
    for (tool, extra) in [
        ("get_plan_review_snapshot", json!({})),
        ("verify_plan_unchanged", json!({"plan_path": FILE})),
        ("expire_plan_review_evidence", json!({"spawn_failed": true})),
        ("bind_static_review_seats", foreign.binding(row)),
        (
            "finalize_plan_review_evidence",
            recording("finalize_plan_review_evidence_ok")?["invocation"]["arguments"].clone(),
        ),
        (
            "validate_plan_review_coverage",
            recording("validate_plan_review_coverage_ok")?["invocation"]["arguments"].clone(),
        ),
        (
            "checkpoint_plan_review_lesson_mint",
            json!({"status": "none", "detail": {}}),
        ),
    ] {
        let mut unknown_args = extra.clone();
        unknown_args["evidence_id"] = absent.clone();
        let mut foreign_args = extra;
        foreign_args["evidence_id"] = row.clone();
        let missing_reply = foreign.call(&hub, &registry, 0, tool, unknown_args)?;
        let foreign_reply = foreign.call(&hub, &registry, 0, tool, foreign_args)?;
        assert_eq!(missing_reply["error"], "evidence_not_found", "{tool}");
        assert_eq!(foreign_reply, missing_reply, "{tool}");
        assert_eq!(fixture.rows(&hub), untouched, "{tool}");
        assert!(foreign.rows(&hub).is_empty(), "{tool}");
    }
    let foreign_binding = fixture.call(
        &hub,
        &registry,
        0,
        "bind_static_review_seats",
        json!({
            "evidence_id": row, "writer_session_id": foreign.participants[1],
            "coordinator_session_id": fixture.participants[2]
        }),
    )?;
    assert_eq!(
        foreign_binding["error"], "invalid_seats",
        "{foreign_binding}"
    );
    assert_eq!(fixture.rows(&hub), untouched);
    hub.harness.execute(
        "UPDATE sessions SET status = 'completed' WHERE id = $1::text::uuid",
        &[&fixture.participants[1]],
    );
    let ended = fixture.call(
        &hub,
        &registry,
        0,
        "bind_static_review_seats",
        fixture.binding(row),
    )?;
    assert_eq!(ended["error"], "invalid_seats", "{ended}");
    assert_eq!(fixture.rows(&hub), untouched);
    hub.harness.teardown();
    Ok(())
}

#[test]
fn review_rounds_fenced_finalization_retries_without_rewriting_evidence() -> Result<()> {
    let hub = Hub::open()?;
    let fixture = ReviewFixture::create(&hub)?;
    let case = recording("finalize_plan_review_evidence_ok")?;
    let args = case["invocation"]["arguments"].clone();
    recorded_start(&hub, &fixture, &case, &args)?;
    let before = fixture.rows(&hub);
    let file = fs::read_to_string(fixture.plan())?;
    let registry = hub.registry(2, false)?;
    let writer = fixture.call(
        &hub,
        &registry,
        1,
        "finalize_plan_review_evidence",
        args.clone(),
    )?;
    assert_eq!(writer["error"], "unauthorized_seat", "{writer}");
    fs::write(fixture.plan(), file.replacen("Body.", "Edited body.", 1))?;
    let stale = fixture.call(
        &hub,
        &registry,
        0,
        "finalize_plan_review_evidence",
        args.clone(),
    )?;
    assert_eq!(stale["error"], "stale_plan_evidence", "{stale}");
    assert_eq!(fixture.rows(&hub), before);
    fs::write(fixture.plan(), &file)?;
    let revoked = hub.registry(2, true)?;
    match fixture.call(
        &hub,
        &revoked,
        0,
        "finalize_plan_review_evidence",
        args.clone(),
    ) {
        Ok(reply) => assert_refused(&reply, "revoked finalization lease"),
        Err(error)
            if matches!(
                error.downcast_ref::<ToolError>(),
                Some(ToolError::Failed { .. })
            ) => {}
        Err(error) => return Err(error),
    }
    assert_eq!(fixture.rows(&hub), before);
    let (left, right) = hub.runtime.block_on(async {
        tokio::join!(
            registry.call(
                SERVER,
                "finalize_plan_review_evidence",
                fixture.context(0),
                args.clone()
            ),
            registry.call(
                SERVER,
                "finalize_plan_review_evidence",
                fixture.context(0),
                args.clone()
            ),
        )
    });
    let left = left?;
    assert_eq!(left["ok"], true, "{left}");
    assert_eq!(left, right?);
    let after = fixture.rows(&hub);
    assert_eq!(after.len(), 1);
    assert_eq!(after[0]["round_result"], args["round_result"]);
    assert!(after[0]["finalized_at"].is_string());
    assert_eq!(
        fixture.call(&hub, &registry, 0, "finalize_plan_review_evidence", args)?,
        left
    );
    assert_eq!(fixture.rows(&hub), after);
    assert_eq!(fs::read_to_string(fixture.plan())?, file);
    hub.harness.teardown();
    Ok(())
}
