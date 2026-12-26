//! A second expansion of a task whose leaves all name a plan section.
//! R = `expansion/test_reexpand_reconciliation.py`.
use super::*;

const P1: &str = "phase-1";

fn report(run: &ExpansionRun) -> Result<&Value> {
    checkpoint(run, "reconciliation")
}

fn bound(section: &str, task: Uuid) -> Value {
    json!([{"section_id": section, "task_id": task}])
}

fn untouched(section: &str, task: Uuid, reason: &str) -> Value {
    json!([{"section_id": section, "task_id": task, "reason": reason}])
}

/// Applies one section, returning the parent, its leaf and an amended run that is not applied.
async fn amended_leaf(fx: &Fx) -> Result<(Uuid, Uuid, Uuid)> {
    let parent = fx.parent().await?;
    let first = spec(&[section_leaf("leaf-11", "1.1", P1, "Original title")], &[]);
    let leaf = leaf_id(&fx.expand(parent, &first).await?, "leaf-11")?;
    let amended = spec(
        &[section_leaf("again-11", "1.1", P1, "Rewritten title")],
        &[],
    );
    Ok((parent, leaf, fx.run(parent, &amended).await?))
}

/// R:143.
#[test]
fn a_closed_leaf_stays_an_open_leaf_updates_and_a_new_section_is_added() -> Result<()> {
    database(async |fx| {
        let parent = fx.parent().await?;
        let mut open = section_leaf("leaf-12", "1.2", P1, "Open section");
        open["affected_files"] = json!(["src/old.rs"]);
        let first = spec(
            &[section_leaf("leaf-11", "1.1", P1, "Contract"), open],
            &[("leaf-12", "leaf-11")],
        );
        let applied = fx.expand(parent, &first).await?;
        let (kept, reused) = (leaf_id(&applied, "leaf-11")?, leaf_id(&applied, "leaf-12")?);
        fx.close(kept, "done").await?;
        let closed = fx.row(kept).await?;

        let mut changed = section_leaf("again-12", "1.2", P1, "Open section amended");
        changed["priority"] = json!(1);
        changed["assigned_agent"] = json!("synthetic-agent");
        changed["affected_files"] = json!(["src/new.rs"]);
        let amended = spec(
            &[
                section_leaf("again-11", "1.1", P1, "Contract renamed"),
                changed,
                section_leaf("new-13", "1.3", P1, "Added section"),
            ],
            &[("new-13", "again-11")],
        );
        let reconciled = fx.expand(parent, &amended).await?;

        let created = leaf_id(&reconciled, "new-13")?;
        assert_eq!(leaf_id(&reconciled, "again-11")?, kept);
        assert_eq!(leaf_id(&reconciled, "again-12")?, reused);
        assert_eq!(
            report(&reconciled)?,
            &json!({
                "preserved": bound("1.1", kept),
                "reused": bound("1.2", reused),
                "created": bound("1.3", created),
                "removed": [], "untouched": [], "skipped_edges": []
            })
        );
        assert_eq!(fx.row(kept).await?, closed);
        let task = fx.row(reused).await?;
        assert_eq!(task["closed_at"], Value::Null);
        assert_eq!(task["title"], "Open section amended");
        assert_eq!(
            task["description"],
            "Plan section `1.2`.\n\nOpen section amended"
        );
        assert_eq!(
            task["validation_criteria"],
            "Open section amended is observable."
        );
        assert_eq!(task["priority"], 1);
        assert_eq!(task["assigned_agent"], "synthetic-agent");
        assert_eq!(
            fx.files(reused).await?,
            [("src/new.rs".to_owned(), "expansion".to_owned())]
        );
        assert_eq!(
            fx.children(parent).await?,
            ["Contract", "Open section amended", "Added section"]
        );
        assert_eq!(fx.blockers(created).await?, BTreeSet::from([kept]));
        Ok(())
    })
}

/// R:199 and R:232, with the source order claimed, commits, escalated (`_reconcile.py:186-191`).
#[test]
fn a_started_leaf_is_reported_and_not_rewritten() -> Result<()> {
    database(async |fx| {
        for (reason, change) in [
            ("claimed", format!("claimed_by_session_id = '{SESSION}'")),
            ("linked_commits", format!("commits = '[\"{COMMIT}\"]'")),
            ("linked_commits", format!("closed_commit_sha = '{COMMIT}'")),
            ("escalated", "escalated_at = now()".to_owned()),
        ] {
            let (parent, leaf, amended) = amended_leaf(&fx).await?;
            fx.exec(
                &format!("UPDATE tasks SET {change} WHERE id = $1"),
                &[&leaf],
            )
            .await?;
            let before = fx.row(leaf).await?;
            let reconciled = fx.apply(amended).await?;
            assert_eq!(
                report(&reconciled)?["untouched"],
                untouched("1.1", leaf, reason),
                "{change}"
            );
            for key in ["preserved", "reused", "created", "removed"] {
                assert_eq!(report(&reconciled)?[key], json!([]), "{change}: {key}");
            }
            assert_eq!(fx.row(leaf).await?, before, "{change}");
            assert_eq!(leaf_id(&reconciled, "again-11")?, leaf);
            assert_eq!(fx.children(parent).await?, ["Original title"]);
        }
        Ok(())
    })
}

/// `_reconcile.py:98,181`: a leaf closed as moot counts as gone, so its section gets a new one.
#[test]
fn a_moot_leaf_is_replaced() -> Result<()> {
    database(async |fx| {
        let parent = fx.parent().await?;
        let leaves = |one: &str, two: &str| {
            spec(
                &[
                    section_leaf(one, "1.1", P1, "Dropped"),
                    section_leaf(two, "1.2", P1, "Alive"),
                ],
                &[],
            )
        };
        let applied = fx.expand(parent, &leaves("leaf-11", "leaf-12")).await?;
        let (moot, alive) = (leaf_id(&applied, "leaf-11")?, leaf_id(&applied, "leaf-12")?);
        fx.close(moot, "moot").await?;
        let closed = fx.row(moot).await?;
        let reconciled = fx.expand(parent, &leaves("again-11", "again-12")).await?;
        let created = leaf_id(&reconciled, "again-11")?;
        assert_ne!(created, moot);
        assert_eq!(report(&reconciled)?["created"], bound("1.1", created));
        assert_eq!(report(&reconciled)?["reused"], bound("1.2", alive));
        assert_eq!(report(&reconciled)?["removed"], json!([]));
        assert_eq!(fx.row(moot).await?, closed);
        Ok(())
    })
}

/// R:265.
#[test]
fn a_removed_section_is_reported_and_keeps_its_task() -> Result<()> {
    database(async |fx| {
        let parent = fx.parent().await?;
        let first = spec(
            &[
                section_leaf("leaf-11", "1.1", P1, "Kept"),
                section_leaf("leaf-12", "1.2", P1, "Removed"),
            ],
            &[],
        );
        let applied = fx.expand(parent, &first).await?;
        let (kept, removed) = (leaf_id(&applied, "leaf-11")?, leaf_id(&applied, "leaf-12")?);
        let before = fx.row(removed).await?;
        let amended = spec(&[section_leaf("again-11", "1.1", P1, "Kept amended")], &[]);
        let reconciled = fx.expand(parent, &amended).await?;
        assert_eq!(report(&reconciled)?["removed"], bound("1.2", removed));
        assert_eq!(report(&reconciled)?["reused"], bound("1.1", kept));
        assert_eq!(fx.row(removed).await?, before);
        Ok(())
    })
}

/// `_reconcile.py:79-87`: one leaf without a section, old or new, makes the output unmatched.
#[test]
fn a_leaf_without_a_section_cannot_be_reconciled() -> Result<()> {
    database(async |fx| {
        let named = spec(&[section_leaf("leaf-11", "1.1", P1, "Named")], &[]);
        let mixed = spec(
            &[
                section_leaf("leaf-11", "1.1", P1, "Named"),
                plain_leaf("leaf-12", P1, "Unnamed"),
            ],
            &[],
        );
        for (first, second) in [(&named, &mixed), (&mixed, &named)] {
            let parent = fx.parent().await?;
            fx.expand(parent, first).await?;
            let run = fx.run(parent, second).await?;
            let before = fx.snapshot().await?;
            let error = fx.apply(run).await.err().context("apply succeeded")?;
            assert_eq!(error.to_string(), EXISTING_OUTPUT);
            assert_eq!(fx.snapshot().await?, before);
        }
        Ok(())
    })
}

/// R:584.
#[test]
fn protected_leaves_get_no_new_blockers() -> Result<()> {
    database(async |fx| {
        let parent = fx.parent().await?;
        let sections = ["1.1", "1.2", "1.3"];
        let old: Vec<Value> = sections
            .iter()
            .map(|section| section_leaf(&format!("old-{section}"), section, P1, "Started"))
            .collect();
        let applied = fx.expand(parent, &spec(&old, &[])).await?;
        let mut started = Vec::new();
        for section in sections {
            started.push(leaf_id(&applied, &format!("old-{section}"))?);
        }
        fx.close(started[0], "done").await?;
        fx.exec(
            "UPDATE tasks SET claimed_by_session_id = $2 WHERE id = $1",
            &[&started[1], &SESSION],
        )
        .await?;
        fx.exec(
            "UPDATE tasks SET commits = jsonb_build_array($2::text) WHERE id = $1",
            &[&started[2], &COMMIT],
        )
        .await?;
        let amended = spec(
            &[
                section_leaf("again-1", "1.1", P1, "Renamed"),
                section_leaf("again-2", "1.2", P1, "Renamed"),
                section_leaf("again-3", "1.3", P1, "Renamed"),
                section_leaf("new-4", "1.4", P1, "Added blocker"),
                section_leaf("new-5", "1.5", P1, "Depends on closed"),
            ],
            &[
                ("again-1", "new-4"),
                ("again-2", "new-4"),
                ("again-3", "new-4"),
                ("new-5", "again-1"),
            ],
        );
        let reconciled = fx.expand(parent, &amended).await?;
        let blocker = leaf_id(&reconciled, "new-4")?;
        let mut skipped = Vec::new();
        for (section, task) in sections.into_iter().zip(&started) {
            assert_eq!(fx.blockers(*task).await?, BTreeSet::new(), "{section}");
            assert_eq!(fx.row(*task).await?["title"], "Started", "{section}");
            skipped.push(json!({"section_id": section, "task_id": task, "depends_on": blocker}));
        }
        assert_eq!(report(&reconciled)?["skipped_edges"], json!(skipped));
        assert_eq!(
            fx.blockers(leaf_id(&reconciled, "new-5")?).await?,
            BTreeSet::from([started[0]])
        );
        Ok(())
    })
}

fn phased(one: &[(&str, &str)], two: &str) -> Value {
    let mut leaves: Vec<Value> = one
        .iter()
        .map(|(id, section)| section_leaf(id, section, P1, section))
        .collect();
    leaves.push(section_leaf(two, "2.1", "phase-2", "2.1"));
    spec(&leaves, &[])
}

/// R:652.
#[test]
fn a_closed_phase_reopens_for_a_new_section() -> Result<()> {
    database(async |fx| {
        let parent = fx.parent().await?;
        let applied = fx
            .expand(parent, &phased(&[("leaf-11", "1.1")], "leaf-21"))
            .await?;
        let phases = [phase_id(&applied, P1)?, phase_id(&applied, "phase-2")?];
        for task in [
            leaf_id(&applied, "leaf-11")?,
            phases[0],
            leaf_id(&applied, "leaf-21")?,
            phases[1],
        ] {
            fx.close(task, "done").await?;
        }
        let amended = phased(&[("again-11", "1.1"), ("new-12", "1.2")], "again-21");
        let reconciled = fx.expand(parent, &amended).await?;
        assert_eq!(phase_id(&reconciled, P1)?, phases[0]);
        let created = fx.row(leaf_id(&reconciled, "new-12")?).await?;
        assert_eq!(created["parent_task_id"], json!(phases[0]));
        assert_eq!(fx.row(phases[0]).await?["closed_at"], Value::Null);
        assert_ne!(fx.row(phases[1]).await?["closed_at"], Value::Null);
        assert_eq!(fx.children(parent).await?.len(), 2);
        Ok(())
    })
}

/// R:696.
#[test]
fn a_deferral_holder_is_reused_and_a_dropped_one_reported() -> Result<()> {
    database(async |fx| {
        let parent = fx.parent().await?;
        let compiled = |title: &str, deferrals: Value| {
            let mut compiled = spec(&[section_leaf("1.1::single", "1.1", P1, title)], &[]);
            compiled["deferrals"] = deferrals;
            compiled
        };
        let holder_of =
            |run: &ExpansionRun| uuid_at(Some(checkpoint(run, "deferral_task_map")?), "D1");
        let first = compiled("Gate", json!([deferral("D1", "Deferred holder", &[])]));
        let holder = holder_of(&fx.expand(parent, &first).await?)?;
        assert_eq!(fx.blockers(holder).await?, BTreeSet::new());

        let again = compiled("Gate two", json!([deferral("D1", "Renamed", &["1.1"])]));
        let reapplied = fx.expand(parent, &again).await?;
        assert_eq!(holder_of(&reapplied)?, holder);
        assert_eq!(fx.children(parent).await?, ["Gate two", "Deferred holder"]);
        assert_eq!(
            fx.blockers(holder).await?,
            BTreeSet::from([leaf_id(&reapplied, "1.1::single")?])
        );

        let before = fx.row(holder).await?;
        let dropped = fx
            .expand(parent, &compiled("Gate three", json!([])))
            .await?;
        assert_eq!(report(&dropped)?["removed"], bound("D1", holder));
        assert_eq!(fx.row(holder).await?, before);
        Ok(())
    })
}

/// R:756. The old run's labels go, and a security review that was asked for stays.
#[test]
fn a_reused_leaf_gets_the_labels_of_a_new_one() -> Result<()> {
    database(async |fx| {
        let parent = fx.parent().await?;
        let grouped = |id: &str| {
            let mut leaf = section_leaf(id, "1.1", P1, "Grouped");
            leaf["execution_group"] = json!("wave");
            spec(&[leaf], &[])
        };
        let leaf = leaf_id(&fx.expand(parent, &grouped("leaf-11")).await?, "leaf-11")?;
        fx.exec(
            "UPDATE tasks SET labels = labels || '[\"security-review\", \"stray\"]' WHERE id = $1",
            &[&leaf],
        )
        .await?;
        let reconciled = fx.expand(parent, &grouped("again-11")).await?;
        assert_eq!(
            labels(&fx.row(leaf).await?),
            BTreeSet::from([
                "covers:plan:1.1:1.1.1",
                "parallel:wave",
                format!("expansion-run:{}", reconciled.id).as_str(),
                "security-review",
            ])
        );
        Ok(())
    })
}

/// R:426 and R:856. These rows also show that apply reads what another transaction committed
/// while it waited, which is why Python requires Read Committed (R:1033).
#[test]
fn a_change_committed_first_is_not_rewritten() -> Result<()> {
    database(async |fx| {
        for (key, reason, change) in [
            (
                "untouched",
                Some("claimed"),
                format!("claimed_by_session_id = '{SESSION}'"),
            ),
            (
                "untouched",
                Some("linked_commits"),
                format!("commits = '[\"{COMMIT}\"]'"),
            ),
            (
                "preserved",
                None,
                "closed_at = now(), closed_reason = 'done'".to_owned(),
            ),
        ] {
            let (_, leaf, amended) = amended_leaf(&fx).await?;
            let holder = fx.connect().await?;
            hold_task(&holder, leaf).await?;
            let reconciled = while_waiting(&fx, 1, fx.apply(amended), async || {
                holder
                    .execute(
                        &format!("UPDATE tasks SET {change} WHERE id = $1"),
                        &[&leaf],
                    )
                    .await?;
                Ok(holder.batch_execute("COMMIT").await?)
            })
            .await??;
            let expected = reason.map_or_else(
                || bound("1.1", leaf),
                |reason| untouched("1.1", leaf, reason),
            );
            assert_eq!(report(&reconciled)?[key], expected, "{change}");
            assert_eq!(fx.row(leaf).await?["title"], "Original title", "{change}");
        }
        Ok(())
    })
}

/// Leaves are locked by id, whatever the order of the spec. Python locks them in spec order.
#[test]
fn existing_leaves_are_locked_by_id() -> Result<()> {
    database(async |fx| {
        let parent = fx.parent().await?;
        let sections = |prefix: &str, order: [&str; 2]| {
            let leaf = |section| section_leaf(&format!("{prefix}-{section}"), section, P1, section);
            spec(&order.map(leaf), &[])
        };
        let first = fx.expand(parent, &sections("leaf", ["1.1", "1.2"])).await?;
        let (one, two) = (leaf_id(&first, "leaf-1.1")?, leaf_id(&first, "leaf-1.2")?);
        // The amended spec names the leaf with the higher id first.
        let (low, high, order) = if one < two {
            (one, two, ["1.2", "1.1"])
        } else {
            (two, one, ["1.1", "1.2"])
        };
        let amended = fx.run(parent, &sections("again", order)).await?;
        let holder = fx.connect().await?;
        hold_task(&holder, low).await?;
        while_waiting(&fx, 1, fx.apply(amended), async || {
            holder
                .execute(
                    "SELECT id FROM tasks WHERE id = $1 FOR UPDATE NOWAIT",
                    &[&high],
                )
                .await
                .context("the apply holds a leaf out of order")?;
            Ok(holder.batch_execute("COMMIT").await?)
        })
        .await??;
        Ok(())
    })
}

/// R:515 and R:787: a claim or a commit link waits for the leaf that apply rewrites.
#[test]
fn a_change_that_comes_second_waits_for_the_apply() -> Result<()> {
    database(async |fx| {
        for (column, value, change) in [
            (
                "claimed_by_session_id",
                json!(SESSION),
                format!("claimed_by_session_id = '{SESSION}'"),
            ),
            (
                "commits",
                json!([COMMIT]),
                format!("commits = '[\"{COMMIT}\"]'"),
            ),
        ] {
            let (_, leaf, amended) = amended_leaf(&fx).await?;
            let holder = fx.connect().await?;
            let writer = fx.connect().await?;
            let pid: i32 = writer
                .query_one("SELECT pg_backend_pid()", &[])
                .await?
                .get(0);
            hold_advisory(&holder, DEPENDENCY_LOCK).await?;
            let mut second = None;
            while_waiting(&fx, 1, fx.apply(amended), async || {
                second = Some(tokio::spawn(async move {
                    let update = format!("UPDATE tasks SET {change} WHERE id = $1");
                    writer.execute(&update, &[&leaf]).await
                }));
                poll(async || {
                    let row = fx
                        .client
                        .query_one(
                            "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                                             WHERE pid = $1 AND wait_event_type = 'Lock')",
                            &[&pid],
                        )
                        .await?;
                    Ok(row.get(0))
                })
                .await?;
                Ok(holder.batch_execute("COMMIT").await?)
            })
            .await??;
            second.context("the change never started")?.await??;
            let row = fx.row(leaf).await?;
            assert_eq!(row["title"], "Rewritten title", "{column}");
            assert_eq!(row[column], value);
        }
        Ok(())
    })
}

/// R:925: apply locks phase epics before the parent, so a close that holds a phase can take it.
#[test]
fn closing_a_removed_leaf_does_not_deadlock_with_an_apply() -> Result<()> {
    database(async |fx| {
        let parent = fx.parent().await?;
        let first = phased(&[("leaf-a", "1.1"), ("leaf-c", "1.2")], "leaf-b");
        let applied = fx.expand(parent, &first).await?;
        let removed = leaf_id(&applied, "leaf-c")?;
        let phase = phase_id(&applied, P1)?;
        fx.close(leaf_id(&applied, "leaf-a")?, "done").await?;
        let amended = phased(&[("again-a", "1.1"), ("new-n", "1.3")], "again-b");
        let run = fx.run(parent, &amended).await?;
        let holder = fx.connect().await?;
        hold_task(&holder, removed).await?;
        lock_task(&holder, phase).await?;
        let reconciled = while_waiting(&fx, 1, fx.apply(run), async || {
            holder
                .batch_execute("SET LOCAL lock_timeout = '2s'")
                .await?;
            lock_task(&holder, parent)
                .await
                .context("apply holds the parent before the phase")?;
            holder
                .execute(
                    "UPDATE tasks SET closed_at = now(), closed_reason = 'done' WHERE id = $1",
                    &[&removed],
                )
                .await?;
            Ok(holder.batch_execute("COMMIT").await?)
        })
        .await??;
        assert_ne!(fx.row(removed).await?["closed_at"], Value::Null);
        let added = fx.row(leaf_id(&reconciled, "new-n")?).await?;
        assert_eq!(added["parent_task_id"], json!(phase));
        Ok(())
    })
}
