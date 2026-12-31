//! `wire_affected_files_from_run` (`mcp_proxy/tools/tasks/_affected_files.py:331`) and
//! `reset_expansion_output` (`_expansion_registry.py:401`).
use super::*;

const WIRE: &str = "wire_affected_files_from_run";
const RESET: &str = "reset_expansion_output";
const CALLER: &str = "70000000-0000-0000-0000-000000000002";

const WIRED: (&str, &str, &str) = expansion_case!("tasks_ops_wire_affected_files_from_run_ok");
const RESET_RUN: (&str, &str, &str) =
    expansion_case!("catalog_plans_mcp_reset_expansion_output_applied_run");
const OUTPUT_CASES: [(&str, &str, &str); 5] = [
    WIRED,
    expansion_case!("tasks_ops_wire_affected_files_from_run_under_protection"),
    expansion_case!("tasks_ops_wire_affected_files_from_run_unknown_run"),
    RESET_RUN,
    expansion_case!("catalog_plans_mcp_reset_expansion_output_task_not_found"),
];

async fn seed_caller(client: &Client) -> Result<()> {
    Ok(client
        .batch_execute(&format!(
            "WITH owner AS (
                INSERT INTO users (id, email, name, password_hash)
                VALUES (gen_random_uuid(), 'output@example.invalid', 'output', 'unused')
                RETURNING id
             ), machine AS (
                INSERT INTO machines (id, owner_user_id) SELECT gen_random_uuid(), id FROM owner
                RETURNING id
             )
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
             SELECT '{CALLER}', 'output', id, 'claude', '{PROJECT}', 1 FROM machine"
        ))
        .await?)
}

async fn register_wire_checkout(client: &Client, project: &str, root: &Path) -> Result<()> {
    let root = root.to_str().context("fixture checkout path")?;
    client
        .execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path)
             SELECT machine_id, $1::text::uuid, $2 FROM sessions WHERE id = $3::text::uuid",
            &[&project, &root, &CALLER],
        )
        .await?;
    client
        .execute(
            "UPDATE expansion_runs SET triggering_session_id = $2::text::uuid
             WHERE project_id = $1::text::uuid",
            &[&project, &CALLER],
        )
        .await?;
    Ok(())
}

/// The rows of a table that a recorded case compares.
async fn rows(client: &Client, table: &str) -> Result<Vec<Value>> {
    let columns = match table {
        "task_affected_files" => "task_id, file_path, annotation_source",
        "tasks" => "id, parent_task_id, title, closed_reason, closed_at IS NOT NULL AS closed",
        _ => "id, status, error, qa_result_json",
    };
    Ok(client
        .query(
            &format!("SELECT to_jsonb(r) FROM (SELECT {columns} FROM {table}) r ORDER BY r::text"),
            &[],
        )
        .await?
        .into_iter()
        .map(|row| row.get(0))
        .collect())
}

async fn output_rows(client: &Client) -> Result<Vec<Vec<Value>>> {
    let mut all = Vec::new();
    for table in ["task_affected_files", "tasks", "expansion_runs"] {
        all.push(rows(client, table).await?);
    }
    Ok(all)
}

fn require(registry: &ToolRegistry) -> Result<()> {
    for tool in [WIRE, RESET] {
        anyhow::ensure!(registry.tool(OPS, tool).is_some(), "native {tool} missing");
    }
    Ok(())
}

#[test]
fn expansion_output_tools_are_dormant_and_listed_in_the_candidate() -> Result<()> {
    let pool = pool(UNREACHABLE)?;
    let mut production = read_fragments(Arc::clone(&pool));
    production.extend(write_fragments(Arc::clone(&pool)));
    let production = ToolRegistry::new(compose(production))?;
    for tool in [WIRE, RESET] {
        assert!(production.tool(OPS, tool).is_none(), "{tool} is dormant");
    }
    require(&expansion_registry(pool)?)
}

/// The recorded `under_protection` case also has a project policy, which this tool never reads.
#[test]
fn expansion_output_replays_the_recorded_cases() -> Result<()> {
    database(async |client, pool| {
        let checkout = Temp::new()?;
        let registry = expansion_registry(pool)?;
        require(&registry)?;
        seed_caller(&client).await?;
        for (name, recording, sql) in OUTPUT_CASES {
            let case = parsed(recording);
            let project = seed_case(&client, name, sql).await?;
            if name == WIRED.0 {
                register_wire_checkout(&client, project, &checkout.0).await?;
            }
            let tool = case["invocation"]["tool"]
                .as_str()
                .context("recorded tool")?;
            let args = case["invocation"]["arguments"].clone();
            let before = output_rows(&client).await?;
            let mut result = registry
                .call(OPS, tool, session_context(CALLER, project), args)
                .await
                .map_err(|error| anyhow::anyhow!("{name}: {error}"))?;
            result
                .as_object_mut()
                .context("tool object")?
                .remove("success");
            assert_eq!(rest_payload(result), case["response"], "{name}");

            let after = output_rows(&client).await?;
            if name == RESET_RUN.0 {
                let deleted = &case["response"]["result"]["reset"]["deleted_task_ids"][0];
                let parent = &case["response"]["result"]["reset"]["parent_task_id"];
                assert!(!after[1].iter().any(|task| task["id"] == *deleted));
                // Deleting its last child closes the parent.
                let parent = after[1].iter().find(|task| task["id"] == *parent);
                let parent = parent.context("the parent is gone")?;
                assert_eq!(parent["closed_reason"], "done");
                assert_eq!(parent["closed"], true);
                assert_eq!((&after[0], &after[2]), (&before[0], &before[2]), "{name}");
            } else {
                let added: Vec<&Value> = after[0]
                    .iter()
                    .filter(|row| !before[0].contains(row))
                    .collect();
                let recorded: Vec<&Value> = case["db_delta"][0]["recorded"]["added"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .collect();
                assert_eq!(added, recorded, "{name}");
                assert_eq!(after[0].len(), before[0].len() + added.len(), "{name}");
                assert_eq!(after[1..], before[1..], "{name}");
            }
        }
        Ok(())
    })
}

#[test]
fn rewiring_refuses_out_of_checkout_declarations_without_replacing_files() -> Result<()> {
    database(async |client, pool| {
        let sandbox = Temp::new()?;
        let checkout = sandbox.0.join("repo");
        fs::create_dir(&checkout)?;
        let sibling = sandbox.0.join("fixture.txt");
        fs::write(&sibling, b"synthetic sibling checkout")?;
        let registry = expansion_registry(pool)?;
        seed_caller(&client).await?;
        let (name, recording, sql) = WIRED;
        let project = seed_case(&client, name, sql).await?;
        register_wire_checkout(&client, project, &checkout).await?;
        let args = parsed(recording)["invocation"]["arguments"].clone();
        let run = args["run_id"].as_str().context("run id")?;
        let context = session_context(CALLER, project);
        let wired = registry
            .call(OPS, WIRE, context.clone(), args.clone())
            .await?;
        assert_eq!(wired["wired"], 1);
        let before = output_rows(&client).await?;

        client
            .execute(
                "UPDATE expansion_runs
                 SET compiled_spec_json = jsonb_set(compiled_spec_json, '{tasks,0,affected_files}', $2)
                 WHERE id = $1::text::uuid",
                &[&run, &json!(["synthetic/replacement.py", "../fixture.txt"])],
            )
            .await?;
        registry
            .call(OPS, WIRE, context, args)
            .await
            .expect_err("rewiring must refuse a declaration outside the checkout");
        assert_eq!(output_rows(&client).await?, before);
        assert_eq!(fs::read(sibling)?, b"synthetic sibling checkout");
        Ok(())
    })
}

#[test]
fn rewiring_an_ambiguous_legacy_run_requires_compiling_again() -> Result<()> {
    database(async |client, pool| {
        let primary = Temp::new()?;
        let worktree = Temp::new()?;
        let registry = expansion_registry(pool)?;
        seed_caller(&client).await?;
        let (name, recording, sql) = WIRED;
        let project = seed_case(&client, name, sql).await?;
        register_wire_checkout(&client, project, &primary.0).await?;
        let path = worktree.0.to_str().context("fixture worktree path")?;
        client
            .execute(
                "INSERT INTO worktrees (id, project_id, machine_id, worktree_path)
                 SELECT gen_random_uuid(), $1::text::uuid, machine_id, $2
                 FROM sessions WHERE id = $3::text::uuid",
                &[&project, &path, &CALLER],
            )
            .await?;
        let before = output_rows(&client).await?;
        let args = parsed(recording)["invocation"]["arguments"].clone();
        let error = registry
            .call(OPS, WIRE, session_context(CALLER, project), args)
            .await
            .expect_err("legacy run has no selected checkout");
        assert!(error.to_string().contains("compile again"), "{error}");
        assert_eq!(output_rows(&client).await?, before);
        Ok(())
    })
}

/// `_affected_files.py:346-349,356-365`: a run that cannot be wired, and tasks that are skipped.
#[test]
fn wiring_reports_an_unusable_run_and_skipped_tasks() -> Result<()> {
    database(async |client, pool| {
        let registry = expansion_registry(pool)?;
        require(&registry)?;
        seed_caller(&client).await?;
        let (name, recording, sql) = WIRED;
        let project = seed_case(&client, name, sql).await?;
        let args = parsed(recording)["invocation"]["arguments"].clone();
        let run = args["run_id"].as_str().context("run id")?;
        let unmapped = json!({"tasks": [
            {"id": "synthetic-child", "affected_files": []},
            {"affected_files": ["synthetic/no-id.py"]},
            {"id": "synthetic-unmapped", "affected_files": ["synthetic/unmapped.py"]},
        ]});
        for (compiled, map, expected) in [
            (
                Some(unmapped.clone()),
                None,
                json!({"error": "Expansion run has no applied task mapping"}),
            ),
            (
                None,
                Some(json!({"synthetic-child": run})),
                json!({"error": "Expansion run has no compiled spec"}),
            ),
            (
                Some(unmapped),
                Some(json!({"synthetic-child": run})),
                json!({"run_id": run, "wired": 0, "total_tasks": 3, "skipped": 3}),
            ),
        ] {
            client
                .execute(
                    "UPDATE expansion_runs SET compiled_spec_json = $2, task_id_map_json = $3
                      WHERE id = $1::text::uuid",
                    &[&run, &compiled, &map],
                )
                .await?;
            let before = output_rows(&client).await?;
            let mut result = registry
                .call(OPS, WIRE, session_context(CALLER, project), args.clone())
                .await
                .map_err(|error| anyhow::anyhow!("{WIRE}: {error}"))?;
            result
                .as_object_mut()
                .context("tool object")?
                .remove("success");
            assert_eq!(result, expected);
            assert_eq!(output_rows(&client).await?, before);
        }
        Ok(())
    })
}

/// Ruling on #27393, point 3.
#[test]
fn expansion_output_tools_refuse_superseded_and_revoked_leases() -> Result<()> {
    database(async |client, pool| {
        let registry = expansion_registry(Arc::clone(&pool))?;
        require(&registry)?;
        seed_caller(&client).await?;
        let mut calls = Vec::new();
        for (name, recording, sql) in [WIRED, RESET_RUN] {
            let project = seed_case(&client, name, sql).await?;
            let invocation = parsed(recording)["invocation"].clone();
            let tool = if name == WIRED.0 { WIRE } else { RESET };
            calls.push((tool, project, invocation["arguments"].clone()));
        }
        let before = output_rows(&client).await?;
        for (epoch, revoked) in [(2_i64, false), (1, true)] {
            client
                .batch_execute(&format!(
                    "UPDATE deployment_runtime SET fencing_epoch = {epoch}"
                ))
                .await?;
            if revoked {
                pool.revoke_fence();
            }
            for (tool, project, args) in &calls {
                let result = registry
                    .call(OPS, tool, session_context(CALLER, project), args.clone())
                    .await;
                assert!(result.is_err(), "{tool}, revoked={revoked}: {result:?}");
                assert_eq!(output_rows(&client).await?, before, "{tool}");
            }
        }
        Ok(())
    })
}
