//! `run_expansion_qa_coverage` (`tasks/expansion_qa_coverage.py`, `_expansion_registry.py:680`).
//! W = `tests/workflows/test_expansion_qa_persists_manifest.py`.
use super::*;

const TOOL: &str = "run_expansion_qa_coverage";
const OK: (&str, &str, &str) = expansion_case!("catalog_plans_mcp_run_expansion_qa_coverage_ok");
const DRIFT: (&str, &str, &str) =
    expansion_case!("catalog_plans_mcp_run_expansion_qa_coverage_plan_hash_drift");
const PLAN_ID: &str = "task-1-synthetic";

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .fold(String::new(), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// One recorded case with its plan file in a registered checkout.
struct Case {
    registry: ToolRegistry,
    pool: Arc<Pool>,
    client: Client,
    temp: Temp,
    root: PathBuf,
    project: &'static str,
    run: Value,
    task: Uuid,
    plan: String,
    response: Value,
}

impl Case {
    async fn new(
        client: Client,
        pool: Arc<Pool>,
        (name, recording, sql): (&str, &str, &'static str),
    ) -> Result<Self> {
        let registry = expansion_registry(Arc::clone(&pool))?;
        anyhow::ensure!(registry.tool(OPS, TOOL).is_some(), "native {TOOL} missing");
        client
            .batch_execute(&format!(
                "WITH owner AS (
                    INSERT INTO users (id, email, name, password_hash)
                    VALUES (gen_random_uuid(), 'qa@example.invalid', 'qa', 'unused') RETURNING id
                 )
                 INSERT INTO machines (id, owner_user_id) SELECT '{MACHINE}', id FROM owner"
            ))
            .await?;
        let project = seed_case(&client, name, sql).await?;
        let case = parsed(recording);
        let plan = case["seed"][2]["file"]["text"]
            .as_str()
            .context("recorded plan")?
            .to_owned();
        let temp = Temp::new()?;
        let root = temp.0.join("primary");
        write_checkout(&root, project, &plan)?;
        client
            .execute(
                "INSERT INTO project_checkouts (machine_id, project_id, root_path)
                 VALUES ($1::text::uuid, $2::text::uuid, $3)",
                &[&MACHINE, &project, &text(&root)?],
            )
            .await?;
        let run = case["invocation"]["arguments"]["run_id"].clone();
        let task = client
            .query_one(
                "SELECT parent_task_id FROM expansion_runs WHERE id = $1::text::uuid",
                &[&run.as_str()],
            )
            .await?
            .get(0);
        Ok(Self {
            registry,
            pool,
            client,
            temp,
            root,
            project,
            run,
            task,
            plan,
            response: case["response"].clone(),
        })
    }

    async fn call(&self, extra: Value) -> Result<Value> {
        self.call_as(session_context(CALLER, self.project), extra)
            .await
    }

    async fn call_as(&self, context: ToolContext, extra: Value) -> Result<Value> {
        let mut arguments = json!({"run_id": self.run});
        let extra = extra.as_object().context("arguments")?.clone();
        arguments
            .as_object_mut()
            .context("arguments")?
            .extend(extra);
        Ok(self.registry.call(OPS, TOOL, context, arguments).await?)
    }

    /// The artifact pointers of the root task, with the run's status and stored result.
    async fn stored(&self) -> Result<Value> {
        let row = self
            .client
            .query_one(
                "SELECT jsonb_build_object(
                     'path', a.plan_file_path, 'hash', a.plan_file_hash,
                     'run', a.expansion_run_id, 'status', r.status, 'qa', r.qa_result_json)
                 FROM expansion_runs r LEFT JOIN task_artifacts a ON a.task_id = r.parent_task_id
                 WHERE r.id = $1::text::uuid",
                &[&self.run.as_str()],
            )
            .await?;
        Ok(row.get(0))
    }

    fn manifest(&self, root: &Path) -> PathBuf {
        root.join(".gobby/plans/coverage")
            .join(self.project)
            .join(format!("1/{PLAN_ID}.coverage.yaml"))
    }

    /// Refuses the call and leaves the rows and the checkout as they were.
    async fn refuses(&self, extra: Value, message: &str) -> Result<()> {
        self.refuses_as(session_context(CALLER, self.project), extra, message)
            .await
    }

    async fn refuses_as(&self, context: ToolContext, extra: Value, message: &str) -> Result<()> {
        let before = self.stored().await?;
        let answer = self.call_as(context, extra).await?;
        assert_eq!(answer["ok"], false, "{answer}");
        let error = answer["error"].as_str().context("error text")?;
        assert!(error.contains(message), "{error}");
        assert_eq!(self.stored().await?, before, "{message}");
        assert!(!self.root.join(".gobby/plans/coverage").exists());
        Ok(())
    }
}

fn write_checkout(root: &Path, project: &str, plan: &str) -> Result<()> {
    fs::create_dir_all(root.join(".gobby/plans"))?;
    fs::write(
        root.join(".gobby/project.json"),
        json!({"id": project, "name": "qa"}).to_string(),
    )?;
    fs::write(root.join(PLAN_FILE), plan)?;
    Ok(())
}

#[test]
fn expansion_qa_coverage_is_dormant_and_listed_in_the_candidate() -> Result<()> {
    let pool = pool(UNREACHABLE)?;
    let mut production = read_fragments(Arc::clone(&pool));
    production.extend(write_fragments(Arc::clone(&pool)));
    let production = ToolRegistry::new(compose(production))?;
    assert!(production.tool(OPS, TOOL).is_none(), "{TOOL} is dormant");
    let candidate = expansion_registry(pool)?;
    anyhow::ensure!(candidate.tool(OPS, TOOL).is_some(), "native {TOOL} missing");
    Ok(())
}

#[test]
fn expansion_qa_coverage_replays_the_recorded_report() -> Result<()> {
    database(async |client, pool| {
        let case = Case::new(client, pool, OK).await?;
        let mut answer = case.call(json!({})).await?;
        let plan_path = text(&case.root.join(PLAN_FILE))?;
        assert_eq!(answer["qa_result"]["scope"]["plan_path"], json!(plan_path));
        let stored = case.stored().await?;
        assert_eq!(stored["qa"], answer["qa_result"]);
        let manifest = fs::read_to_string(case.manifest(&case.root))?;
        for line in [
            format!("plan_id: {PLAN_ID}"),
            format!("project_id: {}", case.project),
            "item_id: 1.1.1".to_owned(),
            "status: missing".to_owned(),
        ] {
            assert!(manifest.contains(&line), "{line}\n{manifest}");
        }

        answer["qa_result"]["coverage"]["header"]["generated_at"] = json!("@mask@");
        answer["qa_result"]["scope"]["plan_path"] = json!("@mask@");
        assert_eq!(rest_payload(answer), case.response);
        assert_eq!(
            (&stored["path"], &stored["hash"], &stored["run"]),
            (
                &json!(PLAN_FILE),
                &json!(sha256(case.plan.as_bytes())),
                &case.run
            )
        );
        Ok(())
    })
}

/// W:111. The recorded run is completed, so it keeps its status, as in Python.
#[test]
fn expansion_qa_coverage_replays_the_recorded_drift() -> Result<()> {
    database(async |client, pool| {
        let case = Case::new(client, pool, DRIFT).await?;
        let answer = case.call(json!({})).await?;
        assert_eq!(rest_payload(answer), case.response);
        let stored = case.stored().await?;
        assert_eq!(stored["qa"], case.response["qa_result"]);
        assert_eq!(stored["status"], "completed");
        assert_eq!(stored["hash"], Value::Null);
        assert!(!case.manifest(&case.root).exists());
        Ok(())
    })
}

/// `expansion_runs.py:447`: drift fails a run that is still active.
#[test]
fn drift_fails_an_active_run() -> Result<()> {
    database(async |client, pool| {
        let case = Case::new(client, pool, DRIFT).await?;
        case.client
            .batch_execute("UPDATE expansion_runs SET status = 'compiled'")
            .await?;
        let answer = case.call(json!({})).await?;
        assert_eq!(answer["run_status"], "failed");
        let row = case
            .client
            .query_one("SELECT status, error FROM expansion_runs", &[])
            .await?;
        assert_eq!(row.get::<_, String>(0), "failed");
        assert_eq!(json!(row.get::<_, String>(1)), answer["detail"]);
        Ok(())
    })
}

/// W:150 and W:186: the registered hash decides, over an older artifact pointer and over the
/// caller's hash.
#[test]
fn the_registered_hash_decides() -> Result<()> {
    database(async |client, pool| {
        let case = Case::new(client, pool, OK).await?;
        case.client
            .execute(
                "INSERT INTO task_artifacts (task_id, plan_file_hash) VALUES ($1, 'stale')",
                &[&case.task],
            )
            .await?;
        let registered = sha256(case.plan.as_bytes());
        let answer = case.call(json!({})).await?;
        assert_eq!(answer["ok"], true, "{answer}");
        assert_eq!(case.stored().await?["hash"], json!(registered));

        let edited = format!("{}\nEdited.\n", case.plan);
        fs::write(case.root.join(PLAN_FILE), &edited)?;
        let hash = sha256(edited.as_bytes());
        let answer = case.call(json!({"plan_hash": hash})).await?;
        assert_eq!(answer["error"], "plan_hash_drift");
        assert_eq!(answer["expected_plan_hash"], json!(registered));
        assert_eq!(answer["actual_plan_hash"], json!(hash));
        assert_eq!(case.stored().await?["hash"], json!(registered));
        Ok(())
    })
}

/// W:46.
#[test]
fn the_worktree_of_the_root_task_gets_the_manifest() -> Result<()> {
    database(async |client, pool| {
        let case = Case::new(client, pool, OK).await?;
        let worktree = case.temp.0.join("worktree");
        write_checkout(&worktree, case.project, &case.plan)?;
        case.client
            .execute(
                "INSERT INTO task_artifacts (task_id, worktree_path, worktree_id, base_commit_sha)
                 VALUES ($1, $2, gen_random_uuid(), 'abc123')",
                &[&case.task, &text(&worktree)?],
            )
            .await?;
        let answer = case.call(json!({})).await?;
        let qa = &answer["qa_result"];
        assert_eq!(
            qa["scope"]["plan_path"],
            json!(text(&worktree.join(PLAN_FILE))?)
        );
        assert_eq!(qa["artifacts"]["base_commit_sha"], "abc123");
        assert!(case.manifest(&worktree).exists());
        assert!(!case.manifest(&case.root).exists());
        Ok(())
    })
}

/// `coverage_manifest.py:114-124`: a manifest of another plan hash stays until the caller asks to
/// regenerate it.
#[test]
fn only_regenerate_replaces_the_manifest_of_another_hash() -> Result<()> {
    database(async |client, pool| {
        let case = Case::new(client, pool, OK).await?;
        case.call(json!({})).await?;
        let published = fs::read_to_string(case.manifest(&case.root))?;
        let edited = format!("{}\nEdited.\n", case.plan);
        fs::write(case.root.join(PLAN_FILE), &edited)?;
        let hash = sha256(edited.as_bytes());
        case.client
            .execute("UPDATE plans SET plan_hash = $1", &[&hash])
            .await?;
        let before = case.stored().await?;
        let answer = case.call(json!({})).await?;
        assert_eq!(answer["ok"], false, "{answer}");
        let error = answer["error"].as_str().context("error text")?;
        assert!(error.contains("already exists with plan hash"), "{error}");
        assert_eq!(case.stored().await?, before);
        assert_eq!(fs::read_to_string(case.manifest(&case.root))?, published);

        let answer = case.call(json!({"regenerate": true})).await?;
        assert_eq!(answer["ok"], true, "{answer}");
        assert!(fs::read_to_string(case.manifest(&case.root))?.contains(&hash));
        Ok(())
    })
}

/// `_expansion_registry.py:222-253`: the run names the plan only when exactly one active
/// registration covers its task.
#[test]
fn a_run_without_one_registered_plan_is_refused() -> Result<()> {
    database(async |client, pool| {
        let case = Case::new(client, pool, OK).await?;
        let run = case.run.as_str().context("run id")?;
        case.client
            .batch_execute(
                "INSERT INTO plans
                     (id, project_id, plan_id, plan_path, plan_kind, state, root_task_ref)
                 SELECT gen_random_uuid(), project_id, 'second', '.gobby/plans/second.md',
                        plan_kind, 'active', '#1' FROM plans",
            )
            .await?;
        case.refuses(
            json!({}),
            "Task #1 is covered by multiple active registered plans: ",
        )
        .await?;
        case.client
            .batch_execute("DELETE FROM plans WHERE plan_id = 'task-1-synthetic'")
            .await?;
        case.refuses(
            json!({}),
            &format!("Expansion run {run} is bound to plan '{PLAN_FILE}', but the active"),
        )
        .await?;
        case.client.batch_execute("DELETE FROM plans").await?;
        case.refuses(
            json!({}),
            &format!("Expansion run {run} is not bound to an active registered plan"),
        )
        .await
    })
}

/// Native only: Python reads whatever file the caller names and evaluates any project.
#[test]
fn a_plan_or_project_outside_the_run_is_refused() -> Result<()> {
    database(async |client, pool| {
        let case = Case::new(client, pool, OK).await?;
        let outside = case.temp.0.join("outside.md");
        fs::write(&outside, &case.plan)?;
        symlink(&outside, case.root.join(".gobby/plans/linked.md"))?;
        for (path, message) in [
            (text(&outside)?, "outside the project plan folder"),
            (
                ".gobby/plans/../../../outside.md".to_owned(),
                "outside the project plan folder",
            ),
            (".gobby/plans/linked.md".to_owned(), "symlink"),
        ] {
            case.refuses(json!({"plan_path": path}), message).await?;
        }
        case.refuses(
            json!({"project_id": FOREIGN_PROJECT}),
            "does not belong to project",
        )
        .await
    })
}

/// Native only: a call that proves no project writes nothing.
#[test]
fn a_caller_without_a_verified_project_is_refused() -> Result<()> {
    database(async |client, pool| {
        let case = Case::new(client, pool, OK).await?;
        let unverified = ToolContext {
            caller: None,
            ..session_context(CALLER, case.project)
        };
        for context in [unverified, operator_context(None)] {
            case.refuses_as(context, json!({}), "no verified caller project")
                .await?;
        }
        Ok(())
    })
}

/// The project the caller's token names decides, whatever project the call is dispatched for.
#[test]
fn a_caller_bound_to_another_project_is_refused() -> Result<()> {
    database(async |client, pool| {
        let case = Case::new(client, pool, OK).await?;
        let foreign = ToolContext {
            project_id: Some(case.project.to_owned()),
            ..session_context(CALLER, FOREIGN_PROJECT)
        };
        case.refuses_as(foreign, json!({}), "does not belong to project")
            .await
    })
}

#[test]
fn a_daemon_owned_call_works_in_the_project_of_the_run() -> Result<()> {
    database(async |client, pool| {
        let case = Case::new(client, pool, OK).await?;
        let daemon = ToolContext {
            machine_id: Some(MACHINE.to_owned()),
            caller: Some(ToolCaller::DaemonOwned {
                launcher: LauncherScope::unbound(),
            }),
            ..Default::default()
        };
        let answer = case.call_as(daemon, json!({})).await?;
        assert_eq!(answer["ok"], true, "{answer}");
        assert_eq!(
            answer["qa_result"]["scope"]["project_id"],
            json!(case.project)
        );
        assert!(case.manifest(&case.root).exists());
        Ok(())
    })
}

/// Ruling on #27393, point 3.
#[test]
fn expansion_qa_coverage_refuses_superseded_and_revoked_leases() -> Result<()> {
    database(async |client, pool| {
        let case = Case::new(client, pool, OK).await?;
        let before = case.stored().await?;
        for (epoch, revoked) in [(2_i64, false), (1, true)] {
            case.client
                .batch_execute(&format!(
                    "UPDATE deployment_runtime SET fencing_epoch = {epoch}"
                ))
                .await?;
            if revoked {
                case.pool.revoke_fence();
            }
            let result = case.call(json!({})).await;
            assert!(result.is_err(), "revoked={revoked}: {result:?}");
            assert_eq!(case.stored().await?, before);
            assert!(!case.root.join(".gobby/plans/coverage").exists());
        }
        Ok(())
    })
}
