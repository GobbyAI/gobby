//! Candidates that are already on the tip: replayed receipts, landings read back from the branch
//! reflog, landing freezes, and the task worktree they mark (`_recover_landing`,
//! `_mark_task_worktree`).

use anyhow::{Context as _, Result, ensure};
use serde_json::{Value, json};
use uuid::Uuid;

use super::*;

/// A reflog message of a landing, as this daemon and Python write it.
fn action(candidate: &str, mode: &str, class: &str, lander: Option<&str>) -> String {
    let lander = lander.map_or(String::new(), |lander| format!(" lander={lander}"));
    format!("gobby-land candidate={candidate} mode={mode} class={class}{lander}")
}

/// What a landing recovered from the reflog reports: provenance, mode, class and lander.
fn recovered(answer: &Value) -> [&str; 4] {
    [
        "provenance",
        "mode",
        "activation_class",
        "landed_by_session_id",
    ]
    .map(|key| answer[key].as_str().unwrap_or("missing"))
}

const UNKNOWN: [&str; 4] = ["unknown", "already_landed", "unknown", "unknown"];

/// Lands twice with another commit in between: one receipt and one set of messages, and the
/// second answer is the first.
async fn land_twice(world: &World, task: &Task, sha: &str) -> Result<Value> {
    let first = world.land(task, sha).await?;
    let receipt = world.receipt(task).await?;
    let messages = world.messages.stored.lock().unwrap().len();
    world.git(&["commit", "-q", "--allow-empty", "-m", "later writer"])?;
    let second = world.land(task, sha).await?;
    assert_eq!(second.to_string(), first.to_string());
    assert_eq!(world.receipt(task).await?.text, receipt.text);
    assert_eq!(world.messages.stored.lock().unwrap().len(), messages);
    Ok(first)
}

#[test]
fn a_replay_returns_the_first_landers_receipt() -> Result<()> {
    with_world(async |world| {
        let sha = world.candidate("lane", &[("docs/replay.md", "x\n")], &world.base)?;
        let task = world.task(&[&sha]).await?;
        let first = world.land(&task, &sha).await?;
        assert_eq!(first["already_landed"], false, "{first}");
        let receipt = world.receipt(&task).await?;
        let messages = world.messages.stored.lock().unwrap().len();
        let refreshed = world.index.0.lock().unwrap().len();
        world.shim.take("targets")?;

        let mut expected = first;
        expected["already_landed"] = json!(true);
        // A freeze governs ref movement only, so it never hides a landing.
        for freeze in [None, Some(None), Some(Some(CREATOR))] {
            if let Some(bound) = freeze {
                world.freeze(bound)?;
            }
            for caller in [LANDER, OTHER] {
                let replay = world.land_as(caller, &task, &sha).await?;
                assert_eq!(replay.to_string(), expected.to_string());
            }
        }
        // Who may land still counts.
        let answer = world.land_as(PLAIN, &task, &sha).await?;
        let refusal = json!({
            "landed": false,
            "error": "landing_authority_required",
            "blockers": ["landing_authority_required"],
            "commit_sha": sha,
        });
        assert_eq!(answer.to_string(), refusal.to_string());

        assert_eq!(world.receipt(&task).await?.id, receipt.id);
        assert_eq!(world.messages.stored.lock().unwrap().len(), messages);
        assert_eq!(world.index.0.lock().unwrap().len(), refreshed);
        assert_eq!(world.shim.take("targets")?, [""; 0]);
        assert_eq!(world.tip()?, sha);
        Ok(())
    })
}

#[test]
fn a_freeze_stops_every_lander_but_its_bound_claim_holder() -> Result<()> {
    with_world(async |world| {
        let sha = world.candidate("lane", &[("docs/bound.md", "x\n")], &world.base)?;
        let task = world.task(&[&sha]).await?;
        let unheld = world.task(&[]).await?;
        world
            .client
            .execute(
                "UPDATE tasks SET claimed_by_session_id = NULL WHERE id = $1::text::uuid",
                &[&unheld.id],
            )
            .await?;
        let frozen = refused(&sha, "none", &[], &["landing_frozen"]);
        for (bound, caller) in [
            (None, LANDER),
            (Some(unheld.id.as_str()), LANDER),
            (Some(unheld.id.as_str()), OTHER),
            (Some(task.id.as_str()), OTHER),
        ] {
            world.freeze(bound)?;
            let answer = world.land_as(caller, &task, &sha).await?;
            assert_eq!(answer.to_string(), frozen.to_string(), "{bound:?} {caller}");
        }
        // A freeze nobody can read is on, and belongs to nobody.
        fs::write(freeze_path(&world.common()), "{not json")?;
        let answer = world.land(&task, &sha).await?;
        assert_eq!(answer.to_string(), frozen.to_string());
        assert_eq!(world.tip()?, world.base);
        assert!(!world.escalation(&task).await?.0);

        world.freeze(Some(&task.id))?;
        let answer = world.land(&task, &sha).await?;
        assert_eq!(answer["landed"], true, "{answer}");
        assert_eq!(world.tip()?, sha);
        Ok(())
    })
}

/// Every history a candidate can already be on the tip through. What the reflog cannot prove is
/// `unknown`, never a guess.
#[test]
fn a_landing_without_a_receipt_is_read_from_the_reflog() -> Result<()> {
    with_world(async |mut world| {
        for scenario in [
            "ff",
            "two_parent_ff",
            "merge",
            "stacked",
            "closed",
            "expired",
            "unreadable",
            "reftable",
            "malformed_line",
            "malformed_action",
            "foreign_writer",
            "zero_old",
            "missing_old",
            "missing_new",
            "missing_action_candidate",
            "rewound",
        ] {
            world.fresh().await?;
            let mut sha = world.candidate("lane", &[("docs/change.md", "x\n")], &world.base)?;
            let mut target = sha.clone();
            let mut mode = "ff";
            match scenario {
                "two_parent_ff" | "merge" => {
                    let side = world.candidate("side", &[("docs/side.md", "x\n")], &world.base)?;
                    world.git(&["switch", "-q", "lane"])?;
                    world.git(&["merge", "-q", "--no-ff", &side, "-m", "two parents"])?;
                    target = world.git(&["rev-parse", "HEAD"])?;
                    world.git(&["switch", "-q", "trunk"])?;
                    if scenario == "merge" {
                        mode = "merge";
                    } else {
                        sha.clone_from(&target);
                    }
                }
                "stacked" => {
                    target = world.candidate("stack", &[("src/gobby/x.py", "x\n")], &sha)?;
                }
                _ => {}
            }
            let task = world.task(&[&sha]).await?;
            if scenario == "closed" {
                world
                    .client
                    .execute(
                        "UPDATE tasks SET closed_at = now(), closed_reason = 'done'
                         WHERE id = $1::text::uuid",
                        &[&task.id],
                    )
                    .await?;
            }
            let landed = match scenario {
                "foreign_writer" => "foreign update".to_owned(),
                "missing_action_candidate" => action(&"f".repeat(40), "ff", "none", None),
                "stacked" => action(&target, "ff", "restart", Some(OTHER)),
                _ => action(&sha, mode, "none", Some(OTHER)),
            };
            world.landed_as(&landed, &target)?;
            damage(&world, scenario, &landed, &sha)?;

            let first = land_twice(&world, &task, &sha)
                .await
                .with_context(|| scenario.to_owned())?;
            assert_eq!(first["landed"], true, "{scenario}: {first}");
            assert_eq!(first["already_landed"], true, "{scenario}");
            let expected = match scenario {
                "ff" | "two_parent_ff" | "closed" => ["reflog", "ff", "none", OTHER],
                "merge" => ["reflog", "merge", "none", OTHER],
                // The entry names another candidate, so it proves neither the class nor lander.
                "stacked" => ["reflog", "ff", "none", "unknown"],
                _ => UNKNOWN,
            };
            assert_eq!(recovered(&first), expected, "{scenario}");
            let merge = (mode == "merge").then(|| json!(target));
            assert_eq!(first.get("merge_commit"), merge.as_ref(), "{scenario}");
            let facts = world.receipt(&task).await?.body["facts"].clone();
            let base = (expected != UNKNOWN).then(|| json!(world.base));
            assert_eq!(facts.get("integration_base"), base.as_ref(), "{scenario}");
            assert_eq!(facts["admission_basis"], "request_snapshot", "{scenario}");
        }
        Ok(())
    })
}

/// Breaks the branch's reflog the way `scenario` names.
fn damage(world: &World, scenario: &str, action: &str, sha: &str) -> Result<()> {
    let log = world.common().join("logs/refs/heads/trunk");
    let text = fs::read_to_string(&log)?;
    let replace_last = |field: usize, digit: &str| -> Result<()> {
        let (earlier, last) = text
            .trim_end()
            .rsplit_once('\n')
            .context("two reflog entries")?;
        let mut fields: Vec<&str> = last.splitn(3, ' ').collect();
        let id = digit.repeat(40);
        fields[field] = &id;
        Ok(fs::write(
            &log,
            format!("{earlier}\n{}\n", fields.join(" ")),
        )?)
    };
    match scenario {
        "expired" => fs::remove_file(&log)?,
        "unreadable" => {
            fs::remove_file(&log)?;
            fs::create_dir(&log)?;
        }
        "reftable" => {
            world.git(&["refs", "migrate", "--ref-format=reftable"])?;
            // A stale file log is no evidence once the refs are stored elsewhere.
            fs::create_dir_all(log.parent().context("parent")?)?;
            fs::write(&log, &text)?;
        }
        "malformed_line" => fs::write(&log, format!("{text}broken line\n"))?,
        "malformed_action" => fs::write(&log, text.replace(action, "gobby-land bad action"))?,
        "zero_old" => replace_last(0, "0")?,
        "missing_old" => replace_last(0, "f")?,
        "missing_new" => replace_last(1, "f")?,
        "rewound" => {
            // The named landing was undone, and the one that stands is foreign.
            let past = world.candidate("past", &[("docs/past.md", "x\n")], sha)?;
            world.landed_as(action, &past)?;
            world.git(&["reset", "-q", "--hard", sha])?;
            let text = fs::read_to_string(&log)?;
            fs::write(&log, text.replacen(action, "foreign update", 1))?;
        }
        _ => {}
    }
    Ok(())
}

#[test]
fn a_historical_sync_class_reads_as_restart() -> Result<()> {
    with_world(async |mut world| {
        for (class, expected) in [
            ("none", "none"),
            ("restart", "restart"),
            ("sync", "restart"),
        ] {
            world.fresh().await?;
            let old = world.candidate("old", &[("docs/old.md", "x\n")], &world.base)?;
            world.landed_as(&action(&old, "ff", "sync", None), &old)?;
            let sha = world.candidate("lane", &[("docs/lane.md", "x\n")], &old)?;
            world.landed_as(&action(&sha, "ff", class, Some(CREATOR)), &sha)?;
            let task = world.task(&[&sha]).await?;
            let answer = land_twice(&world, &task, &sha).await?;
            assert_eq!(recovered(&answer), ["reflog", "ff", expected, CREATOR]);
            assert_eq!(answer["landed_tip"], json!(sha));
        }
        Ok(())
    })
}

/// A racer's fast-forward to an ancestor is foreign, whatever landed on top of it.
#[test]
fn only_the_entry_that_moved_the_candidate_in_counts() -> Result<()> {
    with_world(async |world| {
        let ancestor = world.candidate("ancestor", &[("docs/a.md", "a\n")], &world.base)?;
        let sha = world.candidate("lane", &[("docs/b.md", "b\n")], &ancestor)?;
        world.shim.arm(&[(
            "merge",
            1,
            When::Before,
            format!(
                "{GIT} -C '{}' merge -q --ff-only {ancestor}",
                world.repo.display()
            ),
        )])?;
        let answer = world.land(&world.task(&[&sha]).await?, &sha).await?;
        assert_eq!(answer["landed"], true, "{answer}");
        world.shim.disarm()?;

        // Other tasks that link the same commits have no receipt of their own.
        let answer = world.land(&world.task(&[&sha]).await?, &sha).await?;
        assert_eq!(recovered(&answer), ["reflog", "ff", "none", LANDER]);
        let answer = world
            .land(&world.task(&[&ancestor]).await?, &ancestor)
            .await?;
        assert_eq!(recovered(&answer), UNKNOWN);
        assert_eq!(world.tip()?, sha);
        Ok(())
    })
}

/// A candidate inside a stack takes its own class, not the stack's.
#[test]
fn a_stacked_candidate_is_classified_by_its_own_paths() -> Result<()> {
    with_world(async |mut world| {
        for (path, class) in [
            ("docs/candidate.md", "none"),
            (".gobby/workflows/pipelines/lane.yml", "restart"),
            ("web/a.ts", "ui_build"),
        ] {
            for moved in [false, true] {
                world.fresh().await?;
                let sha = world.candidate("lane", &[(path, "x\n")], &world.base)?;
                let stack = world.candidate("stack", &[("src/gobby/s.py", "s\n")], &sha)?;
                if moved {
                    world.direct(&[("docs/moved.md", "moved\n")])?;
                }
                let landed = world.land(&world.task(&[&stack]).await?, &stack).await?;
                assert_eq!(landed["activation_class"], "restart", "{path}: {landed}");
                let task = world.task(&[&sha]).await?;
                let answer = land_twice(&world, &task, &sha).await?;
                let mode = if moved { "merge" } else { "ff" };
                assert_eq!(
                    recovered(&answer),
                    ["reflog", mode, class, "unknown"],
                    "{path}"
                );
                assert_eq!(answer.get("merge_commit"), landed.get("merge_commit"));
            }
        }

        world.fresh().await?;
        let sha = criss_cross(&world)?;
        let stack = world.candidate("stack", &[("src/gobby/s.py", "s\n")], &sha)?;
        let landed = world.land(&world.task(&[&stack]).await?, &stack).await?;
        assert_eq!(landed["mode"], "merge", "{landed}");
        let answer = world.land(&world.task(&[&sha]).await?, &sha).await?;
        assert_eq!(recovered(&answer), ["reflog", "merge", "none", "unknown"]);
        Ok(())
    })
}

/// The ref moved but the hub refused the receipt: later calls report it pending, then record it
/// once with the session that moved the ref.
#[test]
fn a_pending_receipt_keeps_its_original_lander() -> Result<()> {
    with_world(async |mut world| {
        for (moved, recoverer) in [
            (false, LANDER),
            (false, OTHER),
            (true, LANDER),
            (true, OTHER),
        ] {
            world.fresh().await?;
            world.messages.stored.lock().unwrap().clear();
            world.index.0.lock().unwrap().clear();
            let sha = world.candidate("lane", &[("docs/lane.md", "x\n")], &world.base)?;
            if moved {
                world.direct(&[("docs/moved.md", "moved\n")])?;
            }
            let task = world.task(&[&sha]).await?;
            world.receipts_fail(true).await?;
            let first = world.land(&task, &sha).await?;
            let tip = world.tip()?;
            let mode = if moved { "merge" } else { "ff" };
            assert_eq!(recovered(&first), ["recorded", mode, "none", LANDER]);
            assert_eq!(first["landed_tip"], json!(tip));
            assert_eq!(first["already_landed"], false);
            for caller in [LANDER, OTHER] {
                let pending = world.land_as(caller, &task, &sha).await?;
                assert_eq!(recovered(&pending), ["reflog", mode, "none", LANDER]);
                assert_eq!(pending["already_landed"], true);
                assert_eq!(pending["receipt_pending"], true);
            }
            assert_eq!(first["receipt_pending"], true);
            assert_eq!(first.get("receipt_id"), None);
            assert!(world.receipts(&task).await?.is_empty());
            assert!(world.messages.stored.lock().unwrap().is_empty());
            assert!(
                world.index.0.lock().unwrap().is_empty(),
                "a landing with no durable receipt cannot request index refresh"
            );
            world.receipts_fail(false).await?;

            let answer = world.land_as(recoverer, &task, &sha).await?;
            assert_eq!(recovered(&answer), ["reflog", mode, "none", LANDER]);
            assert_eq!(answer.get("receipt_pending"), None);
            let receipt = world.receipt(&task).await?;
            assert_eq!(receipt.author, recoverer);
            assert_eq!(receipt.body["facts"]["landed_by_session_id"], LANDER);
            let replay = world.land(&task, &sha).await?;
            assert_eq!(replay["receipt_id"], json!(receipt.id));
            assert_eq!(replay["landed_by_session_id"], LANDER);
            assert_eq!(world.tip()?, tip);
            let indexed = world.index.0.lock().unwrap();
            let [(_, _, commit, paths)] = indexed.as_slice() else {
                panic!("recovery should refresh once after committing the receipt: {indexed:?}");
            };
            assert_eq!(commit, &sha);
            assert_eq!(paths, &BTreeSet::from(["docs/lane.md".to_owned()]));
        }
        Ok(())
    })
}

/// The ref moved and the receipt's insert waits on a row another connection holds. Under a limit
/// the landing still answers, with its receipt pending, and a later call records it once with the
/// session that moved the ref.
#[test]
fn a_held_receipt_is_left_pending_at_the_limit() -> Result<()> {
    with_world(async |mut world| {
        world.fresh().await?;
        let sha = world.candidate("lane", &[("docs/lane.md", "x\n")], &world.base)?;
        let task = world.task(&[&sha]).await?;
        world
            .client
            .batch_execute(
                "CREATE TABLE held_receipt (id int PRIMARY KEY);
                 INSERT INTO held_receipt VALUES (1);
                 CREATE FUNCTION hold_receipt() RETURNS trigger LANGUAGE plpgsql AS
                    $$ BEGIN PERFORM 1 FROM held_receipt FOR UPDATE; RETURN NEW; END $$;
                 CREATE TRIGGER hold_receipt BEFORE INSERT ON task_comments
                    FOR EACH ROW WHEN (NEW.author_type = 'close_receipt')
                    EXECUTE FUNCTION hold_receipt();
                 BEGIN;
                 SELECT 1 FROM held_receipt FOR UPDATE;",
            )
            .await?;

        let landing = world
            .pool
            .capture_fence()
            .with_transaction_limit(Duration::from_secs(3))
            .scope(world.land(&task, &sha));
        let Ok(first) = tokio::time::timeout(Duration::from_secs(30), landing).await else {
            ensure!(
                world.tip()? == sha,
                "guard: the landing never moved the ref"
            );
            panic!("the landing waits on the held receipt without a limit");
        };
        let first = first?;
        assert_eq!(recovered(&first), ["recorded", "ff", "none", LANDER]);
        assert_eq!(first["landed_tip"], json!(sha));
        assert_eq!(first["already_landed"], false);
        assert_eq!(first["receipt_pending"], true);
        assert!(world.receipts(&task).await?.is_empty());
        world.client.batch_execute("ROLLBACK").await?;

        let answer = world.land_as(OTHER, &task, &sha).await?;
        assert_eq!(recovered(&answer), ["reflog", "ff", "none", LANDER]);
        assert_eq!(answer.get("receipt_pending"), None);
        let receipt = world.receipt(&task).await?;
        assert_eq!(receipt.author, OTHER);
        assert_eq!(receipt.body["facts"]["landed_by_session_id"], LANDER);
        let replay = world.land(&task, &sha).await?;
        assert_eq!(replay["receipt_id"], json!(receipt.id));
        assert_eq!(world.tip()?, sha);
        Ok(())
    })
}

/// Landings of the time when 0.5.0 took generated version commits: the recorded transform is
/// checked before it is believed.
#[test]
fn a_recorded_version_bump_is_verified() -> Result<()> {
    with_world(async |mut world| {
        for forged in [false, true] {
            world.fresh().await?;
            let release = |version: &str| {
                [
                    (
                        "Cargo.lock",
                        format!(
                            "version = 4\n\n[[package]]\nname = \"gobby-code\"\nversion = \
                             \"{version}\"\n"
                        ),
                    ),
                    (
                        "crates/gcode/Cargo.toml",
                        format!("[package]\nname = \"gobby-code\"\nversion = \"{version}\"\n"),
                    ),
                    (
                        "src/gobby/install/version_pins.py",
                        format!("MANAGED_BIN_VERSION_PINS = {{\"gcode\": \"{version}\"}}\n"),
                    ),
                ]
            };
            world.direct(&[
                ("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n"),
                ("crates/gcode/src/main.rs", "fn main() {}\n"),
            ])?;
            let files = release("1.2.3");
            let base =
                world.direct(&files.each_ref().map(|(path, text)| (*path, text.as_str())))?;
            world.git(&["branch", "-q", "-m", "trunk", "0.5.0"])?;
            world.git(&["branch", "-q", "trunk", &base])?;
            world.git(&["switch", "-q", "-c", "lane"])?;
            let sha = world.commit(
                "reviewed",
                &[("crates/gcode/src/main.rs", "fn main() { run(); }\n")],
            )?;
            for (path, text) in release(if forged { "9.9.9" } else { "1.2.4" }) {
                world.write(path, &text)?;
            }
            let trailer = format!("Gobby-Version-Base: {base}\nGobby-Version-Candidate: {sha}");
            world.git(&[
                "commit",
                "-q",
                "-am",
                "Bump managed version",
                "-m",
                &trailer,
            ])?;
            let bump = world.git(&["rev-parse", "HEAD"])?;
            world.git(&["switch", "-q", "0.5.0"])?;
            world.landed_as(&action(&sha, "ff", "cutover", Some(OTHER)), &bump)?;

            let task = world.task(&[&sha]).await?;
            let answer = world.land(&task, &sha).await?;
            assert_eq!(answer["landed"], true, "{answer}");
            assert_eq!(answer["landed_tip"], json!(bump));
            let facts = world.receipt(&task).await?.body["facts"].clone();
            assert_eq!(facts["version_bump_commit"], json!(bump));
            if forged {
                assert_eq!(recovered(&answer), UNKNOWN);
                assert_eq!(facts.get("reviewed_sha"), None);
                assert_eq!(facts.get("version_source_commit"), None);
            } else {
                assert_eq!(recovered(&answer), ["reflog", "ff", "cutover", OTHER]);
                assert_eq!(facts["reviewed_sha"], json!(sha));
                assert_eq!(facts["version_source_commit"], json!(sha));
                assert_eq!(facts["integration_base"], json!(base));
            }
        }
        Ok(())
    })
}

/// The task's tree is merged once its HEAD holds the candidate and the landed tip holds its HEAD.
#[test]
fn a_landing_marks_the_tasks_worktree() -> Result<()> {
    with_world(async |mut world| {
        for (scenario, stored, marked) in [
            ("ff", "active", true),
            ("stale_branch", "stale", true),
            ("head_lacks_candidate", "active", false),
            ("head_ahead", "active", false),
            ("missing_tree", "active", false),
            ("abandoned", "abandoned", false),
            ("deleting", "deleting", false),
            ("other_machine", "active", false),
        ] {
            world.fresh().await?;
            let sha = world.candidate("lane", &[("docs/lane.md", "x\n")], &world.base)?;
            let task = world.task(&[&sha]).await?;
            let tree = world.temp.0.join(format!("tree-{scenario}"));
            let path = tree.to_str().context("UTF-8")?;
            match scenario {
                "missing_tree" => {}
                "head_lacks_candidate" => {
                    world.git(&[
                        "worktree",
                        "add",
                        "-q",
                        "-b",
                        "elsewhere",
                        path,
                        &world.base,
                    ])?;
                }
                _ => {
                    world.git(&["worktree", "add", "-q", path, "lane"])?;
                }
            }
            if scenario == "head_ahead" {
                git(
                    &tree,
                    None,
                    &["commit", "-q", "--allow-empty", "-m", "later work"],
                )?;
            }
            let id = Uuid::new_v4().to_string();
            let machine = if scenario == "other_machine" {
                AWAY_MACHINE
            } else {
                MACHINE
            };
            let branch = if scenario == "stale_branch" {
                "renamed"
            } else {
                "lane"
            };
            let base = (scenario == "stale_branch").then_some(world.base.as_str());
            world
                .client
                .execute(
                    "INSERT INTO worktrees
                        (id, project_id, machine_id, task_id, branch_name, worktree_path,
                         base_branch, status, base_commit_sha)
                     VALUES ($1::text::uuid, $2::text::uuid, $3::text::uuid, $4::text::uuid, $5,
                             $6, 'trunk', $7, $8)",
                    &[
                        &id, &PROJECT, &machine, &task.id, &branch, &path, &stored, &base,
                    ],
                )
                .await?;
            world
                .client
                .execute(
                    "INSERT INTO task_artifacts
                        (task_id, worktree_id, worktree_path, base_commit_sha)
                     VALUES ($1::text::uuid, $2::text::uuid, $3, $4)",
                    &[&task.id, &id, &path, &world.base],
                )
                .await?;

            let answer = world.land(&task, &sha).await?;
            assert_eq!(answer["landed"], true, "{scenario}: {answer}");
            assert_eq!(answer["worktree_merged"], marked, "{scenario}");
            // A row being deleted, or on another machine, is not this landing's.
            let named = !matches!(scenario, "deleting" | "other_machine");
            let expected = named.then(|| json!(id));
            assert_eq!(answer.get("worktree_id"), expected.as_ref(), "{scenario}");
            let row = async || -> Result<(String, String, Option<String>, Option<bool>)> {
                let row = world
                    .client
                    .query_one(
                        "SELECT status, branch_name, merged_at::text, cleanup_after <= merged_at
                         FROM worktrees WHERE id = $1::text::uuid",
                        &[&id],
                    )
                    .await?;
                Ok((row.get(0), row.get(1), row.get(2), row.get(3)))
            };
            let after = row().await?;
            if !marked {
                assert_eq!(
                    after,
                    (stored.to_owned(), branch.to_owned(), None, None),
                    "{scenario}"
                );
                continue;
            }
            // The branch comes from Git, not the registry's stale label.
            assert_eq!((after.0.as_str(), after.1.as_str()), ("merged", "lane"));
            assert_eq!(after.3, Some(true), "{scenario}");
            let proof = world
                .client
                .query_one(
                    "SELECT cleanup_target_branch, base_commit_sha
                     FROM worktrees WHERE id = $1::text::uuid",
                    &[&id],
                )
                .await?;
            let cleanup_target: Option<String> = proof.get(0);
            assert_eq!(cleanup_target.as_deref(), Some("trunk"), "{scenario}");
            assert_eq!(proof.get::<_, Option<String>>(1), None, "{scenario}");
            let replay = world.land_as(OTHER, &task, &sha).await?;
            assert_eq!(replay["worktree_merged"], true, "{scenario}");
            ensure!(row().await? == after, "{scenario}: a replay marks nothing");
        }
        Ok(())
    })
}

#[test]
fn a_landing_marks_contained_member_worktrees_despite_one_update_failure() -> Result<()> {
    assert_eq!(land_with_members(CheckoutExpiryOwner::Native)?, 3);
    Ok(())
}

#[test]
fn landing_creates_no_expiry_while_python_owns_hourly_cleanup() -> Result<()> {
    assert_eq!(land_with_members(CheckoutExpiryOwner::Python)?, 0);
    Ok(())
}

fn land_with_members(owner: CheckoutExpiryOwner) -> Result<usize> {
    let mut marked = 0;
    with_expiry_owner(owner, async |mut world| {
        world.fresh().await?;
        let first = world.candidate("first", &[("docs/first.md", "first\n")], &world.base)?;
        let second = world.candidate("second", &[("docs/second.md", "second\n")], &first)?;
        let third = world.candidate("third", &[("docs/third.md", "third\n")], &second)?;
        let tip = world.candidate("train", &[("docs/train.md", "train\n")], &third)?;
        let outside = world.candidate("outside", &[("docs/outside.md", "no\n")], &world.base)?;
        let train_task = world.task(&[&tip]).await?;
        let other_project = Uuid::new_v4();
        world
            .client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'other-worktree-project')",
                &[&other_project],
            )
            .await?;
        world
            .client
            .batch_execute(
                "ALTER TABLE worktrees ADD CONSTRAINT fixture_refuses_mark
                 CHECK (branch_name <> 'update-fails' OR status <> 'merged')",
            )
            .await?;

        let project = Uuid::parse_str(PROJECT)?;
        let mut rows = Vec::new();
        for (index, (branch, head, base, project, machine, status, expected)) in [
            (
                "update-fails",
                &first,
                &world.base,
                project,
                MACHINE,
                "active",
                "active",
            ),
            (
                "missing-tree",
                &first,
                &world.base,
                project,
                MACHINE,
                "active",
                "active",
            ),
            (
                "unknown-base",
                &first,
                &world.base,
                project,
                MACHINE,
                "active",
                "active",
            ),
            (
                "first",
                &first,
                &world.base,
                project,
                MACHINE,
                "active",
                "merged",
            ),
            (
                "second", &second, &first, project, MACHINE, "stale", "merged",
            ),
            (
                "third", &third, &second, project, MACHINE, "active", "merged",
            ),
            (
                "fresh", &second, &second, project, MACHINE, "active", "active",
            ),
            (
                "unrelated-base",
                &first,
                &outside,
                project,
                MACHINE,
                "active",
                "active",
            ),
            (
                "outside",
                &outside,
                &world.base,
                project,
                MACHINE,
                "active",
                "active",
            ),
            (
                "other-project",
                &first,
                &world.base,
                other_project,
                MACHINE,
                "active",
                "active",
            ),
            (
                "other-machine",
                &first,
                &world.base,
                project,
                AWAY_MACHINE,
                "active",
                "active",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let tree = world.temp.0.join(branch);
            let path = tree.to_str().context("UTF-8")?;
            if matches!(branch, "first" | "second" | "third" | "outside") {
                world.git(&["worktree", "add", "-q", path, branch])?;
            } else if branch != "missing-tree" {
                world.git(&["worktree", "add", "-q", "-b", branch, path, head])?;
            }
            let id = Uuid::from_u128(index as u128 + 1);
            let task = if project == other_project {
                let task_id = Uuid::new_v4();
                world
                    .client
                    .execute(
                        "INSERT INTO tasks (id, project_id, title)
                         VALUES ($1, $2, 'Foreign project worktree')",
                        &[&task_id, &project],
                    )
                    .await?;
                task_id
            } else {
                Uuid::parse_str(&world.task(&[head]).await?.id)?
            };
            world
                .client
                .execute(
                    "INSERT INTO worktrees
                        (id, project_id, machine_id, task_id, branch_name, worktree_path,
                         base_branch, status)
                     VALUES ($1, $2, $3::text::uuid, $4, $5, $6, 'original-base', $7)",
                    &[&id, &project, &machine, &task, &branch, &path, &status],
                )
                .await?;
            let base = (branch != "unknown-base").then_some(base.as_str());
            world
                .client
                .execute(
                    "INSERT INTO task_artifacts
                        (task_id, worktree_id, worktree_path, base_commit_sha)
                     VALUES ($1, $2, $3, $4)",
                    &[&task, &id, &path, &base],
                )
                .await?;
            if branch == "second" {
                // A later landing must replace the cleanup target left by earlier work.
                world
                    .client
                    .execute(
                        "UPDATE worktrees SET cleanup_target_branch='old-landing' WHERE id=$1",
                        &[&id],
                    )
                    .await?;
            }
            let expected = if owner == CheckoutExpiryOwner::Native {
                expected
            } else {
                status
            };
            rows.push((id, branch, expected));
        }

        let answer = world.land(&train_task, &tip).await?;
        assert_eq!(answer["landed"], true, "{answer}");
        for (id, branch, expected) in rows {
            let row = world
                .client
                .query_one(
                    "SELECT status, merged_at IS NOT NULL, cleanup_after IS NOT NULL,
                            base_branch, cleanup_target_branch
                     FROM worktrees WHERE id = $1",
                    &[&id],
                )
                .await?;
            let status: String = row.get(0);
            let merged: bool = row.get(1);
            let due: bool = row.get(2);
            let base_branch: String = row.get(3);
            let cleanup_target: Option<String> = row.get(4);
            marked += usize::from(merged);
            assert_eq!(status, expected, "{branch}");
            assert_eq!(merged, expected == "merged", "{branch}");
            assert_eq!(due, expected == "merged", "{branch}");
            assert_eq!(base_branch, "original-base", "{branch}");
            assert_eq!(
                cleanup_target.as_deref(),
                if merged {
                    Some("trunk")
                } else if branch == "second" && owner == CheckoutExpiryOwner::Python {
                    Some("old-landing")
                } else {
                    None
                },
                "{branch}"
            );
        }
        Ok(())
    })?;
    Ok(marked)
}

#[test]
fn landing_checks_the_recorded_worktree_base_and_artifact_identity() -> Result<()> {
    with_expiry_owner(CheckoutExpiryOwner::Native, async |mut world| {
        world.fresh().await?;
        let base = world.candidate("creation-base", &[("docs/base.md", "base\n")], &world.base)?;
        let member = world.candidate("member", &[("docs/member.md", "member\n")], &base)?;
        let tip = world.candidate("train", &[("docs/train.md", "train\n")], &member)?;
        let train = world.task(&[&tip]).await?;
        world.git(&["branch", "-f", "creation-base", &member])?;

        let mut rows = Vec::new();
        for (name, stored_base, artifact_base, expected) in [
            ("registry-only", Some(base.as_str()), None, "merged"),
            (
                "equal-artifact",
                Some(base.as_str()),
                Some(base.as_str()),
                "merged",
            ),
            (
                "different-base",
                Some(base.as_str()),
                Some(world.base.as_str()),
                "active",
            ),
            ("artifact-only", None, Some(base.as_str()), "merged"),
            (
                "different-path",
                Some(base.as_str()),
                Some(base.as_str()),
                "active",
            ),
            (
                "different-id",
                Some(base.as_str()),
                Some(base.as_str()),
                "active",
            ),
            ("no-base", None, None, "active"),
            ("malformed-base", Some("creation-base"), None, "active"),
            ("abbreviated-base", Some(&base[..12]), None, "active"),
            (
                "missing-object",
                Some("1111111111111111111111111111111111111111"),
                None,
                "active",
            ),
        ] {
            let tree = world.temp.0.join(name);
            let path = tree.to_str().context("UTF-8 checkout path")?;
            world.git(&["worktree", "add", "-q", "-b", name, path, &member])?;
            let task = Uuid::parse_str(&world.task(&[&member]).await?.id)?;
            let id = Uuid::new_v4();
            world
                .client
                .execute(
                    "INSERT INTO worktrees
                        (id, project_id, machine_id, task_id, branch_name, worktree_path,
                         base_branch, status, base_commit_sha)
                     VALUES ($1, $2::text::uuid, $3::text::uuid, $4, $5, $6,
                             'creation-base', 'active', $7)",
                    &[&id, &PROJECT, &MACHINE, &task, &name, &path, &stored_base],
                )
                .await?;
            if let Some(artifact_base) = artifact_base {
                let artifact_id = if name == "different-id" {
                    Uuid::new_v4()
                } else {
                    id
                };
                let artifact_path = if name == "different-path" {
                    world.temp.0.join("different-artifact-path")
                } else {
                    tree
                };
                let artifact_path = artifact_path.to_str().context("UTF-8 artifact path")?;
                world
                    .client
                    .execute(
                        "INSERT INTO task_artifacts
                            (task_id, worktree_id, worktree_path, base_commit_sha)
                         VALUES ($1, $2, $3, $4)",
                        &[&task, &artifact_id, &artifact_path, &artifact_base],
                    )
                    .await?;
            }
            rows.push((id, name, expected, stored_base));
        }

        let answer = world.land(&train, &tip).await?;
        assert_eq!(answer["landed"], true, "{answer}");
        let mut actual = Vec::new();
        let mut expected = Vec::new();
        for (id, name, status, base) in rows {
            let row = world
                .client
                .query_one(
                    "SELECT status, cleanup_target_branch, base_commit_sha
                     FROM worktrees WHERE id=$1",
                    &[&id],
                )
                .await?;
            actual.push((
                name,
                row.get::<_, String>(0),
                row.get::<_, Option<String>>(1),
                row.get::<_, Option<String>>(2),
            ));
            let target = (status == "merged").then(|| "trunk".to_owned());
            expected.push((name, status.to_owned(), target, base.map(str::to_owned)));
        }
        assert_eq!(actual, expected);
        Ok(())
    })
}
