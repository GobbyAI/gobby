use super::*;

use gobby_core::mcp::{ToolCaller, ToolContext, ToolRegistry};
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
    let answer = registry
        .call(
            "gobby-metrics",
            tool,
            context,
            invocation["arguments"].clone(),
        )
        .await?;
    case.assert_tool_result(&case.fixture["response"]["result"], &answer);
    Ok(())
}

fn metric_registry(db: &TestDb) -> Result<ToolRegistry> {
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

    db.client.execute(seed_metric, &[&case.project]).await?;
    db.client
        .execute("UPDATE deployment_runtime SET fencing_epoch = 2", &[])
        .await?;
    for (name, args, _) in operations {
        assert!(
            registry
                .call("gobby-metrics", name, session_context(case.project), args)
                .await
                .is_err(),
            "{name} must refuse a replaced lease"
        );
    }
    assert_eq!(metrics_count(&db, case.project).await?, 1);
    assert_eq!(metrics_count(&db, db.other_project).await?, 1);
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
);
