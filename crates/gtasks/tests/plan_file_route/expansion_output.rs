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
        let registry = expansion_registry(pool)?;
        require(&registry)?;
        seed_caller(&client).await?;
        for (name, recording, sql) in OUTPUT_CASES {
            let case = parsed(recording);
            let project = seed_case(&client, name, sql).await?;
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
fn rewiring_legacy_output_preserves_declared_paths_with_two_checkouts() -> Result<()> {
    database(async |client, pool| {
        let sandbox = Temp::new()?;
        let checkout = sandbox.0.join("repo");
        let worktree = sandbox.0.join("worktree");
        let sibling = sandbox.0.join("sibling");
        fs::create_dir(&checkout)?;
        fs::create_dir(&worktree)?;
        fs::create_dir(&sibling)?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&sibling, checkout.join("linked"))?;
        let outside = sibling.join("fixture.txt");
        let paths = [
            "src/valid.rs",
            "../sibling/fixture.txt",
            #[cfg(unix)]
            "linked/fixture.txt",
            outside.to_str().context("synthetic absolute declaration")?,
        ];
        let registry = expansion_registry(pool)?;
        seed_caller(&client).await?;
        let (name, recording, sql) = WIRED;
        let project = seed_case(&client, name, sql).await?;
        let root = checkout.to_str().context("fixture checkout path")?;
        let registered = client
            .execute(
                "INSERT INTO project_checkouts (machine_id, project_id, root_path)
                 SELECT machine_id, $1::text::uuid, $2 FROM sessions WHERE id = $3::text::uuid",
                &[&project, &root, &CALLER],
            )
            .await?;
        assert_eq!(registered, 1);
        let path = worktree.to_str().context("fixture worktree path")?;
        let registered = client
            .execute(
                "INSERT INTO worktrees (id, project_id, machine_id, worktree_path)
                 SELECT gen_random_uuid(), $1::text::uuid, machine_id, $2
                 FROM sessions WHERE id = $3::text::uuid",
                &[&project, &path, &CALLER],
            )
            .await?;
        assert_eq!(registered, 1);
        let args = parsed(recording)["invocation"]["arguments"].clone();
        let run = args["run_id"].as_str().context("run id")?;
        client
            .execute(
                "UPDATE expansion_runs
                 SET compiled_spec_json = jsonb_set(compiled_spec_json, '{tasks,0,affected_files}', $2)
                 WHERE id = $1::text::uuid",
                &[&run, &json!(paths)],
            )
            .await?;
        let wired = registry
            .call(OPS, WIRE, session_context(CALLER, project), args)
            .await?;
        assert_eq!(wired["wired"], 1);
        let mut stored = rows(&client, "task_affected_files")
            .await?
            .into_iter()
            .filter(|row| row["annotation_source"] == "expansion")
            .map(|row| {
                row["file_path"]
                    .as_str()
                    .map(str::to_owned)
                    .context("stored expansion path")
            })
            .collect::<Result<Vec<_>>>()?;
        let mut expected = paths.map(str::to_owned);
        stored.sort();
        expected.sort();
        assert_eq!(stored, expected);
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

#[test]
fn admitted_session_can_read_another_projects_run_by_id() -> Result<()> {
    database(async |client, pool| {
        let registry = expansion_registry(pool)?;
        seed_caller(&client).await?;
        let (name, recording, sql) = CASES[4];
        let project = seed_case(&client, name, sql).await?;
        assert_ne!(project, PROJECT);
        let args = parsed(recording)["invocation"]["arguments"].clone();
        let admitted = session_context(CALLER, PROJECT);
        for tool in [
            "get_expansion_run",
            "check_expansion_qa_result",
            "validate_expansion_run",
        ] {
            let other_project = registry
                .call(OPS, tool, admitted.clone(), args.clone())
                .await?;
            let target_project = registry
                .call(OPS, tool, operator_context(Some(project)), args.clone())
                .await?;
            assert!(target_project.get("error").is_none(), "{tool}");
            assert_eq!(other_project, target_project, "{tool}");
        }
        Ok(())
    })
}

fn run_write_scope(
    tool: &str,
    (name, recording, sql): (&str, &str, &str),
    assert_refused: impl FnOnce(bool),
) -> Result<()> {
    database(async move |client, pool| {
        let registry = expansion_registry(pool)?;
        seed_caller(&client).await?;
        let project = seed_case(&client, name, sql).await?;
        assert_ne!(project, PROJECT);
        let run_id: String = client
            .query_one(
                "SELECT id::text FROM expansion_runs WHERE project_id = $1::text::uuid",
                &[&project],
            )
            .await?
            .get(0);
        let missing_id = Uuid::new_v4().to_string();
        let mut args = parsed(recording)["invocation"]["arguments"].clone();
        let unadmitted = ToolContext {
            project_id: Some(project.to_owned()),
            ..session_context(CALLER, PROJECT)
        };
        let before = output_rows(&client).await?;
        args["run_id"] = json!(missing_id);
        let missing = registry
            .call(OPS, tool, unadmitted.clone(), args.clone())
            .await;
        assert_eq!(output_rows(&client).await?, before, "{tool}: {missing:?}");

        args["run_id"] = json!(run_id);
        let foreign = registry.call(OPS, tool, unadmitted, args).await;
        assert_eq!(output_rows(&client).await?, before, "{tool}: {foreign:?}");
        assert_eq!(
            format!("{foreign:?}").replace(&run_id, "<run>"),
            format!("{missing:?}").replace(&missing_id, "<run>"),
            "{tool} discloses whether the run exists to an unadmitted dispatch"
        );
        assert_refused(foreign.is_err() || foreign.is_ok_and(|value| value.get("error").is_some()));
        Ok(())
    })
}

#[test]
fn save_run_qa_requires_verified_dispatch_scope() -> Result<()> {
    run_write_scope("save_expansion_qa_result", CASES[8], |refused| {
        assert!(refused, "unadmitted dispatch must not save QA results");
    })
}

#[test]
fn wire_run_files_requires_verified_dispatch_scope() -> Result<()> {
    run_write_scope(WIRE, WIRED, |refused| {
        assert!(refused, "unadmitted dispatch must not wire files");
    })
}

#[test]
fn reset_run_output_requires_verified_dispatch_scope() -> Result<()> {
    run_write_scope(RESET, RESET_RUN, |refused| {
        assert!(refused, "unadmitted dispatch must not reset output");
    })
}

#[test]
fn admitted_session_can_write_another_projects_run_by_id() -> Result<()> {
    database(async |client, pool| {
        let registry = expansion_registry(pool)?;
        seed_caller(&client).await?;
        let admitted = session_context(CALLER, PROJECT);

        let (name, recording, sql) = CASES[8];
        assert_ne!(seed_case(&client, name, sql).await?, PROJECT);
        let args = parsed(recording)["invocation"]["arguments"].clone();
        let run_id = args["run_id"].as_str().context("recorded QA run ID")?;
        let (previous, _) = stored_qa(&client, run_id).await?.context("seeded QA run")?;
        assert_ne!(previous.as_ref(), Some(&args["qa_result"]));
        let answer = registry
            .call(
                OPS,
                "save_expansion_qa_result",
                admitted.clone(),
                args.clone(),
            )
            .await?;
        assert_eq!(answer["run"]["run_id"], run_id);
        let (saved, _) = stored_qa(&client, run_id).await?.context("saved QA run")?;
        assert_eq!(saved.as_ref(), Some(&args["qa_result"]));

        let (name, recording, sql) = WIRED;
        assert_ne!(seed_case(&client, name, sql).await?, PROJECT);
        let case = parsed(recording);
        let args = case["invocation"]["arguments"].clone();
        let before = rows(&client, "task_affected_files").await?;
        let answer = registry.call(OPS, WIRE, admitted, args).await?;
        assert_eq!(answer["wired"], case["response"]["result"]["wired"]);
        let after = rows(&client, "task_affected_files").await?;
        let added: Vec<&Value> = after.iter().filter(|row| !before.contains(row)).collect();
        let expected = case["db_delta"][0]["recorded"]["added"]
            .as_array()
            .context("recorded file ownership")?;
        assert_eq!(added, expected.iter().collect::<Vec<_>>());
        assert_eq!(after.len(), before.len() + added.len());
        Ok(())
    })
}
