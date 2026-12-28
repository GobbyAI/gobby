use super::*;

const PARENT_FIELDS: [&str; 3] = ["parent_pid", "parent_name", "parent_create_time"];

fn recorded(id: &str) -> Result<Value> {
    corpus()?
        .into_iter()
        .find(|row| row["id"] == id)
        .with_context(|| format!("missing recorded row {id}"))
}

struct SessionState {
    id: Uuid,
    status: String,
    terminal: Option<Value>,
}

async fn sessions(pool: &Pool, external: &str) -> Result<Vec<SessionState>> {
    let connection = pool.get().await?;
    connection
        .query(
            "SELECT id, status::text, terminal_context FROM sessions
             WHERE project_id = $1 AND external_id = $2",
            &[&PROJECT, &external],
        )
        .await?
        .into_iter()
        .map(|row| {
            Ok(SessionState {
                id: row.try_get(0)?,
                status: row.try_get(1)?,
                terminal: row.try_get(2)?,
            })
        })
        .collect()
}

fn provider_output(row: &Value, mut body: Value, added_pid: Option<u32>) -> Result<()> {
    let id = row["id"].as_str().context("case ID")?;
    if let Some(pid) = added_pid {
        let context = &mut body["hookSpecificOutput"]["additionalContext"];
        let text = context.as_str().context("native model context")?;
        let pid_line = format!("parent_pid: {pid}");
        let mut lines: Vec<_> = text.split('\n').collect();
        let positions: Vec<_> = lines
            .iter()
            .enumerate()
            .filter_map(|(index, line)| (*line == pid_line).then_some(index))
            .collect();
        ensure!(positions.len() == 1, "{id}: expected one attested PID line");
        lines.remove(positions[0]);
        *context = json!(lines.join("\n"));
    }
    canonicalize(&mut body);
    let mut differences = Vec::new();
    differing_fields(
        "native_output",
        &row["expect"]["native_output"],
        &body,
        &mut differences,
    );
    ensure!(
        differences.is_empty(),
        "{id}: provider fields {differences:?}"
    );
    Ok(())
}

fn observer_output(row: &Value, response: &HookResponse, extras: Map<String, Value>) -> Result<()> {
    let id = row["id"].as_str().context("case ID")?;
    let mut expected = row["expect"]["response"].clone();
    let mut metadata = expected["metadata"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    for (key, value) in &extras {
        ensure!(
            response.metadata.get(key) == Some(value),
            "{id}: observer field {key} differs"
        );
    }
    metadata.extend(extras);
    expected["metadata"] = Value::Object(metadata);
    canonicalize(&mut expected);
    let actual = response_fields(response.clone());
    // Compare the raw observer key set too. The legacy projection omits private fields.
    let expected_keys = expected["metadata"]
        .as_object()
        .context("observer oracle")?;
    ensure!(
        response.metadata.len() == expected_keys.len()
            && response
                .metadata
                .keys()
                .all(|key| expected_keys.contains_key(key)),
        "{id}: observer metadata key set differs"
    );
    let mut differences = Vec::new();
    differing_fields("response", &expected, &actual, &mut differences);
    ensure!(
        differences.is_empty(),
        "{id}: observer fields {differences:?}"
    );
    ensure!(
        response.modified_input.is_none(),
        "{id}: observer tool rewrite"
    );
    Ok(())
}

async fn seat_start(id: &str, pool: Arc<Pool>) -> Result<()> {
    let row = recorded(id)?;
    let (epoch, _) = webhook_epoch(None).await?;
    let mut replay = RouteReplay::for_case(Arc::clone(&pool), &row, epoch).await?;
    deliver_setups(&mut replay, &row).await?;
    let external = row["payload"]["session_id"]
        .as_str()
        .context("external ID")?;
    let previous = row["setup"][0]["payload"]["session_id"]
        .as_str()
        .context("setup external ID")?;
    let before = sessions(&pool, previous).await?;
    let [prior] = before.as_slice() else {
        anyhow::bail!("{id}: expected one setup session");
    };
    let pid = replay._cli.0.id();
    let birth = SystemTable.start(pid).context("attested CLI birth")?;
    let cleared = id == "claude-session-start-cleared";
    let system_message = id == "claude-session-start-system-message";
    if !cleared && !system_message {
        let (_other, peer) = LocalCli::start()?;
        let (status, body) = replay
            .deliver_with_peer(&row, replay.hub, Some(peer))
            .await?;
        ensure!(
            status == StatusCode::FORBIDDEN && body["code"] == "session_claimant_mismatch",
            "{id}: different CLI was not refused"
        );
        ensure!(
            replay.observation.take().is_empty(),
            "{id}: different CLI delivered observer data"
        );
        let unchanged = sessions(&pool, external).await?;
        ensure!(
            matches!(unchanged.as_slice(), [row] if row.id == prior.id && row.status == prior.status && row.terminal == prior.terminal),
            "{id}: different CLI changed the active row"
        );
    }
    let (status, body) = replay.deliver(&row, replay.hub).await?;
    let captured = replay.observation.take();
    let after = sessions(&pool, external).await?;
    let old = sessions(&pool, previous).await?;
    shutdown(Some(replay.served)).await;
    ensure!(status == StatusCode::OK, "{id}: HTTP {status}");
    let [(event, response)] = captured.as_slice() else {
        anyhow::bail!("{id}: expected one broadcast");
    };
    ensure!(
        event.event_type.as_str() == row["expect"]["event_type"],
        "{id}: event type"
    );
    let [active] = after.as_slice() else {
        anyhow::bail!("{id}: expected one target session");
    };
    ensure!(active.status == "active", "{id}: target is active");
    let active_id = json!(active.id);
    ensure!(
        response.metadata.get("session_id") == Some(&active_id),
        "{id}: observed row ID"
    );
    let terminal = active
        .terminal
        .as_ref()
        .context("active terminal context")?;
    ensure!(terminal["parent_pid"] == pid, "{id}: attested PID");
    ensure!(
        terminal["parent_name"] == "sleep",
        "{id}: attested process name"
    );
    ensure!(
        terminal["parent_create_time"]
            .as_f64()
            .is_some_and(|time| (time - birth.legacy_seconds()).abs() < 0.000_001),
        "{id}: attested process birth"
    );
    let mut extras = Map::new();
    for key in PARENT_FIELDS {
        extras.insert(format!("terminal_{key}"), terminal[key].clone());
    }
    if cleared {
        ensure!(active.id != prior.id, "{id}: clear requires a successor");
        ensure!(
            matches!(old.as_slice(), [old] if old.id == prior.id && old.status == "expired"),
            "{id}: predecessor retired"
        );
        ensure!(
            terminal["gobby_session_id"].is_null(),
            "{id}: inherited seat ID"
        );
        ensure!(
            response
                .metadata
                .get("parent_session_id")
                .is_none_or(Value::is_null),
            "{id}: inherited parent ID"
        );
    } else {
        ensure!(
            active.id == prior.id,
            "{id}: target changed the verified row"
        );
        ensure!(
            terminal["gobby_session_id"] == active_id,
            "{id}: attested seat ID"
        );
        extras.insert("terminal_gobby_session_id".into(), active_id);
        if !system_message {
            ensure!(prior.status == "active", "{id}: setup row is active");
            extras.insert("is_pre_created".into(), json!(true));
        }
    }
    provider_output(&row, body, (cleared || system_message).then_some(pid))?;
    observer_output(&row, response, extras)
}

#[test]
fn production_hook_corpus_intended_system_message() {
    let result = with_hook_database(async |pool| {
        seat_start("claude-session-start-system-message", pool).await
    });
    assert!(result.is_ok(), "system-message start: {result:#?}");
}

#[test]
fn production_hook_corpus_intended_cleared_session() {
    let result =
        with_hook_database(async |pool| seat_start("claude-session-start-cleared", pool).await);
    assert!(result.is_ok(), "clear successor: {result:#?}");
}

#[test]
fn production_hook_corpus_intended_resumed_session() {
    let result =
        with_hook_database(async |pool| seat_start("claude-session-start-resumed", pool).await);
    assert!(result.is_ok(), "resume seat: {result:#?}");
}

#[test]
fn production_hook_corpus_intended_compacted_session() {
    let result =
        with_hook_database(async |pool| seat_start("codex-session-start-compacted", pool).await);
    assert!(result.is_ok(), "compact seat: {result:#?}");
}

#[test]
fn production_hook_corpus_intended_unbound_start() -> Result<()> {
    with_hook_database(async |pool| {
        let row = recorded("claude-session-start")?;
        let (epoch, _) = webhook_epoch(None).await?;
        let mut replay = RouteReplay::for_case(Arc::clone(&pool), &row, epoch).await?;
        let hub = replay.hub;
        let external = row["payload"]["session_id"]
            .as_str()
            .context("external ID")?;
        let pid = replay._cli.0.id();
        let start = SystemTable.start(pid).context("fixture process birth")?;
        let unattested = PendingSocketPeer::new(Arc::new(LocalCliPeer(VerifiedSocketPeer::new(
            pid, start, None,
        ))));
        let (status, body) = replay
            .deliver_with_peer(&row, hub, Some(unattested))
            .await?;
        let captured = replay.observation.take();
        let state = sessions(&pool, external).await?;
        shutdown(Some(replay.served)).await;
        ensure!(
            status == StatusCode::OK && state.is_empty(),
            "unbound startup wrote a row or failed"
        );
        let [(event, response)] = captured.as_slice() else {
            anyhow::bail!("unbound startup: expected one broadcast");
        };
        ensure!(
            event.event_type.as_str() == "session_start",
            "unbound startup event type"
        );
        provider_output(&row, body, None)?;
        observer_output(
            &row,
            response,
            Map::from_iter([
                ("external_id".into(), json!(external)),
                ("machine_id".into(), json!(hub)),
                ("project_id".into(), json!(PROJECT)),
            ]),
        )
    })
}

async fn denied_tool(id: &str, pool: Arc<Pool>) -> Result<()> {
    let row = recorded(id)?;
    let (epoch, webhook) = webhook_epoch(row.get("webhook")).await?;
    let mut replay = RouteReplay::for_case(Arc::clone(&pool), &row, epoch).await?;
    deliver_setups(&mut replay, &row).await?;
    let external = row["payload"]["session_id"]
        .as_str()
        .context("external ID")?;
    let tool = row["payload"]["tool_name"]
        .as_str()
        .context("recorded tool")?;
    let initial = sessions(&pool, external).await?;
    let [initial] = initial.as_slice() else {
        anyhow::bail!("{id}: expected one setup session");
    };
    let hub = replay.hub;
    let calls = || {
        webhook
            .as_ref()
            .map(|server| server.calls.load(Ordering::Relaxed))
    };
    ensure!(
        calls().unwrap_or(0) == 0,
        "{id}: setup invoked target webhook"
    );
    let (status, body) = replay.deliver(&row, hub).await?;
    let captured = replay.observation.take();
    let ended = sessions(&pool, external).await?;
    let starts = tool_progress(&pool, initial.id, tool, "tool_started").await?;
    shutdown(Some(replay.served)).await;
    let expected_calls = (id == "claude-blocking-webhook-denies-tool").then_some(1);
    ensure!(
        calls() == expected_calls,
        "{id}: incorrect webhook call count"
    );
    ensure!(status == StatusCode::OK, "{id}: HTTP {status}");
    ensure!(starts == 0, "{id}: denied tool reached handler");
    ensure!(
        matches!(ended.as_slice(), [ended] if ended.id == initial.id && ended.status == initial.status && ended.terminal == initial.terminal),
        "{id}: denied tool changed session identity"
    );
    let [(event, response)] = captured.as_slice() else {
        anyhow::bail!("{id}: expected one broadcast");
    };
    ensure!(
        event.event_type.as_str() == "before_tool",
        "{id}: event type"
    );
    let mut expected_input = row["payload"]["tool_input"].clone();
    if id == "claude-rule-block-short-circuits-handler" {
        // Both adapters add the same Bash path alias before rule evaluation.
        expected_input["file_path"] = json!("build");
    }
    ensure!(
        event.data.get("tool_input") == Some(&expected_input),
        "{id}: observer tool input differs from recording"
    );
    provider_output(&row, body, None)?;
    observer_output(
        &row,
        response,
        Map::from_iter([
            ("_normalized_tool_name".into(), json!(tool)),
            ("session_id".into(), json!(initial.id)),
            ("session_ref".into(), json!("synthetic-app#1")),
            ("_first_hook_for_session".into(), json!(false)),
            ("external_id".into(), json!(external)),
            ("machine_id".into(), json!(hub)),
            ("project_id".into(), json!(PROJECT)),
        ]),
    )
}

#[test]
fn production_hook_corpus_intended_webhook_denial() {
    let result = with_hook_database(async |pool| {
        denied_tool("claude-blocking-webhook-denies-tool", pool).await
    });
    assert!(result.is_ok(), "webhook denial: {result:#?}");
}

#[test]
fn production_hook_corpus_intended_rule_denial() {
    let result = with_hook_database(async |pool| {
        denied_tool("claude-rule-block-short-circuits-handler", pool).await
    });
    assert!(result.is_ok(), "rule denial: {result:#?}");
}

#[test]
fn production_hook_corpus_blocked_first_prompt_uses_identity() -> Result<()> {
    with_hook_database(async |pool| {
        let fixture = recorded("claude-rule-block-short-circuits-handler")?;
        let mut prompt = fixture["setup"][1].clone();
        prompt["rules"] = fixture["rules"].clone();
        prompt["rules"][0]["event"] = json!("before_agent");
        prompt["rules"][0]["effects"][0] = json!({
            "type": "block",
            "reason": fixture["rules"][0]["effects"][0]["reason"],
        });
        let external = prompt["payload"]["session_id"]
            .as_str()
            .context("external ID")?;
        let (epoch, _) = webhook_epoch(None).await?;
        let mut replay = RouteReplay::for_case(Arc::clone(&pool), &prompt, epoch).await?;
        let session = Uuid::from_u128(401);
        pool.get()
            .await?
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status,
                     seq_num, session_type) VALUES ($1, $2, $3, 'claude', $4, 'active', 1, 'terminal')",
                &[&session, &external, &replay.hub, &PROJECT],
            )
            .await?;
        let (first_status, first_body) = replay.deliver(&prompt, replay.hub).await?;
        let first = replay.observation.take();
        let (next_status, next_body) = replay.deliver(&prompt, replay.hub).await?;
        let next = replay.observation.take();
        shutdown(Some(replay.served)).await;
        ensure!(
            first_status == StatusCode::OK && next_status == StatusCode::OK,
            "blocked prompts should return provider decisions"
        );
        ensure!(
            first_body["decision"] == "block",
            "first prompt was not blocked"
        );
        ensure!(
            next_body["decision"] == "block",
            "next prompt was not blocked"
        );
        ensure!(next_body == first_body, "blocked provider answers differ");
        ensure!(
            first_body
                == json!({
                    "continue": true,
                    "decision": "block",
                    "reason": fixture["expect"]["response"]["reason"],
                }),
            "blocked provider answer differs from Python"
        );
        for (observed, expected_first) in [(first, true), (next, false)] {
            let [(event, response)] = observed.as_slice() else {
                anyhow::bail!("expected one broadcast for each blocked prompt");
            };
            ensure!(
                event.event_type.as_str() == "before_agent",
                "prompt event type"
            );
            ensure!(
                response.metadata.get("session_id") == Some(&json!(session))
                    && response.metadata.get("_first_hook_for_session")
                        == Some(&json!(expected_first)),
                "prompt observer saw the wrong identity or first-use flag"
            );
        }
        Ok(())
    })
}

#[test]
fn production_hook_corpus_intended_missing_node_claim() -> Result<()> {
    with_hook_database(async |pool| {
        let row = recorded("claude-node-session-missing-row")?;
        let (epoch, _) = webhook_epoch(None).await?;
        let mut replay = RouteReplay::for_case(Arc::clone(&pool), &row, epoch).await?;
        let (node, _) = node_checkout(&row)?.context("node checkout")?;
        let external = row["payload"]["session_id"]
            .as_str()
            .context("external ID")?;
        let (status, body) = replay.deliver(&row, node).await?;
        let captured = replay.observation.take();
        let state = sessions(&pool, external).await?;
        shutdown(Some(replay.served)).await;
        ensure!(
            status == StatusCode::FORBIDDEN,
            "unverified node: HTTP {status}"
        );
        ensure!(
            body["code"] == "claimant_unverified",
            "unverified node refusal code"
        );
        ensure!(
            captured.is_empty() && state.is_empty(),
            "unverified node had side effects"
        );
        Ok(())
    })
}

#[test]
fn production_hook_corpus_refuses_attested_wrong_machine() -> Result<()> {
    with_hook_database(async |pool| {
        let mut row = recorded("claude-session-start")?;
        row["node_checkout"] =
            recorded("claude-node-session-missing-row")?["node_checkout"].clone();
        let (epoch, _) = webhook_epoch(None).await?;
        let mut replay = RouteReplay::for_case(Arc::clone(&pool), &row, epoch).await?;
        let external = row["payload"]["session_id"]
            .as_str()
            .context("external ID")?
            .to_owned();
        let mut wrong_machine = row.clone();
        let (node, _) = node_checkout(&row)?.context("node checkout")?;
        wrong_machine["payload"]["machine_id"] = json!(node);
        let (status, body) = replay.deliver(&wrong_machine, replay.hub).await?;
        let captured = replay.observation.take();
        let state = sessions(&pool, &external).await?;
        let connection = pool.get().await?;
        let effects = connection
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM session_startup_marks),
                        EXISTS (SELECT 1 FROM hook_receipt_effects)",
                &[],
            )
            .await?;
        let has_startup_mark: bool = effects.try_get(0)?;
        let has_receipt: bool = effects.try_get(1)?;
        drop(connection);
        let (control_status, control_body) = replay.deliver(&row, replay.hub).await?;
        let control_observations = replay.observation.take();
        shutdown(Some(replay.served)).await;
        ensure!(
            status == StatusCode::FORBIDDEN && body["code"] == "hook_machine_mismatch",
            "attested request for another machine was not refused at admission"
        );
        ensure!(
            captured.is_empty() && state.is_empty() && !has_startup_mark && !has_receipt,
            "wrong-machine refusal had side effects"
        );
        ensure!(
            control_status == StatusCode::OK && control_observations.len() == 1,
            "same attested caller was refused for its own machine"
        );
        provider_output(&row, control_body, None)
    })
}
