use super::*;
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_tasks::closure::{
    ClosureDecision, ClosureEvaluationError, ClosureEvaluator, ClosureSnapshot,
};
use gobby_tasks::mcp::expansion_candidate_fragments;

const TOKEN: &str = "expansion-store-test";
const TOOLS: [&str; 5] = [
    "get_expansion_run",
    "get_latest_expansion_run",
    "save_expansion_qa_result",
    "check_expansion_qa_result",
    "validate_expansion_run",
];

macro_rules! expansion_case {
    ($name:literal) => {
        (
            $name,
            include_str!(concat!("../../../../tests/contracts/v3/", $name, ".json")),
            include_str!(concat!(
                "../../../../tests/contracts/v3/seeds/",
                $name,
                ".sql"
            )),
        )
    };
}

#[path = "expansion_output.rs"]
mod output;
#[path = "expansion_qa.rs"]
mod qa;

const CASES: [(&str, &str, &str); 12] = [
    expansion_case!("catalog_plans_mcp_get_expansion_run_completed"),
    expansion_case!("catalog_plans_mcp_get_expansion_run_failed"),
    expansion_case!("catalog_plans_mcp_get_expansion_run_cancelled"),
    expansion_case!("catalog_plans_mcp_get_expansion_run_compiled_auto_apply_on"),
    expansion_case!("catalog_plans_mcp_get_expansion_run_compiled_auto_apply_off"),
    expansion_case!("catalog_plans_mcp_get_expansion_run_not_found"),
    expansion_case!("catalog_plans_mcp_get_latest_expansion_run_none"),
    expansion_case!("catalog_plans_mcp_get_latest_expansion_run_several"),
    expansion_case!("catalog_plans_mcp_save_expansion_qa_result_ok"),
    expansion_case!("catalog_plans_mcp_save_expansion_qa_result_refused"),
    expansion_case!("catalog_plans_mcp_check_expansion_qa_result_ok"),
    expansion_case!("catalog_plans_mcp_check_expansion_qa_result_missing"),
];

fn database(test: impl AsyncFnOnce(Client, Arc<Pool>) -> Result<()>) -> Result<()> {
    gobby_test_support::hub_guard::database_url_for_tests()
        .context("isolated DATABASE_URL required")?;
    with_database_url(async move |client, url| {
        client
            .execute(
                "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ($1, 1, 'fixture')",
                &[&TOKEN],
            )
            .await?;
        let pool = Arc::new(
            Pool::build(
                &url,
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-expansion-store-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?
            .with_fence(WriteFence::new(TOKEN, 1)),
        );
        test(client, pool).await
    })
}

/// Lets every close pass.
struct Allowing;

impl ClosureEvaluator for Allowing {
    fn evaluate<'a>(
        &'a self,
        _snapshot: &'a ClosureSnapshot,
        _agent: &'a Value,
        _rules: &'a [Value],
    ) -> BoxFut<'a, Result<ClosureDecision, ClosureEvaluationError>> {
        Box::pin(async {
            Ok(ClosureDecision {
                allowed: true,
                blockers: Vec::new(),
                policy_revision: "policy".into(),
                snapshot_revision: "snapshot".into(),
            })
        })
    }
}

fn expansion_registry(pool: Arc<Pool>) -> Result<ToolRegistry> {
    Ok(ToolRegistry::new(compose(expansion_candidate_fragments(
        pool,
        Arc::new(Allowing),
        gobby_core::family::config_channel(gobby_core::family::ConfigEpoch::unpublished()).1,
    )))?)
}

async fn seed_case<'a>(client: &Client, name: &str, sql: &'a str) -> Result<&'a str> {
    let project = Regex::new(r"'[0-9a-f-]{36}', '([0-9a-f-]{36})'")?
        .captures(sql)
        .and_then(|captures| captures.get(1))
        .context("case project")?
        .as_str();
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
            &[&project, &name],
        )
        .await?;
    client.batch_execute(sql).await?;
    Ok(project)
}

async fn stored_qa(client: &Client, run_id: &str) -> Result<Option<(Option<Value>, String)>> {
    let row = client
        .query_opt(
            "SELECT qa_result_json, updated_at::text FROM expansion_runs WHERE id = $1::text::uuid",
            &[&run_id],
        )
        .await?;
    Ok(row.map(|row| (row.get(0), row.get(1))))
}

#[test]
fn expansion_tools_are_dormant_and_listed_in_the_candidate() -> Result<()> {
    let pool = pool(UNREACHABLE)?;
    let mut production = read_fragments(Arc::clone(&pool));
    production.extend(write_fragments(Arc::clone(&pool)));
    let production = ToolRegistry::new(compose(production))?;
    let candidate = expansion_registry(pool)?;
    for tool in TOOLS {
        assert!(production.tool(OPS, tool).is_none(), "{tool} is dormant");
        assert!(candidate.tool(OPS, tool).is_some(), "{tool} missing");
    }
    Ok(())
}

#[test]
fn expansion_validation_reports_missing_compiled_and_applied_runs() -> Result<()> {
    database(async |client, pool| {
        const TOOL: &str = "validate_expansion_run";
        let (name, recording, sql) =
            expansion_case!("catalog_plans_mcp_get_expansion_run_compiled_auto_apply_off");
        let case = parsed(recording);
        let recorded_args = &case["invocation"]["arguments"];
        let run_id = recorded_args["run_id"]
            .as_str()
            .context("recorded run ID")?;
        let args = recorded_args.clone();
        let registry = expansion_registry(pool)?;
        let missing = registry
            .call(OPS, TOOL, operator_context(None), args.clone())
            .await?;
        assert_eq!(
            missing,
            json!({"error": format!("Expansion run {run_id} not found")})
        );

        let project = seed_case(&client, name, sql).await?;
        let compiled = registry
            .call(OPS, TOOL, operator_context(Some(project)), args.clone())
            .await?;
        assert_eq!(
            compiled,
            json!({
                "run_id": run_id,
                "compiled": {
                    "valid": true, "errors": [], "task_count": 1, "phase_count": 1,
                    "plan_file": null
                },
                "applied": null
            })
        );

        client
            .execute(
                "UPDATE expansion_runs
                 SET status = 'completed', task_id_map_json = jsonb_build_object('task-1', parent_task_id)
                 WHERE id = $1::text::uuid",
                &[&run_id],
            )
            .await?;
        let applied = registry
            .call(OPS, TOOL, operator_context(Some(project)), args.clone())
            .await?;
        let mut expected = compiled;
        expected["applied"] = json!({"valid": true, "errors": []});
        assert_eq!(applied, expected);

        client
            .execute(
                "UPDATE expansion_runs SET compiled_spec_json = NULL WHERE id = $1::text::uuid",
                &[&run_id],
            )
            .await?;
        let no_spec = registry
            .call(OPS, TOOL, operator_context(Some(project)), args)
            .await?;
        assert_eq!(
            no_spec,
            json!({"error": format!("Expansion run {run_id} has no compiled spec")})
        );
        Ok(())
    })
}

#[test]
fn expansion_replays_all_recorded_read_and_qa_cases() -> Result<()> {
    database(async |client, pool| {
        let registry = expansion_registry(pool)?;
        let mut missing = Vec::new();
        for (name, recording, sql) in CASES {
            let case = parsed(recording);
            let project = seed_case(&client, name, sql).await?;
            let tool = case["invocation"]["tool"]
                .as_str()
                .context("recorded tool")?;
            let args = case["invocation"]["arguments"].clone();
            if registry.tool(OPS, tool).is_none() {
                missing.push(name);
                continue;
            }
            let before = if tool == "save_expansion_qa_result" {
                let run_id = args["run_id"].as_str().context("QA run id")?;
                Some((run_id, stored_qa(&client, run_id).await?))
            } else {
                None
            };
            let mut result = registry
                .call(OPS, tool, operator_context(Some(project)), args.clone())
                .await
                .map_err(|error| anyhow::anyhow!("{name}: {error}"))?;
            let success = result
                .as_object_mut()
                .context("tool object")?
                .remove("success");
            let mut actual = if success == Some(json!(true)) {
                json!({"success": true, "result": result})
            } else {
                rest_payload(result)
            };
            for mask in case["mask"].as_array().into_iter().flatten() {
                let path = mask.as_str().context("mask pointer")?;
                let path = path.strip_prefix("/response").context("response pointer")?;
                *actual
                    .pointer_mut(path)
                    .with_context(|| format!("{name}: {path}"))? = json!("@mask@");
            }
            assert_eq!(actual, case["response"], "{name}");
            if let Some((run_id, before)) = before {
                let after = stored_qa(&client, run_id).await?;
                if name.ends_with("_ok") {
                    let (stored, updated) = after.context("saved run")?;
                    assert_eq!(stored, Some(args["qa_result"].clone()), "{name}");
                    assert_ne!(updated, before.context("seeded run")?.1, "{name}");
                } else {
                    assert_eq!(after, before, "{name}");
                }
            }
        }
        assert!(missing.is_empty(), "native cases missing: {missing:?}");
        Ok(())
    })
}

#[test]
fn expansion_qa_write_refuses_superseded_and_revoked_leases() -> Result<()> {
    database(async |client, pool| {
        let (name, recording, sql) = CASES[8];
        let case = parsed(recording);
        let project = seed_case(&client, name, sql).await?;
        let args = case["invocation"]["arguments"].clone();
        let run_id = args["run_id"].as_str().context("QA run id")?;
        let before = stored_qa(&client, run_id).await?.context("seeded run")?;
        let registry = expansion_registry(Arc::clone(&pool))?;
        let tool = "save_expansion_qa_result";
        assert!(
            registry.tool(OPS, tool).is_some(),
            "native QA write missing"
        );
        client
            .execute("UPDATE deployment_runtime SET fencing_epoch = 2", &[])
            .await?;
        for revoked in [false, true] {
            if revoked {
                client
                    .execute("UPDATE deployment_runtime SET fencing_epoch = 1", &[])
                    .await?;
                pool.revoke_fence();
            }
            let result = registry
                .call(OPS, tool, operator_context(Some(project)), args.clone())
                .await;
            assert!(
                result.is_err(),
                "write refused with revoked={revoked}: {result:?}"
            );
            assert_eq!(stored_qa(&client, run_id).await?, Some(before.clone()));
        }
        Ok(())
    })
}
