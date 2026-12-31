//! A first expansion of a task. T = `expansion/test_tasks_expansion_apply.py`.
use std::path::PathBuf;

use super::*;

struct CheckoutFixture(PathBuf);

impl CheckoutFixture {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(format!("gobby-expansion-output-{}", Uuid::new_v4()));
        std::fs::create_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for CheckoutFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn apply_preserves_declared_paths_as_expansion_annotations() -> Result<()> {
    database(async |fx| {
        let parent = fx.parent().await?;
        let sandbox = CheckoutFixture::new()?;
        let checkout = sandbox.0.join("repo");
        let sibling = sandbox.0.join("sibling");
        std::fs::create_dir(&checkout)?;
        std::fs::create_dir(&sibling)?;
        let root = checkout.canonicalize()?;
        let root = root.to_str().context("fixture checkout path")?;
        fx.exec(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path)
             VALUES ($1::text::uuid, $2::text::uuid, $3)",
            &[&MACHINE, &PROJECT, &root],
        )
        .await?;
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
        let mut leaf = plain_leaf("leaf-1", "phase-1", "Leaf 1");
        leaf["affected_files"] = json!(paths);
        let run = fx.expand(parent, &spec(&[leaf], &[])).await?;
        let mut stored = fx.files(leaf_id(&run, "leaf-1")?).await?;
        let mut expected = paths.map(|path| (path.to_owned(), "expansion".to_owned()));
        stored.sort();
        expected.sort();
        assert_eq!(stored, expected);
        Ok(())
    })
}

fn two_phases() -> Value {
    spec(
        &[
            plain_leaf("leaf-1", "phase-p1", "Leaf 1"),
            plain_leaf("leaf-2", "phase-p2", "Leaf 2"),
        ],
        &[("leaf-2", "leaf-1")],
    )
}

/// T:43, T:120 and `test_expansion_service.py:126`; the block text is `_apply.py:80`.
#[test]
fn one_phase_creates_its_leaves_under_the_parent() -> Result<()> {
    database(async |fx| {
        let parent = fx.parent().await?;
        fx.exec(
            "INSERT INTO task_artifacts (task_id, target_branch) VALUES ($1, 'release/0.4')",
            &[&parent],
        )
        .await?;
        let mut first = plain_leaf("leaf-1", "phase-1", "Leaf 1");
        first["description"] = json!("Implement the selected behavior.");
        first["priority"] = json!(1);
        first["task_type"] = json!("feature");
        first["assigned_agent"] = json!("synthetic-agent");
        first["implementation_domain"] = json!("backend");
        first["additional_skills"] = json!(["synthetic-skill"]);
        first["labels"] = json!(["covers:plan:1.1:1.1.1"]);
        first["execution_group"] = json!("wave");
        first["affected_files"] = json!(["docs/plan.md", "src/leaf.rs"]);
        let second = plain_leaf("leaf-2", "phase-1", "Leaf 2");
        let compiled = spec(&[first, second], &[("leaf-2", "leaf-1")]);
        let run = fx
            .run_from(parent, &compiled, Some(".gobby/plans/synthetic.md"))
            .await?;

        let applied = fx.apply(run).await?;

        let (one, two) = (leaf_id(&applied, "leaf-1")?, leaf_id(&applied, "leaf-2")?);
        assert_eq!(fx.children(parent).await?, ["Leaf 1", "Leaf 2"]);
        let provenance = format!("expansion-run:{run}");
        let task = fx.row(one).await?;
        assert_eq!(task["parent_task_id"], json!(parent));
        assert_eq!(
            task["description"],
            "> **Plan reference:** `.gobby/plans/synthetic.md`\n\
             > Your task description below is authoritative; the plan is supporting context only.\n\n\
             Implement the selected behavior."
        );
        assert_eq!(
            labels(&task),
            BTreeSet::from([
                "covers:plan:1.1:1.1.1",
                "parallel:wave",
                provenance.as_str()
            ])
        );
        for (column, expected) in [
            ("task_type", json!("feature")),
            ("priority", json!(1)),
            ("category", json!("code")),
            ("validation_criteria", json!("Completion is observable.")),
            ("created_in_session_id", json!(SESSION)),
            ("assigned_agent", json!("synthetic-agent")),
            ("implementation_domain", json!("backend")),
            ("additional_skills", json!(["synthetic-skill"])),
        ] {
            assert_eq!(task[column], expected, "{column}");
        }
        let defaults = fx.row(two).await?;
        assert_eq!(defaults["task_type"], "task");
        assert_eq!(defaults["priority"], 2);
        assert_eq!(labels(&defaults), BTreeSet::from([provenance.as_str()]));

        let source = "expansion".to_owned();
        assert_eq!(
            fx.files(one).await?,
            [
                ("docs/plan.md".to_owned(), source.clone()),
                ("src/leaf.rs".to_owned(), source)
            ]
        );
        assert_eq!(fx.files(two).await?, []);
        assert_eq!(fx.blockers(two).await?, BTreeSet::from([one]));
        assert_eq!(fx.blockers(parent).await?, BTreeSet::from([one, two]));
        for leaf in [one, two] {
            assert_eq!(fx.artifact(leaf, "target_branch").await?, "release/0.4");
        }
        assert_eq!(fx.artifact(parent, "expansion_run_id").await?, json!(run));

        assert_eq!(created_ids(&applied)?, [one, two]);
        assert_eq!(phase_id(&applied, "phase-1")?, parent);
        assert_eq!(checkpoint(&applied, "deferral_task_map")?, &json!({}));
        assert!(checkpoint(&applied, "reconciliation").is_err());
        assert_eq!(
            checkpoint(&applied, "apply_validation")?,
            &json!({"valid": true, "errors": []})
        );
        let stored = fx
            .client
            .query_one(
                "SELECT status, completed_at IS NOT NULL,
                        jsonb_path_query_array(logs_json, '$[*].message')
                   FROM expansion_runs WHERE id = $1",
                &[&run],
            )
            .await?;
        assert_eq!(stored.get::<_, String>(0), "completed");
        assert!(stored.get::<_, bool>(1));
        assert_eq!(
            stored.get::<_, Value>(2),
            json!(["Applying compiled expansion", "Expansion apply completed"])
        );
        Ok(())
    })
}

/// T:120 and `_apply.py:171-200,311-319`.
#[test]
fn several_phases_get_an_epic_each() -> Result<()> {
    database(async |fx| {
        let parent = fx.parent().await?;
        let applied = fx.expand(parent, &two_phases()).await?;
        let phases = [
            phase_id(&applied, "phase-p1")?,
            phase_id(&applied, "phase-p2")?,
        ];
        let leaves = [leaf_id(&applied, "leaf-1")?, leaf_id(&applied, "leaf-2")?];
        assert_eq!(
            fx.children(parent).await?,
            ["Epic phase-p1", "Epic phase-p2"]
        );
        for (phase, leaf) in phases.into_iter().zip(leaves) {
            let epic = fx.row(phase).await?;
            assert_eq!(epic["task_type"], "epic");
            assert_eq!(epic["category"], "planning");
            assert_eq!(epic["description"], "Phase summary");
            assert_eq!(
                epic["validation_criteria"],
                "All expanded child tasks must be completed."
            );
            assert_eq!(
                labels(&epic),
                BTreeSet::from([format!("expansion-run:{}", applied.id).as_str()])
            );
            assert_eq!(fx.row(leaf).await?["parent_task_id"], json!(phase));
            assert_eq!(fx.blockers(phase).await?, BTreeSet::from([leaf]));
        }
        assert_eq!(fx.blockers(leaves[1]).await?, BTreeSet::from([leaves[0]]));
        assert_eq!(fx.blockers(parent).await?, BTreeSet::from(phases));
        assert_eq!(
            created_ids(&applied)?,
            [phases[0], phases[1], leaves[0], leaves[1]]
        );
        Ok(())
    })
}

/// Differs from `_apply.py:156`, which ignores that `mark_applying` changed no row: Python creates
/// the tasks of a cancelled run and raises after the commit.
#[test]
fn a_cancelled_run_is_refused_and_leaves_nothing() -> Result<()> {
    database(async |fx| {
        let parent = fx.parent().await?;
        let compiled = spec(&[plain_leaf("leaf", "phase-1", "Cancelled leaf")], &[]);
        let run = fx.run(parent, &compiled).await?;
        fx.exec(
            "UPDATE expansion_runs SET status = 'cancelled', completed_at = now() WHERE id = $1",
            &[&run],
        )
        .await?;
        let before = fx.snapshot().await?;

        let error = fx.apply(run).await.err().context("apply succeeded")?;

        assert_eq!(
            error.to_string(),
            format!("Expansion run {run} is cancelled, not compiled")
        );
        assert_eq!(fx.snapshot().await?, before);
        Ok(())
    })
}

/// `test_expansion_service_apply.py:29`, at the last write instead of the first edge.
#[test]
fn a_failure_after_the_last_child_leaves_nothing() -> Result<()> {
    database(async |fx| {
        let parent = fx.parent().await?;
        let mut compiled = two_phases();
        compiled["tasks"][0]["affected_files"] = json!(["docs/plan.md"]);
        compiled["deferrals"] = json!([deferral("D1", "Held", &[])]);
        let run = fx.run(parent, &compiled).await?;
        fx.client
            .batch_execute(
                "CREATE FUNCTION refuse_completion() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN
                    IF NEW.status = 'completed' THEN
                        RAISE EXCEPTION 'injected after % tasks',
                            (SELECT count(*) FROM tasks
                              WHERE labels @> jsonb_build_array('expansion-run:' || NEW.id));
                    END IF;
                    RETURN NEW;
                 END $$;
                 CREATE TRIGGER refuse_completion BEFORE UPDATE ON expansion_runs
                    FOR EACH ROW EXECUTE FUNCTION refuse_completion();",
            )
            .await?;
        let before = fx.snapshot().await?;

        let error = fx.apply(run).await.err().context("apply succeeded")?;

        let WriteError::Transaction(TransactionError::Server(server)) = error else {
            bail!("another failure came first: {error}");
        };
        let message = server.as_db_error().map(|error| error.message().to_owned());
        assert_eq!(message.as_deref(), Some("injected after 5 tasks"));
        assert_eq!(fx.snapshot().await?, before);

        fx.client
            .batch_execute("DROP TRIGGER refuse_completion ON expansion_runs")
            .await?;
        assert_eq!(created_ids(&fx.apply(run).await?)?.len(), 5);
        Ok(())
    })
}

/// T:25 and `_apply.py:393-398`: the edge that would close a cycle is skipped, not the apply.
/// Here a leaf waits for the parent itself, so the parent cannot wait for that leaf.
#[test]
fn a_dependency_cycle_skips_only_its_own_edge() -> Result<()> {
    database(async |fx| {
        let (parent, parent_ref) = fx.epic("Expansion parent", None).await?;
        let mut gated = plain_leaf("leaf-1", "phase-1", "Leaf 1");
        gated["external_blocked_by"] = json!([parent_ref]);
        let compiled = spec(&[gated, plain_leaf("leaf-2", "phase-1", "Leaf 2")], &[]);
        let applied = fx.expand(parent, &compiled).await?;
        let (one, two) = (leaf_id(&applied, "leaf-1")?, leaf_id(&applied, "leaf-2")?);
        assert_eq!(fx.blockers(one).await?, BTreeSet::from([parent]));
        assert_eq!(fx.blockers(parent).await?, BTreeSet::from([two]));
        Ok(())
    })
}

/// `_apply.py:151-153,316-319`: a phase may name the parent itself as its root.
#[test]
fn the_parent_can_be_a_declared_root() -> Result<()> {
    database(async |fx| {
        let (parent, parent_ref) = fx.epic("Expansion parent", None).await?;
        let mut compiled = two_phases();
        compiled["deferrals"] = json!([deferral("D1", "Held", &[])]);
        compiled["phases"][0]["root_task_ref"] = json!(parent_ref);
        let applied = fx.expand(parent, &compiled).await?;
        let holder = uuid_at(Some(checkpoint(&applied, "deferral_task_map")?), "D1")?;
        let phases = [
            phase_id(&applied, "phase-p1")?,
            phase_id(&applied, "phase-p2")?,
        ];
        assert_eq!(
            fx.blockers(parent).await?,
            BTreeSet::from([phases[0], phases[1], holder])
        );
        Ok(())
    })
}

/// T:457.
#[test]
fn a_second_apply_is_refused_while_output_remains() -> Result<()> {
    database(async |fx| {
        let parent = fx.parent().await?;
        fx.expand(parent, &two_phases()).await?;
        let again = fx.run(parent, &two_phases()).await?;
        let before = fx.snapshot().await?;
        let error = fx.apply(again).await.err().context("apply succeeded")?;
        assert_eq!(error.to_string(), EXISTING_OUTPUT);
        assert_eq!(fx.snapshot().await?, before);
        Ok(())
    })
}

/// T:492. Both applies wait on the project's task sequence before either looks for output.
#[test]
fn concurrent_applies_create_one_tree() -> Result<()> {
    database(async |fx| {
        let parent = fx.parent().await?;
        let compiled = spec(&[plain_leaf("leaf", "phase-1", "Concurrent leaf")], &[]);
        let runs = [
            fx.run(parent, &compiled).await?,
            fx.run(parent, &compiled).await?,
        ];
        let holder = fx.connect().await?;
        hold_advisory(&holder, &format!("task_seq:{PROJECT}")).await?;
        let both = async { tokio::join!(fx.apply(runs[0]), fx.apply(runs[1])) };
        let (first, second) = while_waiting(&fx, 2, both, async || {
            Ok(holder.batch_execute("COMMIT").await?)
        })
        .await?;
        let refused = match (first, second) {
            (Ok(_), Err(refused)) | (Err(refused), Ok(_)) => refused,
            (first, second) => bail!("not one winner: {:?}, {:?}", first.err(), second.err()),
        };
        assert_eq!(refused.to_string(), EXISTING_OUTPUT);
        assert_eq!(fx.children(parent).await?, ["Concurrent leaf"]);
        Ok(())
    })
}

/// `storage/hub/postgres_pool.py:913`: Python's apply of the same parent holds this key.
#[test]
fn apply_waits_for_a_python_apply_of_the_same_parent() -> Result<()> {
    database(async |fx| {
        let parent = fx.parent().await?;
        let run = fx.run(parent, &two_phases()).await?;
        let holder = fx.connect().await?;
        hold_advisory(&holder, &format!("expansion_apply:{parent}")).await?;
        while_waiting(&fx, 1, fx.apply(run), async || {
            Ok(holder.batch_execute("COMMIT").await?)
        })
        .await??;
        assert_eq!(fx.children(parent).await?.len(), 2);
        Ok(())
    })
}

/// T:553.
#[test]
fn closed_obsolete_output_does_not_block_an_apply() -> Result<()> {
    database(async |fx| {
        let parent = fx.parent().await?;
        let first = spec(&[plain_leaf("leaf", "phase-1", "Old leaf")], &[]);
        let old = leaf_id(&fx.expand(parent, &first).await?, "leaf")?;
        fx.close(old, "moot").await?;
        let closed = fx.row(old).await?;
        let second = spec(&[plain_leaf("leaf-2", "phase-1", "New leaf")], &[]);
        let applied = fx.expand(parent, &second).await?;
        assert_ne!(leaf_id(&applied, "leaf-2")?, old);
        assert_eq!(fx.row(old).await?["closed_at"], closed["closed_at"]);
        assert_eq!(fx.row(old).await?["closed_reason"], "moot");
        assert_eq!(fx.children(parent).await?, ["Old leaf", "New leaf"]);
        Ok(())
    })
}

fn cross_plan(root: &str, blocker: &str) -> Value {
    let mut gated = plain_leaf("1.1::single", "phase-p1", "Consume the contract");
    gated["external_blocked_by"] = json!([blocker]);
    let mut compiled = spec(
        &[gated, plain_leaf("2.1::single", "phase-p2", "Follow up")],
        &[],
    );
    compiled["phases"][0]["root_task_ref"] = json!(root);
    let mut held = deferral("D1", "Gated rollout", &["1.1"]);
    held["external_blocked_by"] = json!([blocker]);
    compiled["deferrals"] = json!([held]);
    compiled
}

/// T:653.
#[test]
fn a_declared_root_takes_its_phase_epic() -> Result<()> {
    database(async |fx| {
        let parent = fx.parent().await?;
        let (root, root_ref) = fx.epic("Declared root", None).await?;
        let (other, other_ref) = fx.epic("Another plan's task", None).await?;
        let applied = fx
            .expand(parent, &cross_plan(&root_ref, &other_ref))
            .await?;
        let (rooted, default) = (
            phase_id(&applied, "phase-p1")?,
            phase_id(&applied, "phase-p2")?,
        );
        assert_eq!(fx.row(rooted).await?["parent_task_id"], json!(root));
        assert_eq!(fx.row(default).await?["parent_task_id"], json!(parent));
        let (one, two) = (
            leaf_id(&applied, "1.1::single")?,
            leaf_id(&applied, "2.1::single")?,
        );
        assert_eq!(fx.blockers(one).await?, BTreeSet::from([other]));
        assert_eq!(fx.blockers(two).await?, BTreeSet::new());
        assert_eq!(fx.blockers(root).await?, BTreeSet::from([rooted]));
        let holder = uuid_at(Some(checkpoint(&applied, "deferral_task_map")?), "D1")?;
        assert_eq!(fx.blockers(holder).await?, BTreeSet::from([one, other]));
        assert_eq!(
            fx.blockers(parent).await?,
            BTreeSet::from([rooted, default, holder])
        );
        Ok(())
    })
}

/// T:700, for a leaf's blocker and for a phase root; a task of another project is unknown too
/// (`_common.py:190`).
#[test]
fn an_unknown_declared_task_refuses_the_apply() -> Result<()> {
    database(async |fx| {
        let parent = fx.parent().await?;
        let (_, known) = fx.epic("Declared root", None).await?;
        let mut foreign = String::new();
        for _ in 0..20 {
            foreign = fx
                .task_in(FOREIGN_PROJECT, "Foreign", None, "epic")
                .await?
                .1;
        }
        for (root, blocker, unknown) in [
            (known.as_str(), "#999999", "#999999"),
            ("#999999", known.as_str(), "#999999"),
            (known.as_str(), foreign.as_str(), foreign.as_str()),
        ] {
            let run = fx.run(parent, &cross_plan(root, blocker)).await?;
            let before = fx.snapshot().await?;
            let error = fx.apply(run).await.err().context("apply succeeded")?;
            assert_eq!(
                error.to_string(),
                format!("plan declares task {unknown}, which does not exist in this project")
            );
            assert_eq!(fx.snapshot().await?, before);
        }
        Ok(())
    })
}

/// T:727: a declared root above the parent is locked after the parent, as a close does it.
#[test]
fn a_declared_ancestor_is_locked_after_the_parent() -> Result<()> {
    database(async |fx| {
        let (grandparent, grandparent_ref) = fx.epic("Program epic", None).await?;
        let (parent, _) = fx.epic("Expansion parent", Some(grandparent)).await?;
        let (_, other_ref) = fx.epic("Another plan's task", None).await?;
        let run = fx
            .run(parent, &cross_plan(&grandparent_ref, &other_ref))
            .await?;
        let holder = fx.connect().await?;
        hold_task(&holder, parent).await?;
        let applied = while_waiting(&fx, 1, fx.apply(run), async || {
            holder
                .batch_execute("SET LOCAL lock_timeout = '2s'")
                .await?;
            lock_task(&holder, grandparent)
                .await
                .context("apply holds the ancestor before the parent")?;
            Ok(holder.batch_execute("COMMIT").await?)
        })
        .await??;
        let rooted = phase_id(&applied, "phase-p1")?;
        assert_eq!(fx.row(rooted).await?["parent_task_id"], json!(grandparent));
        Ok(())
    })
}

/// `_apply.py:160-162`: the parent and every closed ancestor reopen; an open one keeps its
/// `updated_at`. A running agent on the parent does not refuse this, unlike a task reopen,
/// because Python clears the closure directly (`storage/tasks/_transitions.py:45`).
#[test]
fn a_closed_parent_reopens_with_its_ancestors() -> Result<()> {
    database(async |fx| {
        let (top, _) = fx.epic("Closed grandparent", None).await?;
        let (middle, _) = fx.epic("Open ancestor", Some(top)).await?;
        let (parent, _) = fx.epic("Expansion parent", Some(middle)).await?;
        fx.exec(
            "UPDATE tasks SET closed_at = now(), closed_reason = 'done', closed_commit_sha = $2,
                              closed_in_session_id = $3
              WHERE id = ANY($1)",
            &[&vec![top, parent], &COMMIT, &SESSION],
        )
        .await?;
        fx.exec(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                     provider, status, prompt, task_id)
             VALUES (gen_random_uuid(), $1::text::uuid, $2, $2, 'codex', 'running', 'fixture', $3)",
            &[&MACHINE, &SESSION, &parent],
        )
        .await?;
        let open_before = fx.row(middle).await?;
        fx.expand(parent, &two_phases()).await?;
        for task in [top, parent] {
            let row = fx.row(task).await?;
            for column in [
                "closed_at",
                "closed_reason",
                "closed_commit_sha",
                "closed_in_session_id",
            ] {
                assert_eq!(row[column], Value::Null, "{column}");
            }
        }
        assert_eq!(fx.row(middle).await?, open_before);
        let status = fx
            .client
            .query_one(
                "SELECT status FROM agent_runs WHERE task_id = $1",
                &[&parent],
            )
            .await?;
        assert_eq!(status.get::<_, String>(0), "running");
        Ok(())
    })
}

/// T:176.
#[test]
fn a_placeholder_deferral_gets_a_holder_task() -> Result<()> {
    database(async |fx| {
        let parent = fx.parent().await?;
        let mut compiled = spec(&[plain_leaf("1.1::single", "phase-p1", "Leaf 1")], &[]);
        let mut tracked = deferral("D2", "Already tracked", &[]);
        tracked["task_ref"] = json!("#4242");
        compiled["deferrals"] = json!([deferral("D1", "Native default flip", &["1.1"]), tracked]);
        let applied = fx.expand(parent, &compiled).await?;
        let holders = checkpoint(&applied, "deferral_task_map")?;
        assert_eq!(holders.as_object().map(serde_json::Map::len), Some(1));
        let holder = uuid_at(Some(holders), "D1")?;
        let leaf = leaf_id(&applied, "1.1::single")?;
        assert_eq!(created_ids(&applied)?, [leaf, holder]);
        let task = fx.row(holder).await?;
        assert_eq!(task["parent_task_id"], json!(parent));
        assert_eq!(task["title"], "Native default flip");
        assert_eq!(task["category"], "planning");
        assert_eq!(
            labels(&task),
            BTreeSet::from([
                "deferred-from:plan:D1",
                format!("expansion-run:{}", applied.id).as_str(),
                "needs-planning",
            ])
        );
        assert_eq!(
            task["description"],
            "Deferred from plan `plan` section D1; created at expansion apply.\n\n\
             Reason: gated on evidence\nOwner: synthetic-owner\n\
             Gated by plan sections: 1.1\n\n\
             This task holds the obligation only; it carries `needs-planning` until its \
             spec is written once the gate passes.\n\n\
             Original acceptance items:\n- D1.1: The switch is flipped"
        );
        assert_eq!(
            task["validation_criteria"],
            "Plan this deferred work (a plan or an expansion of this task) before it is \
             dispatched, then deliver the acceptance items deferred from plan \
             `plan` section D1:\n- D1.1: The switch is flipped"
        );
        assert_eq!(fx.blockers(holder).await?, BTreeSet::from([leaf]));
        assert_eq!(fx.blockers(parent).await?, BTreeSet::from([leaf, holder]));
        Ok(())
    })
}

/// `_deferrals.py:64-68`.
#[test]
fn a_deferral_on_a_section_without_a_task_refuses_the_apply() -> Result<()> {
    database(async |fx| {
        let parent = fx.parent().await?;
        let mut compiled = spec(&[plain_leaf("1.1::single", "phase-p1", "Leaf 1")], &[]);
        compiled["deferrals"] = json!([deferral("D1", "Held", &["9.9"])]);
        let run = fx.run(parent, &compiled).await?;
        let before = fx.snapshot().await?;
        let error = fx.apply(run).await.err().context("apply succeeded")?;
        assert_eq!(
            error.to_string(),
            "deferred section 'D1' depends on '9.9', which produced no task in this expansion run"
        );
        assert_eq!(fx.snapshot().await?, before);
        Ok(())
    })
}

/// `_apply.py:63-76` and `test_expansion_service.py:153`. The run's foreign key normally rules
/// out a missing parent, so that case drops it.
#[test]
fn an_unusable_run_is_refused() -> Result<()> {
    database(async |fx| {
        let parent = fx.parent().await?;
        let unknown = Uuid::from_u128(0xdead);
        let uncompiled = fx.run(parent, &json!({})).await?;
        let mut manual = two_phases();
        manual["tasks"][1]["category"] = json!("manual");
        let manual = fx.run(parent, &manual).await?;
        fx.client
            .batch_execute(
                "ALTER TABLE expansion_runs DROP CONSTRAINT expansion_runs_parent_task_id_fkey",
            )
            .await?;
        let orphan = fx.run(unknown, &two_phases()).await?;
        let before = fx.snapshot().await?;
        for (run, message) in [
            (unknown, format!("Expansion run {unknown} not found")),
            (
                uncompiled,
                format!("Expansion run {uncompiled} has no compiled spec"),
            ),
            (
                manual,
                "Cannot apply invalid compiled spec: \
                 Task leaf-2 has unsupported category:manual"
                    .to_owned(),
            ),
            (orphan, format!("Task {unknown} not found")),
        ] {
            let error = fx.apply(run).await.err().context("apply succeeded")?;
            assert_eq!(error.to_string(), message);
            assert_eq!(fx.snapshot().await?, before);
        }
        Ok(())
    })
}

/// `_apply.py:109,181,209`: the parent's project owns the output, whatever project the run names.
#[test]
fn a_parent_of_another_project_keeps_its_output_there() -> Result<()> {
    database(async |fx| {
        let (parent, _) = fx
            .task_in(FOREIGN_PROJECT, "Foreign parent", None, "epic")
            .await?;
        let applied = fx.expand(parent, &two_phases()).await?;
        for task in created_ids(&applied)? {
            assert_eq!(fx.row(task).await?["project_id"], FOREIGN_PROJECT);
        }
        Ok(())
    })
}

/// Ruling on #27393, point 3.
#[test]
fn apply_refuses_superseded_and_revoked_leases() -> Result<()> {
    database(async |fx| {
        let parent = fx.parent().await?;
        let run = fx.run(parent, &two_phases()).await?;
        refuses_lost_leases(&fx, async || fx.apply(run).await).await
    })
}

/// Ruling on #27393, point 3. A successor waits for the fence that a running apply shares, so an
/// apply can lose its lease midway only by losing its connection.
#[test]
fn an_apply_that_loses_its_connection_leaves_nothing() -> Result<()> {
    database(async |fx| {
        let parent = fx.parent().await?;
        let run = fx.run(parent, &two_phases()).await?;
        let before = fx.snapshot().await?;
        let key = WriteFence::new(TOKEN, 1).key();
        let successor = async || -> Result<bool> {
            let row = fx
                .client
                .query_one("SELECT pg_try_advisory_xact_lock($1)", &[&key])
                .await?;
            Ok(row.get(0))
        };
        let holder = fx.connect().await?;
        hold_advisory(&holder, DEPENDENCY_LOCK).await?;
        let lost = while_waiting(&fx, 1, fx.apply(run), async || {
            ensure!(!successor().await?, "the apply does not hold the fence");
            let ended = fx
                .exec(
                    "SELECT pg_terminate_backend(pid) FROM pg_stat_activity
                      WHERE datname = current_database() AND application_name = $1
                        AND wait_event_type = 'Lock'",
                    &[&APP],
                )
                .await?;
            ensure!(ended == 1, "{ended} backends ended");
            Ok(())
        })
        .await?;
        let lost = lost.err();
        assert!(matches!(lost, Some(WriteError::Transaction(_))), "{lost:?}");
        holder.batch_execute("ROLLBACK").await?;
        poll(successor).await?;
        assert_eq!(fx.snapshot().await?, before);
        refuses_lost_leases(&fx, async || fx.apply(run).await).await
    })
}
