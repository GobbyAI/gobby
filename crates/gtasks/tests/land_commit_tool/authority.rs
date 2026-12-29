//! Who may land what: the caller's definition, the task scope it declares, the candidate's
//! immutable path scope, and changes between the first read and the admission.

use anyhow::{Context as _, Result};
use serde_json::{Value, json};

use super::*;

const LANDER_ROLE: &str = "fixture-lander";

#[test]
fn a_definition_grants_landing_within_its_task_scope() -> Result<()> {
    with_world(async |world| {
        let land = ["land_tasks"];
        // The wildcard holds every permission; the task scope and the machine still refuse.
        let any = ["*"];
        let cases: [(&[&str], Value, &str, bool); 12] = [
            (&[], json!({}), LANDER, false),
            (&["direct_integration_commit"], json!({}), LANDER, false),
            (&land, json!({"categories": ["docs"]}), LANDER, false),
            (&land, json!({"task_types": ["epic"]}), LANDER, false),
            (&land, json!({"own_claim_only": true}), OTHER, false),
            (&land, json!({"own_claim_only": true}), LANDER, true),
            (&land, json!({"task_types": ["task"]}), OTHER, true),
            (&land, json!({}), OTHER, true),
            (&any, json!({"categories": ["docs"]}), LANDER, false),
            (&any, json!({"own_claim_only": true}), OTHER, false),
            (&any, json!({}), AWAY, false),
            (&any, json!({}), LANDER, true),
        ];
        for (lane, (capabilities, scope, caller, allowed)) in cases.into_iter().enumerate() {
            let tip = world.tip()?;
            let path = format!("docs/{lane}.md");
            let sha = world.candidate(&format!("lane-{lane}"), &[(&path, "x\n")], &tip)?;
            let task = world.task(&[&sha]).await?;
            let role = if caller == LANDER {
                LANDER_ROLE
            } else {
                "fixture-other"
            };
            let case = format!("{capabilities:?} {scope} {caller}");
            world
                .define(role, definition(role, capabilities, &[], scope))
                .await?;
            let answer = world.land_as(caller, &task, &sha).await?;
            assert_eq!(answer["landed"], allowed, "{case}: {answer}");
            assert_eq!(
                world.tip()?,
                if allowed { sha.clone() } else { tip },
                "{case}"
            );
            if !allowed {
                let blockers = ["landing_authority_required"];
                let expected = refused(&sha, "none", &[], &blockers);
                assert_eq!(answer.to_string(), expected.to_string(), "{case}");
                assert!(world.receipts(&task).await?.is_empty(), "{case}");
            }
        }
        Ok(())
    })
}

#[test]
fn a_task_the_caller_cannot_reach_is_refused() -> Result<()> {
    with_world(async |world| {
        let sha = world.candidate("lane", &[("docs/lane.md", "x\n")], &world.base)?;
        let task = world.task(&[&sha]).await?;
        for (caller, reference, error) in [
            (
                LANDER,
                "#9999".to_owned(),
                "Task #9999 not found in project",
            ),
            // Another project's session has no part in this task.
            (STRANGER, task.id.clone(), "task_not_found"),
        ] {
            let args = json!({"task_id": reference, "commit_sha": sha});
            let answer = call(&world.registry, session(caller), args).await?;
            assert_eq!(answer["landed"], false, "{answer}");
            assert_eq!(answer["error"], error);
        }
        assert_eq!(world.tip()?, world.base);

        // The STRANGER's own child works on the task, so the call is admitted.
        world
            .client
            .execute(
                "UPDATE sessions SET parent_session_id = $1::text::uuid WHERE id = $2::text::uuid",
                &[&STRANGER, &LANDER],
            )
            .await?;
        let args = json!({"task_id": task.id, "commit_sha": sha});
        let answer = call(&world.registry, session(STRANGER), args).await?;
        assert_eq!(answer["landed"], true, "{answer}");
        assert_eq!(answer["landed_by_session_id"], STRANGER);
        Ok(())
    })
}

#[test]
fn a_project_without_a_local_checkout_is_refused() -> Result<()> {
    with_world(async |world| {
        let sha = world.candidate("lane", &[("docs/lane.md", "x\n")], &world.base)?;
        let task = world.task(&[&sha]).await?;
        world
            .client
            .execute("DELETE FROM project_checkouts", &[])
            .await?;
        let answer = world.land(&task, &sha).await?;
        assert_eq!(
            answer.to_string(),
            json!({
                "success": false,
                "error": format!("no checkout for machine {MACHINE} project {PROJECT}"),
                "error_type": "checkout_unresolved",
            })
            .to_string()
        );
        assert_eq!(world.tip()?, world.base);
        Ok(())
    })
}

/// The grant a `task_land` rule reads: the capability, and paths that cover the candidate.
#[test]
fn the_path_grant_covers_every_candidate_path() -> Result<()> {
    with_world(async |world| {
        world.judge(Judge::PathGrant);
        let cases: [(&[&str], &[&str], bool); 10] = [
            (&DIRECT, &["**"], true),
            (&DIRECT, &["src/**", "docs/*.md"], true),
            (&DIRECT, &["src/**"], false),
            (&DIRECT, &["docs/**"], false),
            (&DIRECT, &["src/*", "docs/*"], false),
            (&DIRECT, &[], false),
            (&["land_tasks"], &["**"], false),
            // The wildcard holds the capability; the paths still have to be granted.
            (&["land_tasks", "*"], &["src/**"], false),
            (&["land_tasks", "*"], &["**"], true),
            (&["*"], &["**"], true),
        ];
        for (lane, (capabilities, paths, allowed)) in cases.into_iter().enumerate() {
            let tip = world.tip()?;
            let text = format!("{lane}\n");
            let files = [("src/deep/owned.py", text.as_str()), ("docs/a.md", &text)];
            let sha = world.candidate(&format!("lane-{lane}"), &files, &tip)?;
            let task = world.task(&[&sha]).await?;
            world
                .define(
                    LANDER_ROLE,
                    definition(LANDER_ROLE, capabilities, paths, json!({})),
                )
                .await?;
            let answer = world.land(&task, &sha).await?;
            assert_eq!(answer["landed"], allowed, "{paths:?}: {answer}");
            if !allowed {
                assert_eq!(answer["blockers"], json!([PATH_GRANT]), "{paths:?}");
                assert_eq!(world.tip()?, tip, "{paths:?}");
            }
        }
        Ok(())
    })
}

/// Grants only these integration paths, and asks for them.
async fn grant(world: &World, paths: &[&str]) -> Result<()> {
    world.judge(Judge::PathGrant);
    let definition = definition(LANDER_ROLE, &DIRECT, paths, json!({}));
    world.define(LANDER_ROLE, definition).await
}

/// On a replay the candidate adds nothing to the tip, so its original paths are judged again.
#[test]
fn a_replay_is_judged_on_the_original_paths() -> Result<()> {
    with_world(async |world| {
        let sha = world.candidate("lane", &[("src/owned.py", "x\n")], &world.base)?;
        // The tip's own disjoint change is outside the grant and not the candidate's.
        world.direct(&[("docs/upstream.md", "x\n")])?;
        let task = world.task(&[&sha]).await?;
        grant(&world, &["src/**"]).await?;
        for already in [false, true] {
            let answer = world.land(&task, &sha).await?;
            assert_eq!(answer["already_landed"], already, "{answer}");
        }
        let receipt = world.receipt(&task).await?;
        let blockers = json!({
            "landed": false,
            "error": PATH_GRANT,
            "blockers": [PATH_GRANT],
            "commit_sha": sha,
        });
        for paths in [&["docs/**"][..], &[]] {
            grant(&world, paths).await?;
            let answer = world.land(&task, &sha).await?;
            assert_eq!(answer.to_string(), blockers.to_string(), "{paths:?}");
        }
        assert_eq!(world.receipt(&task).await?.id, receipt.id);

        // Without its receipt the paths come from the commit, and the base from the reflog.
        world
            .client
            .execute(
                "DELETE FROM task_comments WHERE task_id = $1::text::uuid",
                &[&task.id],
            )
            .await?;
        grant(&world, &["src/**"]).await?;
        let answer = world.land(&task, &sha).await?;
        assert_eq!(answer["provenance"], "reflog", "{answer}");
        let facts = world.receipt(&task).await?.body["facts"].clone();
        assert_eq!(
            facts["integration_base"],
            json!(world.git(&["rev-parse", "trunk^1"])?)
        );
        Ok(())
    })
}

/// A commit that reached the tip outside the daemon has the paths of its first-parent change.
#[test]
fn an_external_commit_has_its_first_parent_scope() -> Result<()> {
    with_world(async |mut world| {
        for (scenario, granted, denied) in [
            ("commit", "src/**", "docs/**"),
            ("root", "README.md", "src/**"),
            ("merge", "src/**", "docs/**"),
        ] {
            for (paths, allowed) in [(denied, false), (granted, true)] {
                world.fresh().await?;
                let mut sha = world.base.clone();
                if scenario != "root" {
                    sha = world.candidate("lane", &[("src/owned.py", "x\n")], &world.base)?;
                }
                if scenario == "merge" {
                    world.direct(&[("docs/upstream.md", "x\n")])?;
                    world.git(&["merge", "-q", "--no-ff", &sha, "-m", "external merge"])?;
                    sha = world.tip()?;
                } else {
                    world.git(&["merge", "-q", "--ff-only", &sha])?;
                }
                grant(&world, &[paths]).await?;
                let task = world.task(&[&sha]).await?;
                let answer = world.land(&task, &sha).await?;
                assert_eq!(answer["landed"], allowed, "{scenario} {paths}: {answer}");
                assert_eq!(world.receipts(&task).await?.len(), usize::from(allowed));
            }
        }
        Ok(())
    })
}

/// Every linked commit's paths count, so an earlier commit cannot ride along unjudged.
#[test]
fn the_scope_covers_every_linked_commit() -> Result<()> {
    with_world(async |world| {
        let first = world.candidate("first", &[("src/auth.py", "x\n")], &world.base)?;
        let last = world.candidate("last", &[("docs/readme.md", "x\n")], &first)?;
        world.git(&["merge", "-q", "--ff-only", &last])?;
        let task = world.task(&[&first, &last]).await?;
        grant(&world, &["docs/**"]).await?;
        let answer = world.land(&task, &last).await?;
        assert_eq!(answer["blockers"], json!([PATH_GRANT]), "{answer}");
        assert!(world.receipts(&task).await?.is_empty());

        // A link Git cannot resolve leaves the scope unknown, which grants nothing it names.
        world.judge(Judge::Block("inspect"));
        world.policy.snapshots.lock().unwrap().clear();
        world.link(&task, &[&last, &"e".repeat(40)]).await?;
        world.land(&task, &last).await?;
        let snapshots = world.policy.snapshots.lock().unwrap();
        let facts = &snapshots.first().context("an evaluation")?.facts;
        assert_eq!(facts.get("candidate_paths_available"), Some(&json!(false)));
        assert_eq!(facts.get("candidate_paths"), Some(&json!([])));
        Ok(())
    })
}

/// Links are resolved by Git, so a stored short id counts and any other commit does not.
#[test]
fn a_candidate_must_be_linked() -> Result<()> {
    with_world(async |world| {
        let sha = world.candidate("lane", &[("docs/lane.md", "x\n")], &world.base)?;
        let task = world.task(&[]).await?;
        for links in [&[][..], &[world.base.as_str()]] {
            world.link(&task, links).await?;
            let answer = world.land(&task, &sha).await?;
            let expected = refused(&sha, "none", &[], &["candidate_not_linked"]);
            assert_eq!(answer.to_string(), expected.to_string(), "{links:?}");
            assert_eq!(world.tip()?, world.base);
        }
        world.link(&task, &[&world.base, &sha[..9]]).await?;
        let answer = world.land(&task, &sha).await?;
        assert_eq!(answer["landed_tip"], json!(sha), "{answer}");
        Ok(())
    })
}

/// The task read for the path scope must be the task admitted.
#[test]
fn a_task_that_changes_before_admission_is_refused() -> Result<()> {
    with_world(async |world| {
        let earlier = world.candidate("earlier", &[("src/auth.py", "x\n")], &world.base)?;
        let sha = world.candidate("lane", &[("docs/lane.md", "x\n")], &earlier)?;
        let task = world.task(&[&sha]).await?;
        let first_read = ("merge-base", 1);
        let changed = json!({"landed": false, "error": "task_changed"});

        let answer = world
            .land_during(&task, &sha, first_read, async |world| {
                world.link(&task, &[]).await
            })
            .await?;
        assert_eq!(answer.to_string(), changed.to_string(), "unlinked");

        world.link(&task, &[&sha]).await?;
        let answer = world
            .land_during(&task, &sha, first_read, async |world| {
                world.link(&task, &[&earlier, &sha]).await
            })
            .await?;
        assert_eq!(answer.to_string(), changed.to_string(), "relinked");

        let answer = world
            .land_during(&task, &sha, first_read, async |world| {
                world
                    .client
                    .execute(
                        "UPDATE tasks SET claimed_by_session_id = $2::text::uuid,
                                updated_at = clock_timestamp()
                         WHERE id = $1::text::uuid",
                        &[&task.id, &OTHER],
                    )
                    .await?;
                Ok(())
            })
            .await?;
        assert_eq!(answer.to_string(), changed.to_string(), "claimed");
        assert_eq!(world.tip()?, world.base);
        assert!(world.receipts(&task).await?.is_empty());
        assert!(world.policy.snapshots.lock().unwrap().is_empty());

        // The refusal gave the landing lock back.
        assert_eq!(world.land(&task, &sha).await?["landed"], true);
        Ok(())
    })
}

/// The path grant comes from the definition the admission captured, not an earlier read.
#[test]
fn the_grant_comes_from_the_admitted_definition() -> Result<()> {
    with_world(async |world| {
        let sha = world.candidate("lane", &[("chapter.txt", "x\n")], &world.base)?;
        let task = world.task(&[&sha]).await?;
        grant(&world, &["**"]).await?;
        let answer = world
            .land_during(&task, &sha, ("merge-base", 1), async |world| {
                grant(world, &["docs/**"]).await
            })
            .await?;
        assert_eq!(answer["blockers"], json!([PATH_GRANT]), "{answer}");
        assert_eq!(world.tip()?, world.base);

        // After admission a change governs the next request, not this one.
        grant(&world, &["**"]).await?;
        let answer = world
            .land_during(&task, &sha, ("merge-tree", 1), async |world| {
                grant(world, &["docs/**"]).await
            })
            .await?;
        assert_eq!(answer["landed"], true, "{answer}");
        let evaluated = world.policy.snapshots.lock().unwrap().len();
        let facts = world.receipt(&task).await?.body["facts"].clone();
        assert_eq!(
            facts["admission_snapshot_revision"],
            json!(format!("snapshot-{evaluated}"))
        );
        let answer = world.land(&task, &sha).await?;
        assert_eq!(answer["blockers"], json!([PATH_GRANT]), "{answer}");
        Ok(())
    })
}
