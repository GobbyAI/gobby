use std::process::Command;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::routing::post;
use gobby_workflows::event::{HookDecision, HookResponse};
use regex::Regex;
use serde_json::Map;

use super::*;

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

async fn webhook_epoch(row: &Value) -> Result<(ConfigEpoch, Option<WebhookFixture>)> {
    let Some(webhook) = row.get("webhook") else {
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
        Value::Object(fields) => fields.values_mut().for_each(canonicalize),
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

async fn measure(row: &Value, pool: Arc<Pool>) -> Result<(String, usize)> {
    let (epoch, webhook) = webhook_epoch(row).await?;
    let mut replay = RouteReplay::for_case(Arc::clone(&pool), row, epoch).await?;
    let hub = replay.hub;
    let setup = row["setup"].as_array().context("ordered setup")?;
    for (index, delivery) in setup.iter().enumerate() {
        let (status, _) = replay.deliver(delivery, hub).await?;
        ensure!(
            status == StatusCode::OK,
            "setup delivery {index} returned {status}"
        );
        replay.observation.take();
    }

    let machine = node_checkout(row)?.map_or(hub, |(machine, _)| machine);
    let before = session_evidence(&pool, machine).await?;
    let (status, mut body) = replay.deliver(row, machine).await?;
    let after = session_evidence(&pool, machine).await?;
    let captured = replay.observation.take();
    shutdown(Some(replay.served)).await;
    let expected = &row["expect"];
    let mut differences = Vec::new();
    let mut unwitnessed = Vec::new();
    if expected["raised"].is_null() {
        if status != StatusCode::OK {
            differences.push(format!("HTTP status {status} (native ingress/claim)"));
        } else {
            let object = body.as_object_mut().context("native response object")?;
            object.remove("_gobby_session_credential");
            object.remove("_gobby_delivery_receipt");
            canonicalize(&mut body);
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
        [] if expected["raised"].is_null() && status == StatusCode::OK => {
            anyhow::bail!("native event and response capture missing for successful delivery");
        }
        [] if expected["raised"].is_null() => unwitnessed.push("native event and response"),
        [] => {}
        _ => anyhow::bail!("multiple broadcasts for one target delivery"),
    }
    if let Some(webhook) = webhook {
        let count = webhook.calls.load(Ordering::Relaxed);
        if count != 1 {
            differences.push(format!(
                "webhook requests expected 1, observed {count} (native HookWebhooks)"
            ));
        }
    }
    let verdict = if differences.is_empty() && unwitnessed.is_empty() {
        "match"
    } else if differences.is_empty() {
        "unmeasured"
    } else {
        "mismatch"
    };
    Ok((
        format!(
            "{verdict} | {} | {} | {} | sessions (status, saved CLI owner): {before:?} -> {after:?}",
            response_owner(row),
            differences.join(", "),
            unwitnessed.join(", ")
        ),
        setup.len(),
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
    assert_eq!((cases, setups), (22, 41));
    Ok(())
}

#[test]
fn production_hook_corpus_clean_delivery_cannot_prove_a_fault() -> Result<()> {
    let row = corpus()?
        .into_iter()
        .find(|row| row["id"] == "failing-webhook-dispatcher")
        .context("recorded dispatcher failure")?;
    with_hook_database(async |pool| {
        let (verdict, setups) = measure(&row, pool).await?;
        assert_eq!(setups, 2);
        assert!(verdict.starts_with("unmeasured | "), "{verdict}");
        Ok(())
    })
}

#[test]
fn production_hook_corpus_ordinary_matrix() -> Result<()> {
    let mut measured = 0;
    let mut setups = 0;
    let mut verdicts = BTreeMap::new();
    let mut failures = Vec::new();
    for row in corpus()? {
        if case_kind(&row)? != CaseKind::Ordinary {
            continue;
        }
        let id = row["id"].as_str().context("case ID")?;
        let result = with_hook_database(async |pool| {
            let (verdict, count) = measure(&row, pool).await?;
            setups += count;
            measured += 1;
            let class = verdict
                .split(" | ")
                .next()
                .context("case verdict")?
                .to_owned();
            *verdicts.entry(class).or_insert(0) += 1;
            println!("{id} | {verdict}");
            Ok(())
        });
        if let Err(error) = result {
            println!("{id} | harness error | {error:#}");
            failures.push(id.to_owned());
        }
    }
    println!("ordinary native route: {measured} cases, {setups} ordered setups, {verdicts:?}");
    ensure!(
        failures.is_empty(),
        "ordinary corpus harness errors: {failures:?}"
    );
    assert_eq!(measured, 43);
    Ok(())
}
