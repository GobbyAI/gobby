//! Which deliveries may call as their session, and what the hook fills into a call.

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use gobby_workflows::definitions::Delivery;
use gobby_workflows::engine::receipt_effects::StagedEffects;
use serde_json::json;
use uuid::Uuid;

use super::super::preparation::tests::unconnected_pool;
use super::*;

/// An installed-scope evaluator these rows never reach: none makes a memory write.
fn no_scope() -> Arc<InstalledScope> {
    Arc::new(InstalledScope::fixture(unconnected_pool()))
}

const SESSION: Uuid = Uuid::from_u128(0xa1);
const PROJECT: Uuid = Uuid::from_u128(0xb1);
const MACHINE: Uuid = Uuid::from_u128(0xd1);

/// A hook of this machine, bound to a row of its own project whose agent matches.
fn delivery() -> InlineMcpDelivery {
    InlineMcpDelivery {
        session_id: Some(SESSION),
        binding: Some(SessionBinding {
            session_id: SESSION,
            machine_id: MACHINE,
            project_id: PROJECT,
            source: "codex".to_owned(),
            external_id: "synthetic-conversation".to_owned(),
            agent_matches: true,
        }),
        project: PassProject::Project(PROJECT),
        checkout_origin: EpochScope::Local,
        deadline: Instant::now() + Duration::from_secs(30),
        prompt: Some("the prompt".to_owned()),
        project_path: Some("/synthetic/project".to_owned()),
    }
}

fn unmatched() -> InlineMcpDelivery {
    let mut delivery = delivery();
    if let Some(bound) = delivery.binding.as_mut() {
        bound.agent_matches = false;
    }
    delivery
}

/// Why a call of `delivery` fails over a table that was never filled: a delivery that may call
/// gets as far as the table.
async fn refused(delivery: &InlineMcpDelivery) -> &'static str {
    let calls = BoundCalls::new(
        unconnected_pool(),
        NativeToolsSlot::default(),
        no_scope(),
        delivery,
    );
    match calls.call("synthetic", "tool", &Map::new(), None).await {
        Err(BoundCallError::NoResult(reason)) => reason,
        Err(BoundCallError::Reported(_)) | Ok(_) => panic!("an empty table answered a call"),
    }
}

#[tokio::test]
async fn only_a_hook_of_this_machine_calls_as_its_own_session() {
    assert_eq!(
        refused(&delivery()).await,
        "the tool is not available to this hook",
        "control: this hook may call"
    );
    let cases = [
        (
            "a node's hook",
            InlineMcpDelivery {
                checkout_origin: EpochScope::Remote(MACHINE),
                ..delivery()
            },
        ),
        ("an agent that is not the row's", unmatched()),
        (
            "a row of another project",
            InlineMcpDelivery {
                project: PassProject::Project(Uuid::from_u128(0xb2)),
                ..delivery()
            },
        ),
        (
            "a hook with no project",
            InlineMcpDelivery {
                project: PassProject::GlobalOnly,
                ..delivery()
            },
        ),
        (
            "a pass for another session",
            InlineMcpDelivery {
                session_id: Some(Uuid::from_u128(0xa2)),
                ..delivery()
            },
        ),
        (
            "a hook with no row",
            InlineMcpDelivery {
                binding: None,
                ..delivery()
            },
        ),
    ];
    for (case, delivery) in cases {
        assert_eq!(refused(&delivery).await, NO_CALLER, "{case}");
    }
}

#[tokio::test]
async fn a_call_with_no_time_left_is_not_started() {
    let calls = BoundCalls::new(
        unconnected_pool(),
        NativeToolsSlot::default(),
        no_scope(),
        &delivery(),
    );
    let answer = calls
        .call("synthetic", "tool", &Map::new(), Some(Duration::ZERO))
        .await;
    assert!(matches!(
        answer,
        Err(BoundCallError::NoResult("the call ran out of time"))
    ));
}

#[tokio::test]
async fn the_hook_fills_only_what_the_rule_left_out() {
    let delivery = delivery();
    let calls = BoundCalls::new(
        unconnected_pool(),
        NativeToolsSlot::default(),
        no_scope(),
        &delivery,
    );
    let session = delivery.binding.as_ref().expect("the hook has a row");
    let filled = |arguments: Value| {
        let Value::Object(arguments) = arguments else {
            unreachable!("the arguments are an object")
        };
        Value::Object(calls.filled(session, &arguments))
    };
    let own = SESSION.to_string();

    assert_eq!(
        filled(json!({"project_path": "", "prompt_text": null})),
        json!({
            "session_id": own,
            "prompt_text": "the prompt",
            "project_path": "/synthetic/project",
            "query": "the prompt",
        })
    );
    let given = json!({
        "session_id": "the rule's session",
        "prompt_text": "the rule's prompt",
        "project_path": "/the/rule/path",
        "query": "the rule's query",
    });
    assert_eq!(filled(given.clone()), given);
    assert_eq!(
        filled(json!({"prompt_text": ""})),
        json!({
            "session_id": own,
            "prompt_text": "",
            "project_path": "/synthetic/project",
        }),
        "a blank prompt makes no query"
    );
}

#[tokio::test]
async fn only_a_hook_that_may_call_is_given_late_results() {
    let results = Arc::new(InlineResults::default());
    let call = InlineMcpCall {
        rule_id: Uuid::from_u128(0xc1),
        rule_name: "synthetic-rule".to_owned(),
        server: "synthetic-server".to_owned(),
        tool: "synthetic-tool".to_owned(),
        arguments: Map::new(),
        background: false,
        block_on_failure: false,
        block_on_success: false,
        timeout_seconds: None,
        success_variable: None,
        delivery: Delivery::Eager,
    };
    let key = CallKey::new(SESSION, &call);
    let Lookup::Started(run, _running) = results.lookup(&key, Instant::now()) else {
        panic!("nothing is held yet")
    };
    assert_eq!(results.settle(&key, &call), InlineMcpOutcome::Pending);
    run.fill(json!("answer"));

    let port = |delivery: &InlineMcpDelivery| {
        InlineMcpPort::new(
            unconnected_pool(),
            NativeToolsSlot::default(),
            no_scope(),
            Arc::clone(&results),
            delivery,
        )
    };
    assert_eq!(port(&unmatched()).take_late().await, []);
    assert_eq!(port(&delivery()).take_late().await.len(), 1);
}

/// Text that must never reach an error or a log line.
const PAYLOAD: &str = "synthetic-payload-text";

/// One delivery's port over a pool that never connects, so every record read fails.
fn unread_port(delivery: &InlineMcpDelivery) -> InlineMcpPort {
    InlineMcpPort::new(
        unconnected_pool(),
        NativeToolsSlot::default(),
        no_scope(),
        Arc::new(InlineResults::default()),
        delivery,
    )
}

fn surfaced() -> Value {
    json!({"memories": [
        {"id": "memory-a", "content": "First memory."},
        {"id": "memory-b", "content": "Second memory."},
    ]})
}

/// RED 5160 row 18, C5 (FAIL at RED: text missing). The record read fails: the memories still
/// show, and nothing at all is staged.
#[tokio::test]
async fn row_18_a_failed_record_read_shows_the_items_and_stages_nothing() {
    let port = unread_port(&delivery());
    let text = port
        .format("gobby-memory", "surface_memories", &surfaced())
        .await
        .expect("formats")
        .unwrap_or_default();
    assert!(text.contains("First memory."), "{text:?}");
    assert!(text.contains("Second memory."), "{text:?}");
    assert!(port.take_staged() == StagedEffects::default());
}

/// RED 5160 row 19 at the port, C1 (FAIL at RED: text missing). A hook whose agent does not
/// match calls as nobody: it reads no record and stages nothing, and its items still show.
#[tokio::test]
async fn row_19_a_hook_whose_agent_does_not_match_reads_and_stages_nothing() {
    let port = unread_port(&unmatched());
    let text = port
        .format("gobby-memory", "surface_memories", &surfaced())
        .await
        .expect("formats")
        .unwrap_or_default();
    assert!(text.contains("First memory."), "{text:?}");
    assert!(port.take_staged() == StagedEffects::default());
}

/// A migrated test-hub database whose session row carries `variables`.
async fn seeded_hub(variables: &Value) -> anyhow::Result<(RunDatabase, Arc<Pool>)> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = tokio::task::spawn_blocking(move || {
        let identity = schema_identity();
        start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )
    })
    .await??;
    let pool = Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-inline-mcp-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?);
    let client = pool.get().await?;
    client
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash) VALUES
                 ('00000000-0000-0000-0000-000000000001', 'inline-mcp@example.test', 'Fixture',
                  'fixture');
             INSERT INTO machines (id, hostname, owner_user_id) VALUES
                 ('{MACHINE}', 'inline-mcp', '00000000-0000-0000-0000-000000000001');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'inline-mcp-home');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                 status) VALUES
                 ('{SESSION}', 'synthetic-conversation', '{MACHINE}', 'codex', '{PROJECT}', 1,
                  'active');"
        ))
        .await?;
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2::text::jsonb)",
            &[&SESSION, &variables.to_string()],
        )
        .await?;
    drop(client);
    Ok((database, pool))
}

/// RED 5160 row 19 on the hub, C1 and H1 (FAIL at RED: text missing). The record is one the read
/// can reach: the matching hook leaves out the memory shown one surfacing ago and stages its
/// record, which proves the read; the hook whose agent does not match shows both memories,
/// stages nothing, and leaves the row as seeded.
#[tokio::test]
async fn row_19_on_the_hub_only_the_matching_hook_reads_and_stages_the_record() -> anyhow::Result<()>
{
    let seeded = json!({"surfaced_memory_ids": ["memory-a@1"], "_memory_surface_seq": 1});
    let (_database, pool) = seeded_hub(&seeded).await?;
    let port = |delivery: &InlineMcpDelivery| {
        InlineMcpPort::new(
            Arc::clone(&pool),
            NativeToolsSlot::default(),
            no_scope(),
            Arc::new(InlineResults::default()),
            delivery,
        )
    };

    let matched = port(&delivery());
    let text = matched
        .format("gobby-memory", "surface_memories", &surfaced())
        .await
        .map_err(anyhow::Error::msg)?
        .unwrap_or_default();
    assert!(text.contains("Second memory."), "{text:?}");
    assert!(
        !text.contains("First memory."),
        "the record was read: {text:?}"
    );
    assert!(
        matched.take_staged() != StagedEffects::default(),
        "the matching hook stages its record"
    );

    let unmatched = port(&unmatched());
    let text = unmatched
        .format("gobby-memory", "surface_memories", &surfaced())
        .await
        .map_err(anyhow::Error::msg)?
        .unwrap_or_default();
    assert!(text.contains("First memory."), "{text:?}");
    assert!(text.contains("Second memory."), "{text:?}");
    assert!(unmatched.take_staged() == StagedEffects::default());

    let stored: String = pool
        .get()
        .await?
        .query_one(
            "SELECT variables::text FROM session_variables WHERE session_id = $1",
            &[&SESSION],
        )
        .await?
        .get(0);
    assert_eq!(serde_json::from_str::<Value>(&stored)?, seeded);
    Ok(())
}

/// Collects what the port logs.
#[derive(Clone, Default)]
struct LogOutput(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogOutput {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn an_inline_failure_logs_its_variant_and_safe_reason() {
    let output = LogOutput::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer({
            let output = output.clone();
            move || output.clone()
        })
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let port = unread_port(&delivery());
    let call = InlineMcpCall {
        rule_id: Uuid::from_u128(0xc1),
        rule_name: "synthetic-rule".to_owned(),
        server: "synthetic-server".to_owned(),
        tool: "synthetic-tool".to_owned(),
        arguments: Map::from_iter([("secret".to_owned(), json!(PAYLOAD))]),
        background: false,
        block_on_failure: true,
        block_on_success: false,
        timeout_seconds: None,
        success_variable: None,
        delivery: Delivery::Eager,
    };
    let reason = "the tool is not available to this hook";
    assert_eq!(
        port.dispatch(&call).await,
        InlineMcpOutcome::Failed(reason.into())
    );
    port.shared(&call).await;
    warn_failed(&call, &BoundCallError::Reported(json!({"error": PAYLOAD})));
    let logged = String::from_utf8(output.0.lock().expect("log").clone()).expect("utf-8");
    assert_eq!(
        logged
            .lines()
            .filter(|line| {
                line.contains("inline tool call failed")
                    && line.contains("NoResult")
                    && line.contains(reason)
            })
            .count(),
        2,
        "{logged}"
    );
    assert!(logged.contains("Reported") && logged.contains("the tool reported a failure"));
    assert!(!logged.contains(PAYLOAD), "{logged}");
}

#[test]
fn inline_call_config_rejects_out_of_range_values() {
    let defaults = InlineLimits::read(&Map::new()).expect("default inline limits");
    assert_eq!(defaults.wait, Duration::from_secs(10));
    assert_eq!(defaults.shared, Duration::from_secs(30));
    assert_eq!(defaults.credential_ttl, 30);
    for (key, min, max, below, above) in [
        (
            "hooks.inline_mcp_wait_seconds",
            json!(0.1),
            json!(30),
            json!(0),
            json!(30.1),
        ),
        (
            "hooks.inline_mcp_shared_timeout_seconds",
            json!(0.1),
            json!(120),
            json!(0),
            json!(120.1),
        ),
        (
            "hooks.inline_mcp_credential_ttl_seconds",
            json!(1),
            json!(60),
            json!(0),
            json!(61),
        ),
    ] {
        let read = |value| InlineLimits::read(&Map::from_iter([(key.to_owned(), value)]));
        assert!(read(min).is_ok(), "{key} minimum");
        assert!(read(max).is_ok(), "{key} maximum");
        assert_eq!(read(below).err(), Some(key));
        assert_eq!(read(above).err(), Some(key));
    }
}

#[tokio::test]
async fn inline_mcp_reads_live_config_patches_and_refuses_an_invalid_stored_value()
-> anyhow::Result<()> {
    use gobby_core::family::{ConfigEpoch, ContextParts, FamilyContext, config_channel};
    use gobby_runtime::{ConfigPatchAuthority, ConfigPatcher};

    let (_database, pool) = seeded_hub(&json!({})).await?;
    let home = tempfile::tempdir()?;
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let context = FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::clone(&pool)),
        config,
        home: home.path().to_owned(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions: Default::default(),
    });
    let token = gobby_core::grant::deployment_token(home.path());
    let client = pool.get().await?;
    let revision: i64 = client
        .query_one("SELECT revision FROM config_state", &[])
        .await?
        .get(0);
    client
        .execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ($1, 1, $2)",
            &[&token, &Uuid::new_v4().to_string()],
        )
        .await?;
    client
        .execute(
            "INSERT INTO config_active_state (deployment_token, revision, state)
         VALUES ($1, $2, $3)",
            &[
                &token,
                &revision,
                &json!({"desired_values": {}, "active_values": {},
            "desired_overrides": {}, "pending_restart_keys": [], "failed_live_keys": {},
            "desired_bindings": {}, "active_bindings": {}}),
            ],
        )
        .await?;
    drop(client);

    let patcher = ConfigPatcher::new(Arc::clone(&pool), &context);
    let patch = json!({
        "expected_revision": revision,
        "values": {"hooks.inline_mcp_wait_seconds": 4.5,
                   "hooks.inline_mcp_shared_timeout_seconds": 15,
                   "hooks.inline_mcp_credential_ttl_seconds": 12}
    });
    let apply = async {
        let answer = patcher.patch(ConfigPatchAuthority::Operator, &patch).await;
        anyhow::ensure!(answer.get("error").is_none(), "inline config patch failed");
        Ok::<(), anyhow::Error>(())
    };
    // Mirror publication after all three values become visible to a separate connection.
    let publish = async {
        let client = pool.get().await?;
        let committed_revision = revision + 1;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let updated = client.execute(
                    "UPDATE config_active_state a SET revision = $2,
                         state = jsonb_set(a.state, '{active_values}', changes.active_values)
                     FROM (SELECT jsonb_object_agg(key, value::jsonb) AS active_values FROM config_store
                           WHERE revision = $2 HAVING count(*) = 3) changes
                     WHERE a.deployment_token = $1",
                    &[&token, &committed_revision],
                ).await?;
                if updated == 1 {
                    return Ok::<(), anyhow::Error>(());
                }
            }
        }).await?
    };
    tokio::try_join!(apply, publish)?;
    let epoch = context.config_epoch();
    assert_eq!(epoch.revision, revision + 1);
    let port = unread_port(&delivery()).with_config(&epoch.active_values);
    let limits = port.calls.limits.expect("published hook limits");
    assert_eq!(limits.wait, Duration::from_millis(4500));
    assert_eq!(limits.shared, Duration::from_secs(15));
    assert_eq!(limits.credential_ttl, 12);

    let client = pool.get().await?;
    assert_eq!(client.execute(
        "UPDATE config_store SET value = '61' WHERE key = 'hooks.inline_mcp_credential_ttl_seconds'",
        &[],
    ).await?, 1);
    drop(client);
    let answer = tokio::time::timeout(
        Duration::from_secs(5),
        patcher.patch(
            ConfigPatchAuthority::Operator,
            &json!({
                "expected_revision": epoch.revision,
                "values": {"hooks.inline_mcp_wait_seconds": 5}
            }),
        ),
    )
    .await?;
    assert_eq!(answer["error"]["code"], "validation_error");
    assert!(
        answer["error"]["path"]
            .to_string()
            .contains("inline_mcp_credential_ttl_seconds")
    );
    assert_eq!(context.config_epoch(), epoch);
    Ok(())
}

/// RED 5160 row 2 at the port (FAIL at RED: no error). A malformed result is an error that names
/// the tool, and neither the error nor the log quotes the payload.
#[tokio::test]
async fn row_2_a_malformed_result_errors_and_logs_without_payload_text() {
    let output = LogOutput::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer({
            let output = output.clone();
            move || output.clone()
        })
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    let port = unread_port(&delivery());
    let malformed = json!({"tools": [PAYLOAD]});
    let lessons = json!({"lessons": [{"memory_id": "lesson-a", "do": [PAYLOAD]}]});
    let tools = port.format("synthetic", "list_tools", &malformed).await;
    let review = port
        .format(
            "gobby-review-learning",
            "recall_review_lessons_for_files",
            &lessons,
        )
        .await;
    drop(guard);

    for (tool, outcome) in [
        ("list_tools", tools),
        ("recall_review_lessons_for_files", review),
    ] {
        let error = outcome.expect_err(tool);
        assert!(error.contains(tool), "{error}");
        assert!(!error.contains(PAYLOAD), "{error}");
    }
    let logged = String::from_utf8(output.0.lock().expect("log").clone()).expect("utf-8");
    assert!(logged.contains("list_tools"), "{logged}");
    assert!(!logged.contains(PAYLOAD), "{logged}");
}

/// 10e: a memory write's scope evaluation is bounded by the policy limit, and a shorter call
/// limit caps it.
#[test]
fn a_short_call_limit_caps_the_scope_evaluation() {
    let short = Duration::from_millis(250);
    assert_eq!(scope_budget(Some(short)), short, "the call's shorter limit");
    assert_eq!(
        scope_budget(None),
        PREFLIGHT_TIMEOUT,
        "no limit: the policy's"
    );
    assert_eq!(
        scope_budget(Some(PREFLIGHT_TIMEOUT * 2)),
        PREFLIGHT_TIMEOUT,
        "a longer limit never extends the policy's"
    );
}
