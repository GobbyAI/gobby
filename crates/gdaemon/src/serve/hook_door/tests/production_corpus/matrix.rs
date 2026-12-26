use std::process::Command;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::routing::post;
use gobby_workflows::event::{HookDecision, HookResponse};
use regex::Regex;
use serde_json::Map;

use super::*;
use crate::front_door::hook_execution::lanes::replay_observation::{
    BroadcastProbe, fault_hits, tool_progress,
};

mod verdicts;
use verdicts::{Verdict, check_verdicts, expected_verdicts};

pub(super) fn node_checkout(row: &Value) -> Result<Option<(Uuid, &str)>> {
    let Some(node) = row.get("node_checkout") else {
        return Ok(None);
    };
    Ok(Some((
        node["machine_id"]
            .as_str()
            .context("node machine")?
            .parse()?,
        node["root_path"].as_str().context("node checkout path")?,
    )))
}

pub(super) async fn install_rules(pool: &Pool, row: &Value) -> Result<()> {
    let Some(rules) = row.get("rules") else {
        return Ok(());
    };
    for rule in rules.as_array().context("recorded rules")? {
        let name = rule["name"].as_str().context("rule name")?;
        let priority = i32::try_from(rule["priority"].as_i64().context("rule priority")?)?;
        let definition = json!({"event": rule["event"], "effects": rule["effects"]});
        pool.transaction::<_, TransactionError, _>(None, async |tx| {
            tx.execute(
                "INSERT INTO rule_definitions (id, name, priority, definition_json, enabled, tags, project_id)
                 VALUES (gen_random_uuid(), $1, $2, $3, true, '[\"default\"]'::jsonb, $4)",
                &[&name, &priority, &definition, &PROJECT],
            )
            .await?;
            Ok(())
        })
        .await?;
    }
    Ok(())
}

fn git(checkout: &Path, args: &[&str]) -> Result<()> {
    let output = Command::new("git")
        .current_dir(checkout)
        .args(args)
        .output()?;
    ensure!(
        output.status.success(),
        "synthetic checkout git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

pub(super) fn prepare_checkout(checkout: &Path, row: &Value) -> Result<()> {
    if row["checkout_head"] == "detached" {
        git(checkout, &["init", "--quiet"])?;
        git(
            checkout,
            &[
                "-c",
                "user.name=Synthetic",
                "-c",
                "user.email=replay@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                "Synthetic checkout",
            ],
        )?;
        git(checkout, &["checkout", "--quiet", "--detach"])?;
    }
    let setup = row["setup"].as_array().into_iter().flatten();
    for delivery in setup.chain(std::iter::once(row)) {
        let Some(path) = delivery["payload"]["transcript_path"]
            .as_str()
            .and_then(|path| path.strip_prefix("<project>/.provider/"))
        else {
            continue;
        };
        let mut components = Path::new(path).components();
        ensure!(
            matches!(components.next(), Some(std::path::Component::Normal(_)))
                && components.next().is_none(),
            "invalid transcript fixture path"
        );
        let dir = checkout.join(".provider");
        fs::create_dir_all(&dir)?;
        fs::write(dir.join(path), "")?;
    }
    Ok(())
}

struct WebhookFixture {
    calls: Arc<AtomicUsize>,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Drop for WebhookFixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn webhook_epoch(webhook: Option<&Value>) -> Result<(ConfigEpoch, Option<WebhookFixture>)> {
    let Some(webhook) = webhook else {
        return Ok((ConfigEpoch::unpublished(), None));
    };
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let address = listener.local_addr()?;
    let status = StatusCode::from_u16(u16::try_from(
        webhook["reply"]["status"]
            .as_u64()
            .context("webhook reply status")?,
    )?)?;
    let body = webhook["reply"]["json"].clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let app = Router::new().route(
        "/push-gate",
        post(move || async move {
            observed.fetch_add(1, Ordering::Relaxed);
            (status, axum::Json(body))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let mut endpoint = webhook["endpoint"].clone();
    endpoint["url"] = json!(format!("http://{address}/push-gate"));
    let epoch = ConfigEpoch {
        revision: 1,
        active_values: Arc::new(Map::from_iter([
            ("hook_extensions.webhooks.enabled".into(), json!(true)),
            (
                "hook_extensions.webhooks.endpoints".into(),
                json!([endpoint]),
            ),
        ])),
    };
    Ok((epoch, Some(WebhookFixture { calls, server })))
}

fn canonicalize(value: &mut Value) {
    static UUID: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}\b").unwrap()
    });
    match value {
        Value::String(text) => *text = UUID.replace_all(text, "<uuid>").into_owned(),
        Value::Object(fields) => {
            fields.remove("_gobby_session_credential");
            fields.remove("_gobby_delivery_receipt");
            fields.values_mut().for_each(canonicalize);
        }
        Value::Array(items) => items.iter_mut().for_each(canonicalize),
        _ => {}
    }
}

fn response_fields(response: HookResponse) -> Value {
    let mut fields = Map::new();
    if response.decision != HookDecision::Allow {
        fields.insert("decision".into(), json!(response.decision.as_str()));
    }
    for (key, value) in [
        ("reason", response.reason),
        ("system_message", response.system_message),
        ("context", response.context),
    ] {
        if let Some(value) = value {
            fields.insert(key.into(), json!(value));
        }
    }
    let mut metadata = response.metadata;
    metadata.remove("_gobby_delivery_receipt");
    metadata.remove("_gobby_session_credential");
    if let Some(cwd) = metadata
        .get_mut("terminal_cwd")
        .filter(|cwd| cwd.is_string())
    {
        *cwd = json!("<path>");
    }
    if !metadata.is_empty() {
        fields.insert("metadata".into(), Value::Object(metadata));
    }
    let mut response = Value::Object(fields);
    canonicalize(&mut response);
    response
}

fn differing_fields(path: &str, expected: &Value, actual: &Value, differences: &mut Vec<String>) {
    match (expected, actual) {
        (Value::Object(expected), Value::Object(actual)) => {
            for key in expected
                .keys()
                .chain(actual.keys())
                .collect::<BTreeSet<_>>()
            {
                let field = format!("{path}.{key}");
                match (expected.get(key), actual.get(key)) {
                    (Some(expected), Some(actual)) => {
                        differing_fields(&field, expected, actual, differences)
                    }
                    (Some(Value::Object(fields)), None) | (None, Some(Value::Object(fields)))
                        if !fields.is_empty() =>
                    {
                        differences.extend(fields.keys().map(|key| format!("{field}.{key}")));
                    }
                    _ => differences.push(field),
                }
            }
        }
        _ if expected != actual => differences.push(path.to_owned()),
        _ => {}
    }
}

fn response_owner(row: &Value) -> &'static str {
    if row.get("webhook").is_some() {
        "gdaemon HookWebhooks"
    } else if row.get("rules").is_some() {
        "gworkflows native rule pass"
    } else if row.get("checkout_head").is_some() {
        "gdaemon worktree lane"
    } else {
        "gdaemon HookExecution and gingress provider renderer"
    }
}

async fn session_evidence(pool: &Pool, machine: Uuid) -> Result<Vec<(String, bool)>> {
    let rows = pool
        .get()
        .await?
        .query(
            "SELECT status::text, (terminal_context ->> 'parent_pid') IS NOT NULL
         FROM sessions WHERE project_id = $1 AND machine_id = $2 ORDER BY created_at, id",
            &[&PROJECT, &machine],
        )
        .await?;
    Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fault {
    None,
    Unavailable(&'static str),
    Blocking,
    Progress,
    Worktree,
    Terminal,
    Skills,
    SessionTasks,
}

impl Fault {
    fn for_row(row: &Value) -> Result<Self> {
        if case_kind(row)? == CaseKind::Ordinary {
            return Ok(Self::None);
        }
        let site = row["failing_collaborator"]
            .as_str()
            .context("fault owner")?;
        let method = row["failure"]["method"].as_str().context("fault method")?;
        Ok(match (site, method) {
            ("webhook_dispatcher", "get_blocking_decision") => Self::Blocking,
            ("progress_tracker", "record_tool_start") => Self::Progress,
            ("worktree_manager", "get_by_path") => Self::Worktree,
            ("terminal_manager", "get_live_for_session") => Self::Terminal,
            ("skill_manager", "match_triggers") => Self::Skills,
            ("session_manager", "get") => {
                Self::Unavailable("session admission and handler reads share the session store")
            }
            ("workflow_handler", "rule_engine") => {
                Self::Unavailable("LaneEnd uses a fixed workflow cleanup decision")
            }
            ("session_task_manager", "get_session_tasks") => Self::SessionTasks,
            ("task_manager", "list_tasks") => {
                Self::Unavailable("no isolated task listing in LaneEnd")
            }
            ("agent_run_manager", "(attribute read)") => {
                Self::Unavailable("typed handoff service has no fallible attribute read")
            }
            ("memory_manager", "(attribute read)") => {
                Self::Unavailable("typed compaction service has no fallible attribute read")
            }
            ("message_processor_resolver", "__call__") => {
                Self::Unavailable("processor selected when lanes are built")
            }
            ("session_coordinator", "register_session") => {
                Self::Unavailable("coordinator registration returns unit")
            }
            ("session_end_auto_link_worker", "submit") => Self::Unavailable(
                "LaneEnd schedules native auto-link work without a worker submit port",
            ),
            ("call_tool", "(attribute read)") => {
                Self::Unavailable("recorded trace never reads call_tool")
            }
            ("workflow_config_resolver", "__call__") => {
                Self::Unavailable("configuration comes from the native epoch")
            }
            ("get_machine_id", "__call__") => {
                Self::Unavailable("machine bound by admission before delivery")
            }
            ("resolve_project_id", "__call__") => Self::Unavailable(
                "no isolated project resolver fault at the admitted startup boundary",
            ),
            ("code_index_trigger", "notify_file_changed") => {
                Self::Unavailable("index notification has no observable failure at the tool lane")
            }
            ("attention_metadata_store", "set") => {
                Self::Unavailable("native compaction builds attention metadata from its binding")
            }
            ("terminal_runtime_registry", "(attribute read)") => {
                Self::Unavailable("typed terminal repair has no fallible attribute read")
            }
            ("broadcaster", "broadcast_event") => {
                Self::Unavailable("FeedBroadcast returns unit and absorbs publisher errors")
            }
            _ => anyhow::bail!("unclassified fault {site}.{method}"),
        })
    }

    fn owner(self, row: &Value) -> String {
        match self {
            Self::None => response_owner(row).to_owned(),
            Self::Blocking => "HookWebhooks.blocking (HTTP 500)".into(),
            Self::Progress => "gsessions record_tool_start (loop_progress insert)".into(),
            Self::Worktree => "PgWorktreeRegistry.row_at".into(),
            Self::Terminal => "LaneEnd.live_terminal".into(),
            Self::Skills => "gskills list_trigger_metadata".into(),
            Self::SessionTasks => "gsessions StartFact::RestoreFoundWork".into(),
            Self::Unavailable(_) => format!(
                "{}.{}",
                row["failing_collaborator"], row["failure"]["method"]
            ),
        }
    }

    fn gap(self) -> &'static str {
        match self {
            Self::None => "no fault injected",
            Self::Unavailable(reason) => reason,
            Self::SessionTasks => "deferred prompt did not reach the session task read",
            _ => "native fault was not reached",
        }
    }

    // Each case owns a fresh migrated database. Arm only after all setup deliveries.
    // A sequence survives rollback, so a failed statement leaves an independent witness.
    async fn arm(self, pool: &Pool) -> Result<()> {
        let statement = match self {
            Self::None | Self::Unavailable(_) | Self::Blocking => return Ok(()),
            Self::Progress => "
                CREATE FUNCTION hook_corpus_reject_start() RETURNS trigger LANGUAGE plpgsql AS $$
                BEGIN
                    PERFORM nextval('hook_corpus_hits');
                    RAISE EXCEPTION 'synthetic tool progress failure';
                END $$;
                CREATE TRIGGER hook_corpus_start BEFORE INSERT ON loop_progress
                    FOR EACH ROW WHEN (NEW.progress_type = 'tool_started')
                    EXECUTE FUNCTION hook_corpus_reject_start();",
            // The offset runs even for an empty registry. Exact query prefixes let the
            // earlier foreign-worktree check and unrelated catalog reads pass through.
            Self::Worktree => "
                ALTER TABLE worktrees RENAME TO hook_corpus_worktrees;
                CREATE VIEW worktrees AS SELECT * FROM hook_corpus_worktrees
                    OFFSET hook_corpus_read('SELECT id, project_id, worktree_path, branch_name, base_branch FROM worktrees');
                GRANT SELECT ON worktrees TO gobby_daemon_runtime;",
            Self::Terminal => "
                ALTER TABLE terminals RENAME TO hook_corpus_terminals;
                CREATE VIEW terminals AS SELECT * FROM hook_corpus_terminals
                    OFFSET hook_corpus_read('SELECT id, ownership = ''gobby'', agent_run_id IS NOT NULL FROM terminals');
                GRANT SELECT ON terminals TO gobby_daemon_runtime;",
            Self::SessionTasks => "
                ALTER TABLE session_tasks RENAME TO hook_corpus_session_tasks;
                CREATE VIEW session_tasks AS SELECT * FROM hook_corpus_session_tasks
                    OFFSET hook_corpus_read('SELECT MIN(created_at) FROM session_tasks');
                GRANT SELECT ON session_tasks TO gobby_daemon_runtime;",
            Self::Skills => "
                ALTER TABLE skills RENAME TO hook_corpus_skills;
                CREATE VIEW skills AS SELECT * FROM hook_corpus_skills
                    OFFSET hook_corpus_read('SELECT DISTINCT ON (name) name, metadata::text FROM skills');
                GRANT SELECT ON skills TO gobby_daemon_runtime;",
        };
        let client = pool.get().await?;
        client
            .batch_execute(
                "
            BEGIN;
            SET LOCAL ROLE NONE;
            CREATE SEQUENCE hook_corpus_hits;
            GRANT SELECT, USAGE ON SEQUENCE hook_corpus_hits TO gobby_daemon_runtime;
            CREATE FUNCTION hook_corpus_read(prefix text) RETURNS bigint LANGUAGE plpgsql AS $$
            BEGIN
                IF starts_with(current_query(), prefix) THEN
                    PERFORM nextval('hook_corpus_hits');
                    RAISE EXCEPTION 'synthetic registry failure';
                END IF;
                RETURN 0;
            END $$;",
            )
            .await?;
        client.batch_execute(statement).await?;
        client.batch_execute("COMMIT").await?;
        Ok(())
    }

    async fn witnessed(self, row: &Value, pool: &Pool, calls: Option<usize>) -> Result<bool> {
        match self {
            Self::None => Ok(case_kind(row)? == CaseKind::Ordinary),
            Self::Unavailable(_) => Ok(false),
            Self::Blocking => Ok(calls.context("blocking webhook fixture missing")? > 0),
            Self::Progress
            | Self::Worktree
            | Self::Terminal
            | Self::Skills
            | Self::SessionTasks => Ok(fault_hits(pool).await? > 0),
        }
    }
}

async fn deliver_setups(replay: &mut RouteReplay, row: &Value) -> Result<usize> {
    let setup = row["setup"].as_array().context("ordered setup")?;
    for (index, delivery) in setup.iter().enumerate() {
        let (status, _) = replay.deliver(delivery, replay.hub).await?;
        ensure!(
            status == StatusCode::OK,
            "setup delivery {index} returned {status}"
        );
        replay.observation.take();
    }
    Ok(setup.len())
}

async fn measure(row: &Value, pool: Arc<Pool>, fault: Fault) -> Result<(String, usize, Verdict)> {
    let outage = json!({
        "endpoint": {
            "events": ["before_tool"], "can_block": true, "fail_closed": false, "retry_count": 0
        },
        "reply": {"status": 500, "json": {}}
    });
    let endpoint = if fault == Fault::Blocking {
        Some(&outage)
    } else {
        row.get("webhook")
    };
    let (epoch, webhook) = webhook_epoch(endpoint).await?;
    let mut replay = RouteReplay::for_case(Arc::clone(&pool), row, epoch).await?;
    let hub = replay.hub;
    let setups = deliver_setups(&mut replay, row).await?;

    let machine = node_checkout(row)?.map_or(hub, |(machine, _)| machine);
    let before = session_evidence(&pool, machine).await?;
    let progress = match row["id"].as_str() {
        Some("failing-session-manager" | "failing-broadcaster") => {
            Some(("tool_started", "tool start"))
        }
        Some("failing-agent-run-manager") => Some(("tool_call", "tool call")),
        Some("failing-code-index-trigger") => Some(("file_modified", "file modification")),
        _ => None,
    };
    let compact = row["id"] == "failing-memory-manager";
    let context_reset = row["id"] == "failing-terminal-runtime-registry";
    let probe = if progress.is_some() || compact || context_reset {
        let payload = &row["payload"];
        let external = payload["session_id"]
            .as_str()
            .or_else(|| payload["sessionId"].as_str())
            .context("external session")?;
        let session_row = pool
            .get()
            .await?
            .query_one(
                "SELECT id, context_usage_updated_at FROM sessions
                 WHERE machine_id = $1 AND project_id = $2 AND external_id = $3",
                &[&machine, &PROJECT, &external],
            )
            .await?;
        let session = session_row.try_get(0)?;
        if let Some((kind, label)) = progress {
            let tool = row["payload"]["tool_name"]
                .as_str()
                .context("recorded tool")?;
            ensure!(
                tool_progress(&pool, session, tool, kind).await? == 0,
                "setup already recorded a {label}"
            );
            Some(BroadcastProbe::ToolProgress {
                session,
                tool: tool.to_owned(),
                kind,
            })
        } else if compact {
            ensure!(
                matches!(before.as_slice(), [(status, _)] if status == "active"),
                "expected one active session before compaction"
            );
            Some(BroadcastProbe::AwaitingHandoff(session))
        } else {
            Some(BroadcastProbe::ContextReset {
                session,
                previous: session_row.try_get(1)?,
            })
        }
    } else if fault == Fault::SessionTasks {
        ensure!(before.is_empty(), "setup materialized the prompt session");
        Some(BroadcastProbe::FaultHits)
    } else {
        None
    };
    fault.arm(&pool).await?;
    let observation = probe.map(|probe| {
        replay
            .observation
            .observe_before_broadcast(Arc::clone(&pool), probe)
    });
    if let Some(webhook) = &webhook {
        ensure!(!webhook.server.is_finished(), "webhook fixture stopped");
        ensure!(
            webhook.calls.load(Ordering::Relaxed) == 0,
            "setup reached target webhook"
        );
    }
    let (status, mut body) = replay.deliver(row, machine).await?;
    let effect = if let Some(mut observation) = observation {
        let count = observation
            .try_recv()
            .context("missing pre-broadcast capture")??;
        let committed = progress
            .map(|(_, label)| label)
            .or(compact.then_some("awaiting_handoff"));
        if context_reset {
            format!(" | fresh context resets before broadcast: {count}")
        } else if let Some(label) = committed {
            ensure!(
                count == 1,
                "expected one committed {label} before broadcast, got {count}"
            );
            format!(" | committed {label} before broadcast")
        } else {
            ensure!(
                count == fault_hits(&pool).await?,
                "session task read after broadcast"
            );
            format!(" | session task read failures before broadcast: {count}")
        }
    } else {
        String::new()
    };
    let after = session_evidence(&pool, machine).await?;
    let captured = replay.observation.take();
    shutdown(Some(replay.served)).await;
    let expected = &row["expect"];
    ensure!(body.is_object(), "native response object");
    canonicalize(&mut body);
    let mut differences = Vec::new();
    let mut unwitnessed = Vec::new();
    let mut evidence = String::new();
    let calls = webhook
        .as_ref()
        .map(|server| server.calls.load(Ordering::Relaxed));
    let witnessed = fault.witnessed(row, &pool, calls).await?;
    if !witnessed {
        unwitnessed.push(fault.gap());
    }
    if expected["raised"].is_null() {
        if status != StatusCode::OK {
            differences.push(format!("HTTP status {status} (native ingress/claim)"));
        } else {
            differing_fields(
                "native_output",
                &expected["native_output"],
                &body,
                &mut differences,
            );
            if matches!(
                row["id"].as_str(),
                Some("claude-session-start-system-message" | "claude-session-start-cleared")
            ) {
                let recorded =
                    &expected["native_output"]["hookSpecificOutput"]["additionalContext"];
                let native = &body["hookSpecificOutput"]["additionalContext"];
                if recorded != native {
                    println!(
                        "{} | recorded additionalContext {recorded} | native additionalContext {native}",
                        row["id"]
                    );
                }
            }
        }
    } else if expected["raised"] == "CollaboratorFailure" {
        differences.push(format!(
            "raised expected CollaboratorFailure, got HTTP {status}"
        ));
    } else {
        ensure!(
            expected["raised"] == "MachineOwnershipMismatchError",
            "unexpected ordinary error oracle"
        );
        if status != StatusCode::FORBIDDEN || body["code"] != "machine_ownership_mismatch" {
            let code = body["code"].as_str().unwrap_or("missing");
            differences.push(format!("raised expected machine_ownership_mismatch, got HTTP {status} code {code} (native session binding)"));
        }
    }

    match captured.as_slice() {
        [(event, response)] => {
            if expected["event_type"] != event.event_type.as_str() {
                differences.push(format!(
                    "event_type is {} (native adapter)",
                    event.event_type.as_str()
                ));
            }
            differing_fields(
                "response",
                &expected["response"],
                &response_fields(response.clone()),
                &mut differences,
            );
        }
        [] if status == StatusCode::OK => {
            anyhow::bail!("native event and response capture missing for successful delivery");
        }
        [] if expected["raised"].is_null() => unwitnessed.push("native event and response"),
        [] => {}
        _ => anyhow::bail!("multiple broadcasts for one target delivery"),
    }
    if let Some(count) = calls {
        if count != 1 {
            differences.push(format!(
                "webhook requests expected 1, observed {count} (native HookWebhooks)"
            ));
        }
    }
    if case_kind(row)? == CaseKind::Failure {
        if !witnessed {
            differences.clear();
        }
        evidence = format!(
            " | HTTP {status} | native output {body} | event and response {}",
            captured.first().map_or_else(
                || "absent".to_owned(),
                |(event, response)| {
                    format!(
                        "{} {}",
                        event.event_type.as_str(),
                        response_fields(response.clone())
                    )
                }
            )
        );
    }
    let difference_text = differences.join(", ");
    let verdict = if !witnessed || differences.is_empty() && !unwitnessed.is_empty() {
        Verdict::Unmeasured
    } else if differences.is_empty() {
        Verdict::Match
    } else {
        differences.sort();
        Verdict::Mismatch(differences)
    };
    Ok((
        format!(
            "{} | {} | {difference_text} | {} | sessions (status, saved CLI owner): {before:?} -> {after:?}{evidence}{effect}",
            verdict.label(),
            fault.owner(row),
            unwitnessed.join(", ")
        ),
        setups,
        verdict,
    ))
}

#[test]
fn production_hook_corpus_requires_fault_evidence() -> Result<()> {
    let mut cases = 0;
    let mut setups = 0;
    for row in corpus()? {
        if case_kind(&row)? != CaseKind::Failure {
            continue;
        }
        let id = row["id"].as_str().context("fault case ID")?;
        let collaborator = row["failing_collaborator"]
            .as_str()
            .context("collaborator")?;
        let method = row["failure"]["method"].as_str().context("fault method")?;
        let calls = row["expect"]["collaborator_calls"]
            .as_array()
            .context("call trace")?;
        let failed = calls.iter().filter(|call| call["outcome"] == "failed");
        let mut count = 0;
        for call in failed {
            assert_eq!(call["collaborator"], collaborator, "{id}");
            assert_eq!(call["method"], method, "{id}");
            count += 1;
        }
        if count == 0 {
            assert_eq!(id, "failing-call-tool", "missing recorded fault");
        }
        cases += 1;
        setups += row["setup"].as_array().context("ordered setup")?.len();
    }
    assert_eq!((cases, setups), (22, 39));
    Ok(())
}

#[test]
fn production_hook_corpus_clean_delivery_cannot_prove_a_fault() -> Result<()> {
    let row = corpus()?
        .into_iter()
        .find(|row| row["id"] == "failing-webhook-dispatcher")
        .context("recorded dispatcher failure")?;
    with_hook_database(async |pool| {
        let (verdict, setups, _) = measure(&row, pool, Fault::None).await?;
        assert_eq!(setups, 2);
        assert!(verdict.starts_with("unmeasured | "), "{verdict}");
        Ok(())
    })
}

#[test]
fn production_hook_corpus_session_manager_effect_order() -> Result<()> {
    let row = corpus()?
        .into_iter()
        .find(|row| row["id"] == "failing-session-manager")
        .context("recorded session read failures")?;
    let calls = row["expect"]["collaborator_calls"]
        .as_array()
        .context("ordered collaborator calls")?;
    let mut order = Vec::new();
    for call in calls {
        match call["method"].as_str() {
            Some("get") if call["collaborator"] == "session_manager" => {
                assert_eq!(call["outcome"], "failed");
                order.push("get");
            }
            Some("record_tool_start") => {
                assert_eq!(call["outcome"], "ok");
                order.push("start");
            }
            Some("broadcast_event") => {
                assert_eq!(call["outcome"], "ok");
                order.push("broadcast");
            }
            _ => {}
        }
    }
    assert_eq!(order, ["get", "get", "start", "broadcast"]);
    with_hook_database(async |pool| {
        let (verdict, setups, _) = measure(&row, pool, Fault::for_row(&row)?).await?;
        assert_eq!(setups, 2);
        assert!(verdict.starts_with("unmeasured | "), "{verdict}");
        assert!(
            verdict.contains("committed tool start before broadcast"),
            "{verdict}"
        );
        Ok(())
    })
}

#[test]
fn production_hook_corpus_session_task_failure() -> Result<()> {
    let row = corpus()?
        .into_iter()
        .find(|row| row["id"] == "failing-session-task-manager")
        .context("recorded session task failure")?;
    let calls = row["expect"]["collaborator_calls"]
        .as_array()
        .context("ordered collaborator calls")?;
    let order: Vec<_> = calls
        .iter()
        .filter_map(|call| match call["method"].as_str()? {
            "get_session_tasks" | "broadcast_event" => {
                Some((call["method"].as_str()?, call["outcome"].as_str()?))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        order,
        [("get_session_tasks", "failed"), ("broadcast_event", "ok")]
    );
    with_hook_database(async |pool| {
        let (verdict, setups, _) = measure(&row, pool, Fault::for_row(&row)?).await?;
        assert_eq!(setups, 1);
        assert!(verdict.contains("[] -> [(\"active\", true)]"), "{verdict}");
        assert!(verdict.starts_with("unmeasured | "), "{verdict}");
        assert!(
            verdict.contains("session task read failures before broadcast: 0"),
            "{verdict}"
        );
        Ok(())
    })
}

#[test]
fn production_hook_corpus_agent_run_manager_effect_order() -> Result<()> {
    let row = corpus()?
        .into_iter()
        .find(|row| row["id"] == "failing-agent-run-manager")
        .context("recorded agent run manager failure")?;
    let calls = row["expect"]["collaborator_calls"]
        .as_array()
        .context("ordered collaborator calls")?;
    let tail = calls
        .last_chunk::<2>()
        .context("tool call and attribute read")?;
    assert_eq!(tail[0]["method"], "record_tool_call");
    assert_eq!(tail[0]["outcome"], "ok");
    assert_eq!(tail[1]["collaborator"], "agent_run_manager");
    assert_eq!(tail[1]["method"], "(attribute read)");
    assert_eq!(tail[1]["outcome"], "failed");
    with_hook_database(async |pool| {
        let (verdict, setups, _) = measure(&row, pool, Fault::for_row(&row)?).await?;
        assert_eq!(setups, 2);
        assert!(verdict.starts_with("unmeasured | "), "{verdict}");
        assert!(
            verdict.contains("committed tool call before broadcast"),
            "{verdict}"
        );
        Ok(())
    })
}

#[test]
fn production_hook_corpus_memory_manager_effect_order() -> Result<()> {
    let row = corpus()?
        .into_iter()
        .find(|row| row["id"] == "failing-memory-manager")
        .context("recorded memory manager failure")?;
    let calls = row["expect"]["collaborator_calls"]
        .as_array()
        .context("ordered collaborator calls")?;
    let relevant: Vec<_> = calls
        .iter()
        .filter(|call| {
            matches!(
                call["method"].as_str(),
                Some("update_session_status" | "(attribute read)" | "broadcast_event")
            )
        })
        .collect();
    let [status, failure, broadcast] = relevant.as_slice() else {
        anyhow::bail!("expected status, memory failure and broadcast");
    };
    assert_eq!(status["method"], "update_session_status");
    assert_eq!(status["outcome"], "ok");
    assert_eq!(failure["collaborator"], "memory_manager");
    assert_eq!(failure["outcome"], "failed");
    assert_eq!(broadcast["method"], "broadcast_event");
    assert_eq!(broadcast["outcome"], "ok");
    with_hook_database(async |pool| {
        let (verdict, setups, _) = measure(&row, pool, Fault::for_row(&row)?).await?;
        assert_eq!(setups, 2);
        assert!(verdict.starts_with("unmeasured | "), "{verdict}");
        assert!(
            verdict.contains("committed awaiting_handoff before broadcast"),
            "{verdict}"
        );
        Ok(())
    })
}

#[test]
fn production_hook_corpus_code_index_effect_order() -> Result<()> {
    let row = corpus()?
        .into_iter()
        .find(|row| row["id"] == "failing-code-index-trigger")
        .context("recorded index notification failure")?;
    let calls = row["expect"]["collaborator_calls"]
        .as_array()
        .context("ordered collaborator calls")?;
    let order: Vec<_> = calls
        .iter()
        .filter_map(|call| match call["method"].as_str()? {
            method @ ("record_tool_call" | "notify_file_changed" | "broadcast_event") => {
                Some((method, call["outcome"].as_str()?))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        order,
        [
            ("record_tool_call", "ok"),
            ("notify_file_changed", "failed"),
            ("broadcast_event", "ok")
        ]
    );
    with_hook_database(async |pool| {
        let (verdict, setups, _) = measure(&row, pool, Fault::for_row(&row)?).await?;
        assert_eq!(setups, 2);
        assert!(verdict.starts_with("unmeasured | "), "{verdict}");
        assert!(
            verdict.contains("committed file modification before broadcast"),
            "{verdict}"
        );
        Ok(())
    })
}

#[test]
fn production_hook_corpus_terminal_registry_effect_order() -> Result<()> {
    let row = corpus()?
        .into_iter()
        .find(|row| row["id"] == "failing-terminal-runtime-registry")
        .context("recorded terminal registry failure")?;
    let calls = row["expect"]["collaborator_calls"]
        .as_array()
        .context("ordered collaborator calls")?;
    let order: Vec<_> = calls
        .iter()
        .filter_map(|call| match call["method"].as_str()? {
            method @ ("update_context_usage" | "(attribute read)" | "broadcast_event") => {
                Some((method, call["outcome"].as_str()?))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        order,
        [
            ("update_context_usage", "ok"),
            ("(attribute read)", "failed"),
            ("broadcast_event", "ok")
        ]
    );
    with_hook_database(async |pool| {
        let (verdict, setups, _) = measure(&row, pool, Fault::for_row(&row)?).await?;
        assert_eq!(setups, 2);
        assert!(verdict.starts_with("unmeasured | "), "{verdict}");
        assert!(
            verdict.contains("fresh context resets before broadcast: 0"),
            "{verdict}"
        );
        Ok(())
    })
}

#[test]
fn production_hook_corpus_broadcaster_effect_order() -> Result<()> {
    let row = corpus()?
        .into_iter()
        .find(|row| row["id"] == "failing-broadcaster")
        .context("recorded broadcaster failure")?;
    let calls = row["expect"]["collaborator_calls"]
        .as_array()
        .context("ordered collaborator calls")?;
    let order: Vec<_> = calls
        .iter()
        .filter_map(|call| match call["method"].as_str()? {
            method @ ("record_tool_start" | "broadcast_event") => {
                Some((method, call["outcome"].as_str()?))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        order,
        [("record_tool_start", "ok"), ("broadcast_event", "failed")]
    );
    with_hook_database(async |pool| {
        let (verdict, setups, _) = measure(&row, pool, Fault::for_row(&row)?).await?;
        assert_eq!(setups, 2);
        assert!(verdict.starts_with("unmeasured | "), "{verdict}");
        assert!(
            verdict.contains("committed tool start before broadcast"),
            "{verdict}"
        );
        Ok(())
    })
}

#[test]
fn production_hook_corpus_rejects_changed_decision() -> Result<()> {
    let id = "claude-pre-tool-use";
    let mut row = corpus()?
        .into_iter()
        .find(|row| row["id"] == id)
        .context("recorded allow decision")?;
    assert_eq!(row["expect"]["native_output"]["continue"], true);
    row["expect"]["native_output"]["continue"] = json!(false);
    let expected = expected_verdicts(CaseKind::Ordinary)
        .remove(id)
        .context("pinned verdict")?;
    with_hook_database(async |pool| {
        let (_, _, verdict) = measure(&row, pool, Fault::None).await?;
        let error = check_verdicts(
            &BTreeMap::from([(id.to_owned(), expected)]),
            &BTreeMap::from([(id.to_owned(), verdict)]),
        )
        .expect_err("changed decision should fail the pinned comparison");
        assert!(
            error.to_string().contains("native_output.continue"),
            "{error}"
        );
        Ok(())
    })
}

#[test]
fn production_hook_corpus_ordinary_matrix() -> Result<()> {
    assert_eq!(run_matrix(CaseKind::Ordinary)?, (43, 82));
    Ok(())
}

#[test]
fn production_hook_corpus_failure_matrix() -> Result<()> {
    assert_eq!(run_matrix(CaseKind::Failure)?, (22, 39));
    Ok(())
}

#[test]
fn production_hook_corpus_direct_setup() -> Result<()> {
    let rows = corpus()?;
    let row = rows
        .iter()
        .find(|row| row["id"] == "direct-before-tool-selection")
        .context("recorded direct event")?;
    assert_eq!(case_kind(row)?, CaseKind::Direct);
    assert!(row.get("hook_type").is_none());
    with_hook_database(async |pool| {
        let mut replay =
            RouteReplay::for_case(Arc::clone(&pool), row, ConfigEpoch::unpublished()).await?;
        let setups = deliver_setups(&mut replay, row).await?;
        let sessions = session_evidence(&pool, replay.hub).await?;
        shutdown(Some(replay.served)).await;
        assert_eq!(setups, 2);
        assert_eq!(sessions, [("active".to_owned(), true)]);
        println!(
            "direct-before-tool-selection | direct only | {setups} ordered setups | no adapter route"
        );
        Ok(())
    })
}

fn run_matrix(kind: CaseKind) -> Result<(usize, usize)> {
    let mut measured = 0;
    let mut setups = 0;
    let mut verdicts = BTreeMap::new();
    let mut observed = BTreeMap::new();
    let mut failures = Vec::new();
    for row in corpus()? {
        if case_kind(&row)? != kind {
            continue;
        }
        let id = row["id"].as_str().context("case ID")?;
        let result = with_hook_database(async |pool| {
            let fault = Fault::for_row(&row)?;
            let (details, count, verdict) = measure(&row, pool, fault).await?;
            setups += count;
            measured += 1;
            *verdicts.entry(verdict.label()).or_insert(0) += 1;
            ensure!(
                observed.insert(id.to_owned(), verdict).is_none(),
                "duplicate case {id}"
            );
            println!("{id} | {details}");
            Ok(())
        });
        if let Err(error) = result {
            println!("{id} | harness error | {error:#}");
            failures.push(id.to_owned());
        }
    }
    println!("{kind:?} native route: {measured} cases, {setups} ordered setups, {verdicts:?}");
    ensure!(
        failures.is_empty(),
        "{kind:?} corpus harness errors: {failures:?}"
    );
    check_verdicts(&expected_verdicts(kind), &observed)?;
    Ok((measured, setups))
}
