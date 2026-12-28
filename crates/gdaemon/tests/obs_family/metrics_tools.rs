use super::*;

use gobby_core::mcp::{ToolCaller, ToolContext, ToolError, ToolRegistry};
use gobby_daemon::mcp::registry_hook::{ServeDeps, production_registry};

async fn replay(name: &str) -> Result<()> {
    let case = Case::load(format!("obs_mcp_metrics_{name}"))?;
    let db = open_db().await?;
    if case.fixture["seed"].is_array() {
        case.seed(&db).await?;
    }
    let registry = metric_registry(&db)?;
    let context = match case.fixture["credential"].as_str() {
        Some("operator") => ToolContext {
            caller: Some(ToolCaller::Browser {
                user_id: USER.to_string(),
            }),
            ..ToolContext::default()
        },
        Some("session:caller") => session_context(case.project),
        other => anyhow::bail!("unexpected metric tool credential {other:?}"),
    };
    let invocation = &case.fixture["invocation"];
    let tool = invocation["tool"]
        .as_str()
        .context("recorded metrics tool")?;
    let mut arguments = invocation["arguments"].clone();
    if arguments["session_id"] == "@session_id:caller@" {
        db.client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, project_id, source)
                 VALUES ($1, 'synthetic-metrics-caller', $2, $3, 'codex')",
                &[&SESSION, &MACHINE, &case.project],
            )
            .await?;
        arguments["session_id"] = json!(SESSION);
    }
    let answer = registry
        .call("gobby-metrics", tool, context, arguments)
        .await;
    let expected = &case.fixture["response"];
    if expected["success"] == true {
        case.assert_tool_result(&expected["result"], &answer?);
    } else if expected["error_code"] == "INVALID_ARGUMENTS" {
        let Err(ToolError::InvalidArguments(message)) = answer else {
            panic!("expected invalid arguments for {tool}, got {answer:?}");
        };
        let unknown = invocation["arguments"].as_object().context("arguments")?;
        for field in unknown.keys() {
            assert!(message.contains(field), "missing {field} in {message:?}");
        }
    } else {
        assert_failure(
            answer,
            expected["error"].as_str().context("recorded error")?,
        );
    }
    Ok(())
}

#[tokio::test]
async fn usage_ledger_refuses_foreign_task() -> Result<()> {
    let case = Case::load("obs_usage_ledger_browser_foreign_task".to_owned())?;
    let db = open_db().await?;
    case.seed(&db).await?;
    let registry = metric_registry(&db)?;
    let detail = case.fixture["response"]["body"]["detail"]
        .as_str()
        .context("recorded foreign task refusal")?;
    let task = &case.fixture["request"]["query"]["task_id"];
    assert_failure(
        registry
            .call(
                "gobby-metrics",
                "get_usage_ledger",
                session_context(case.project),
                json!({"task_id": task}),
            )
            .await,
        detail,
    );
    Ok(())
}

#[tokio::test]
async fn success_rate_without_project_is_null_even_for_a_bound_caller() -> Result<()> {
    let case = Case::load("obs_mcp_metrics_success_rate_hit".to_owned())?;
    let db = open_db().await?;
    case.seed(&db).await?;
    let registry = metric_registry(&db)?;
    let mut arguments = case.fixture["invocation"]["arguments"].clone();
    let with_project = registry
        .call(
            "gobby-metrics",
            "get_tool_success_rate",
            session_context(case.project),
            arguments.clone(),
        )
        .await?;
    case.assert_tool_result(&case.fixture["response"]["result"], &with_project);
    arguments
        .as_object_mut()
        .context("arguments")?
        .remove("project_id");
    let without_project = registry
        .call(
            "gobby-metrics",
            "get_tool_success_rate",
            session_context(case.project),
            arguments,
        )
        .await?;
    assert_eq!(
        without_project,
        json!({
            "server_name": "synthetic-server-alpha",
            "tool_name": "synthetic_tool_alpha",
            "success_rate": null,
        })
    );
    Ok(())
}

fn assert_failure(answer: Result<Value, ToolError>, expected: &str) {
    match answer {
        Err(ToolError::Failed { message, .. }) => assert_eq!(message, expected),
        other => panic!("expected tool failure {expected:?}, got {other:?}"),
    }
}

pub(super) fn metric_registry(db: &TestDb) -> Result<ToolRegistry> {
    Ok(production_registry(&mut ServeDeps {
        pool: Arc::clone(&db.pool),
        services: &mut Extensions::new(),
        composer_release: None,
        #[cfg(unix)]
        worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
            tokio::sync::watch::channel(None).1,
        ),
    })?)
}

fn session_context(project: Uuid) -> ToolContext {
    ToolContext {
        project_id: Some(project.to_string()),
        session_id: Some(SESSION.to_string()),
        caller: Some(ToolCaller::Session {
            session_id: SESSION.to_string(),
            user_id: Some(USER.to_string()),
            project_id: project.to_string(),
        }),
        ..ToolContext::default()
    }
}

async fn metrics_count(db: &TestDb, project: Uuid) -> Result<i64> {
    Ok(db
        .client
        .query_one(
            "SELECT COUNT(*) FROM tool_metrics WHERE project_id = $1",
            &[&project],
        )
        .await?
        .try_get(0)?)
}

async fn archived_counts(db: &TestDb, project: Uuid) -> Result<(i64, i64, i64)> {
    let row = db
        .client
        .query_one(
            "SELECT COALESCE(SUM(call_count), 0)::bigint,
                COALESCE(SUM(success_count), 0)::bigint,
                COALESCE(SUM(failure_count), 0)::bigint
         FROM tool_metrics_daily WHERE project_id = $1",
            &[&project],
        )
        .await?;
    Ok((row.get(0), row.get(1), row.get(2)))
}

#[tokio::test]
async fn metrics_mutations_are_project_scoped_and_fenced() -> Result<()> {
    let case = Case::load("obs_mcp_metrics_cleanup_old_metrics".to_owned())?;
    let db = open_db().await?;
    case.seed(&db).await?;
    let seed_metric = "INSERT INTO tool_metrics (id, project_id, server_name, tool_name,
                                 call_count, last_called_at)
                       VALUES (gen_random_uuid(), $1, 'synthetic-server-alpha',
                               'synthetic_tool_beta', 1, now() - interval '90 days')";
    db.client.execute(seed_metric, &[&db.other_project]).await?;
    let registry = metric_registry(&db)?;
    // The Python fixture authorizes a fleet-wide operator call. Native MCP requires a project.
    assert_eq!(case.fixture["response"]["result"]["deleted_count"], 3);
    for (name, arguments, error) in [
        (
            "reset_metrics",
            json!({"tool_name": "synthetic_tool_beta"}),
            "A project context is required to reset metrics",
        ),
        (
            "reset_tool_metrics",
            json!({}),
            "A project context is required to reset metrics",
        ),
        (
            "cleanup_old_metrics",
            case.fixture["invocation"]["arguments"].clone(),
            "A project context is required to clean up metrics",
        ),
    ] {
        assert_failure(
            registry
                .call("gobby-metrics", name, ToolContext::default(), arguments)
                .await,
            error,
        );
        assert_eq!(metrics_count(&db, case.project).await?, 4, "{name}");
        assert_eq!(metrics_count(&db, db.other_project).await?, 1, "{name}");
        assert_eq!(
            archived_counts(&db, case.project).await?,
            (0, 0, 0),
            "{name}"
        );
        assert_eq!(
            archived_counts(&db, db.other_project).await?,
            (0, 0, 0),
            "{name}"
        );
    }
    // The Python project-argument fixture fails at REST ingress. The direct native
    // registry must also refuse a project override on each mutation.
    let override_case = Case::load("obs_mcp_metrics_reset_metrics_project_argument".to_owned())?;
    assert_eq!(
        override_case.fixture["response"]["detail"]["error_code"],
        "project_scope_unresolved"
    );
    for (name, mut arguments) in [
        (
            "reset_metrics",
            override_case.fixture["invocation"]["arguments"].clone(),
        ),
        ("reset_tool_metrics", json!({})),
        ("cleanup_old_metrics", json!({"retention_days": 7})),
    ] {
        arguments["project_id"] = json!(db.other_project);
        let result = registry
            .call(
                "gobby-metrics",
                name,
                session_context(case.project),
                arguments,
            )
            .await;
        assert!(
            matches!(result, Err(ToolError::InvalidArguments(_))),
            "{name} accepted project override: {result:?}"
        );
        assert_eq!(metrics_count(&db, case.project).await?, 4);
        assert_eq!(metrics_count(&db, db.other_project).await?, 1);
        assert_eq!(archived_counts(&db, case.project).await?, (0, 0, 0));
        assert_eq!(archived_counts(&db, db.other_project).await?, (0, 0, 0));
    }
    db.client
        .batch_execute(
            "ALTER TABLE tool_metrics_daily ADD CONSTRAINT fixture_reject_archive CHECK (false)",
        )
        .await?;
    assert_failure(
        registry
            .call(
                "gobby-metrics",
                "cleanup_old_metrics",
                session_context(case.project),
                json!({"retention_days": 7}),
            )
            .await,
        "Failed to clean up metrics",
    );
    assert_eq!(metrics_count(&db, case.project).await?, 4);
    assert_eq!(metrics_count(&db, db.other_project).await?, 1);
    assert_eq!(archived_counts(&db, case.project).await?, (0, 0, 0));
    assert_eq!(archived_counts(&db, db.other_project).await?, (0, 0, 0));
    db.client
        .batch_execute("ALTER TABLE tool_metrics_daily DROP CONSTRAINT fixture_reject_archive")
        .await?;
    let operations = [
        (
            "reset_metrics",
            json!({"tool_name": "synthetic_tool_beta"}),
            3,
        ),
        ("cleanup_old_metrics", json!({"retention_days": 7}), 1),
        ("reset_tool_metrics", json!({}), 0),
    ];
    for (name, args, own_rows) in &operations {
        registry
            .call(
                "gobby-metrics",
                name,
                session_context(case.project),
                args.clone(),
            )
            .await?;
        assert_eq!(metrics_count(&db, case.project).await?, *own_rows, "{name}");
        assert_eq!(metrics_count(&db, db.other_project).await?, 1, "{name}");
    }
    assert_eq!(archived_counts(&db, case.project).await?, (16, 11, 5));
    assert_eq!(archived_counts(&db, db.other_project).await?, (0, 0, 0));

    db.client.execute(seed_metric, &[&case.project]).await?;
    db.client
        .execute("UPDATE deployment_runtime SET fencing_epoch = 2", &[])
        .await?;
    for (expected, found) in [(Some(1), Some(2)), (None, None)] {
        for (name, args, _) in &operations {
            let result = registry
                .call(
                    "gobby-metrics",
                    name,
                    session_context(case.project),
                    args.clone(),
                )
                .await;
            let Err(ToolError::Failed { code, message }) = result else {
                panic!("{name} must refuse a stale lease, got {result:?}");
            };
            assert_eq!(code, "stale_authority", "{name}");
            assert_eq!(
                message,
                gobby_core::write_fence::StaleAuthority { expected, found }.to_string(),
                "{name}"
            );
            assert_eq!(metrics_count(&db, case.project).await?, 1);
            assert_eq!(metrics_count(&db, db.other_project).await?, 1);
            assert_eq!(archived_counts(&db, case.project).await?, (16, 11, 5));
            assert_eq!(archived_counts(&db, db.other_project).await?, (0, 0, 0));
        }
        db.pool.revoke_fence();
    }
    Ok(())
}

macro_rules! metrics_cases {
    ($($name:ident),+ $(,)?) => {
        $(
            #[tokio::test]
            async fn $name() -> Result<()> {
                replay(stringify!($name)).await
            }
        )+
    };
}

metrics_cases!(
    tool_metrics_project,
    provider_capacity_unknown,
    top_tools_by_success,
    failing_tools_threshold,
    success_rate_hit,
    reset_metrics_by_tool,
    reset_tool_metrics_project_wide,
    retention_stats_seeded,
    usage_report_seeded,
    usage_ledger_session,
    session_tools_seeded,
    rule_metrics_session,
    skill_metrics_session,
    timeseries_tool_calls,
    reset_metrics_no_filter,
    reset_metrics_no_project,
    reset_tool_metrics_no_project,
    success_rate_no_project,
    success_rate_miss,
    retention_stats_empty,
    timeseries_rule_blocks,
    timeseries_bad_argument,
    cleanup_old_metrics_zero_days,
    usage_ledger_bad_cursor,
    usage_ledger_both_refs,
    usage_ledger_foreign_session,
    usage_ledger_no_project,
);

#[tokio::test]
async fn all_metrics_reads_require_a_verified_caller() -> Result<()> {
    let db = open_db().await?;
    let registry = metric_registry(&db)?;
    let reads = [
        ("get_tool_metrics", json!({})),
        ("get_provider_capacity", json!({"provider": "claude"})),
        ("get_top_tools", json!({})),
        ("get_failing_tools", json!({})),
        (
            "get_tool_success_rate",
            json!({"server_name": "synthetic", "tool_name": "lookup"}),
        ),
        ("get_retention_stats", json!({})),
        ("get_usage_report", json!({})),
        ("get_usage_ledger", json!({"session_id": SESSION})),
        ("get_session_tools", json!({"session_id": SESSION})),
        ("get_rule_metrics", json!({})),
        ("get_skill_metrics", json!({})),
        ("get_metrics_timeseries", json!({})),
    ];
    for (tool, args) in reads {
        let error = registry
            .call("gobby-metrics", tool, ToolContext::default(), args)
            .await;
        assert!(
            matches!(&error, Err(ToolError::Failed { message, .. })
                if message == "A verified caller is required to read metrics"),
            "expected caller refusal from {tool}, got {error:?}"
        );
    }
    Ok(())
}
