//! Link and unlink admission (hub-backed; skipped without `DATABASE_URL`).

use std::path::Path;

use anyhow::Result;
use gobby_core::mcp::ToolCaller;
use serde_json::json;

use super::super::tests::{
    CALLER, CheckoutRepo, ENDED, Fixture, MACHINE, OWNER, claim, linked, operator_kinds, refusal,
    session_caller, with_fixture,
};
use super::super::{
    Actor, CALLER_REQUIRED, COMMIT_PATHS, ClaimActor, INVALID_TASK, REPO_PATH, SCOPE_MISMATCH,
    SESSION_REQUIRED, TASK_CLAIM_CONFLICT, auto_link, auto_link_commit_available,
};
use super::*;
use crate::commits::AutoLinkRequest;
use crate::commits::test_support::{CHILD, FOREIGN, PROJECT, ROOT};

fn request<'a>(
    action: CommitAction,
    task_ref: &'a str,
    project_path: Option<&'a Path>,
) -> TaskCommitRequest<'a> {
    TaskCommitRequest {
        action,
        task_ref,
        project_path,
        current_machine: MACHINE,
    }
}

#[test]
fn the_claim_holder_links_and_unlinks_in_its_checkout() -> Result<()> {
    with_fixture(async |fx| {
        claim(&fx.client, ROOT, CALLER).await?;
        let ctx = fx.tool(Some(session_caller(CALLER, PROJECT)), CALLER);
        for action in [CommitAction::Link, CommitAction::Unlink] {
            let admitted =
                authorize_task_commit(&fx.client, &ctx, &request(action, "#1", None)).await?;
            assert_eq!(admitted.task_id, ROOT);
            assert_eq!(admitted.display_ref, "#1");
            assert_eq!(std::fs::canonicalize(&admitted.checkout)?, fx.checkout);
            assert_eq!(
                admitted.claim_actor,
                ClaimActor::Caller(Some(CALLER.to_owned()))
            );
            assert_eq!(admitted.session.as_deref(), Some(CALLER));
        }
        Ok(())
    })
}

#[test]
fn provenance_precedes_the_task_reference() -> Result<()> {
    with_fixture(async |fx| {
        let launched = fx.operator(
            ToolCaller::DaemonOwned {
                launcher: gobby_core::mcp::LauncherScope::unbound(),
            },
            PROJECT,
        );
        for action in [CommitAction::Link, CommitAction::Unlink] {
            // Daemon-owned work is no caller of these tools.
            let (code, message) = refusal(
                authorize_task_commit(&fx.client, &launched, &request(action, "#999", None)).await,
            );
            assert_eq!(code, CALLER_REQUIRED);
            assert_eq!(
                message,
                format!("{} needs a verified caller.", action.name())
            );
            // No verified caller has no provenance to check, so its task reference is read.
            let anonymous = fx.tool(None, CALLER);
            let (code, _) = refusal(
                authorize_task_commit(&fx.client, &anonymous, &request(action, "#999", None)).await,
            );
            assert_eq!(code, INVALID_TASK);
            // A verified session must be the session the call was dispatched for.
            let redirected = fx.tool(Some(session_caller(CALLER, PROJECT)), OWNER);
            let (code, message) = refusal(
                authorize_task_commit(&fx.client, &redirected, &request(action, "#999", None))
                    .await,
            );
            assert_eq!(code, SCOPE_MISMATCH);
            assert_eq!(
                message,
                format!("Dispatched session {OWNER} is not verified session {CALLER}.")
            );
        }
        Ok(())
    })
}

#[test]
fn the_task_and_its_checkout_are_checked_in_python_order() -> Result<()> {
    with_fixture(async |fx| {
        let ctx = fx.tool(Some(session_caller(CALLER, PROJECT)), CALLER);
        let (code, message) = refusal(
            authorize_task_commit(&fx.client, &ctx, &request(CommitAction::Link, "#999", None))
                .await,
        );
        assert_eq!(code, INVALID_TASK);
        assert!(message.starts_with("Invalid task_id: "), "{message}");
        // A task UUID resolves in any project; the task's own project selects the checkout.
        fx.register_foreign_checkout().await?;
        let admitted = authorize_task_commit(
            &fx.client,
            &ctx,
            &request(CommitAction::Link, FOREIGN, None),
        )
        .await?;
        assert_eq!(admitted.task_id, FOREIGN);
        assert_eq!(std::fs::canonicalize(&admitted.checkout)?, fx.outside);
        // The checkout is validated before unlink's session check and the claim check.
        claim(&fx.client, ROOT, OWNER).await?;
        let [kind, _] = operator_kinds();
        let operator = fx.operator(kind, PROJECT);
        let (code, message) = refusal(
            authorize_task_commit(
                &fx.client,
                &operator,
                &request(CommitAction::Unlink, "#1", Some(&fx.outside)),
            )
            .await,
        );
        assert_eq!(code, REPO_PATH);
        assert_eq!(
            message,
            "project_path is outside the task project repo and registered task/ancestor \
             worktree or clone paths"
        );
        Ok(())
    })
}

#[test]
fn unlink_needs_a_session_before_claim_authority() -> Result<()> {
    with_fixture(async |fx| {
        let [kind, _] = operator_kinds();
        let operator = fx.operator(kind, PROJECT);
        // Unclaimed: a call without a session links, and the claim is rechecked at the write, so
        // it never carries the Operator's standing there.
        let anonymous = fx.tool(None, CALLER);
        for ctx in [&operator, &anonymous] {
            let admitted =
                authorize_task_commit(&fx.client, ctx, &request(CommitAction::Link, "#1", None))
                    .await?;
            assert_eq!(admitted.claim_actor, ClaimActor::Caller(None));
            assert_eq!(admitted.session, None);
        }
        // Its unlink is refused for want of a session.
        let (code, message) = refusal(
            authorize_task_commit(
                &fx.client,
                &operator,
                &request(CommitAction::Unlink, "#1", None),
            )
            .await,
        );
        assert_eq!(code, SESSION_REQUIRED);
        assert_eq!(message, UNLINK_SESSION);
        // Claimed by another session: still the session refusal, never the claim one.
        claim(&fx.client, ROOT, OWNER).await?;
        let (code, message) = refusal(
            authorize_task_commit(
                &fx.client,
                &operator,
                &request(CommitAction::Unlink, "#1", None),
            )
            .await,
        );
        assert_eq!(code, SESSION_REQUIRED);
        assert_eq!(message, UNLINK_SESSION);
        Ok(())
    })
}

#[test]
fn a_foreign_claim_refuses_under_the_tool_name() -> Result<()> {
    with_fixture(async |fx| {
        claim(&fx.client, ROOT, OWNER).await?;
        let ctx = fx.tool(Some(session_caller(CALLER, PROJECT)), CALLER);
        for action in [CommitAction::Link, CommitAction::Unlink] {
            let (code, message) = refusal(
                authorize_task_commit(&fx.client, &ctx, &request(action, "#1", None)).await,
            );
            assert_eq!(code, TASK_CLAIM_CONFLICT);
            assert_eq!(
                message,
                format!(
                    "Cannot {}: task #1 is claimed by session '{OWNER}'.",
                    action.name()
                )
            );
        }
        Ok(())
    })
}

// --- commit admission: SHA, path ownership and integration status -----------------------

const LANDED_DATE: &str = "2026-01-01T00:00:00Z";
const FEATURE_DATE: &str = "2026-01-03T00:00:00Z";
/// `FEATURE_DATE` as a Unix timestamp.
const FEATURE_EPOCH: f64 = 1_767_398_400.0;

/// The fixture checkout as a repository: a root commit landed on the integration branch
/// `trunk`, and an unlanded `feature` commit that edits `src/shared.rs` and deletes
/// `src/gone.rs`. `trunk` stays checked out.
struct Commits {
    repo: CheckoutRepo,
    landed: String,
    feature: String,
}

fn commits(fx: &Fixture) -> Result<Commits> {
    let repo = CheckoutRepo::init(&fx.checkout)?;
    std::fs::create_dir_all(fx.checkout.join("src"))?;
    std::fs::write(fx.checkout.join("src/shared.rs"), "one\n")?;
    std::fs::write(fx.checkout.join("src/gone.rs"), "gone\n")?;
    repo.git(&["add", "-A"], None)?;
    let landed = repo.commit("landed", LANDED_DATE)?;
    repo.git(&["checkout", "-q", "-b", "feature"], None)?;
    std::fs::write(fx.checkout.join("src/shared.rs"), "two\n")?;
    repo.git(&["rm", "-q", "src/gone.rs"], None)?;
    repo.git(&["add", "-A"], None)?;
    let feature = repo.commit("feature", FEATURE_DATE)?;
    repo.git(&["checkout", "-q", "trunk"], None)?;
    Ok(Commits {
        repo,
        landed,
        feature,
    })
}

/// An admitted call on `ROOT` in the fixture checkout.
fn admitted(fx: &Fixture) -> AuthorizedTaskCommit {
    AuthorizedTaskCommit {
        task_id: ROOT.to_owned(),
        display_ref: "#1".to_owned(),
        checkout: fx.checkout.clone(),
        claim_actor: ClaimActor::Caller(Some(CALLER.to_owned())),
        session: Some(CALLER.to_owned()),
    }
}

async fn link(
    fx: &Fixture,
    repo: &CheckoutRepo,
    sha: &str,
    candidate: bool,
) -> Result<AdmittedLink, CommitError> {
    let task = admitted(fx);
    let git = repo.backend();
    fx.pool
        .transaction(None, async |tx| {
            admit_link_commit(tx, &task, MACHINE, sha, candidate, &git).await
        })
        .await
}

async fn unlink(
    fx: &Fixture,
    repo: &CheckoutRepo,
    sha: &str,
    reason: &str,
) -> Result<AdmittedUnlink, CommitError> {
    let task = admitted(fx);
    let git = repo.backend();
    fx.pool
        .transaction(None, async |tx| {
            admit_unlink_commit(tx, &task, MACHINE, sha, reason, &git).await
        })
        .await
}

/// `ROOT`'s claim holder also holds `CHILD`, with live edits begun at `starts`.
async fn owner_holds_child(fx: &Fixture, starts: serde_json::Value) -> Result<()> {
    let checkout = fx.checkout.to_str().expect("utf-8 temp path");
    seed_owner_variables(
        fx,
        &json!({
            "claimed_tasks": {ROOT: "#1", CHILD: "#2"},
            "task_live_edit_starts": {CHILD: {checkout: starts}},
        }),
    )
    .await
}

#[test]
fn link_and_unlink_take_the_canonical_short_sha() -> Result<()> {
    with_fixture(async |fx| {
        let Commits {
            repo,
            landed,
            feature,
        } = commits(&fx)?;
        let full = repo.git(&["rev-parse", feature.as_str()], None)?;
        // A full SHA, a longer prefix and a ref all name the commit by Git's short SHA.
        for given in [full.as_str(), &full[..10], "feature"] {
            assert_eq!(
                link(&fx, &repo, given, false).await?,
                AdmittedLink {
                    sha: feature.clone(),
                    declared_candidate: false,
                }
            );
            assert_eq!(unlink(&fx, &repo, given, "split").await?.sha, feature);
        }
        // A root commit's net change is against the empty tree.
        assert_eq!(link(&fx, &repo, &landed, false).await?.sha, landed);
        let tree = repo.git(&["rev-parse", "trunk^{tree}"], None)?;
        for given in ["abc", "0123456789abcdef", tree.as_str()] {
            let expected = format!("Invalid or unresolved commit SHA: {given}");
            let (code, message) = refusal(link(&fx, &repo, given, false).await);
            assert_eq!((code, message.as_str()), (COMMIT_SHA, expected.as_str()));
            // The SHA is refused before the reason.
            let (code, message) = refusal(unlink(&fx, &repo, given, " ").await);
            assert_eq!((code, message.as_str()), (COMMIT_SHA, expected.as_str()));
        }
        Ok(())
    })
}

/// The refusal of a link whose `path` is live-attributed to `CHILD`.
fn refused_for(path: &str) -> String {
    format!(
        "Cannot link or close this commit; split changes by task. Paths {path} are \
         live-attributed to #2; select #2 with claim_task or finish that task before \
         editing them."
    )
}

fn refused_in_bound_worktree(path: &str, owner_worktree: Option<&Path>) -> (&'static str, String) {
    let guidance = match owner_worktree {
        Some(root) => format!("; edit them in #2's worktree at {}.", root.display()),
        None => ", which has no registered worktree; finish #2 before editing them.".into(),
    };
    let message = format!(
        "Cannot link or close this commit; split changes by task. Paths {path} are \
         live-attributed to #2{guidance}"
    );
    (COMMIT_PATHS, message)
}

#[test]
fn link_refuses_paths_another_held_task_is_editing() -> Result<()> {
    with_fixture(async |fx| {
        let Commits { repo, feature, .. } = commits(&fx)?;
        owner_holds_child(&fx, json!({"src/shared.rs": 100.0})).await?;
        // Unclaimed: no claim holder's edits to contend with.
        link(&fx, &repo, &feature, false).await?;
        claim(&fx.client, ROOT, OWNER).await?;
        let (code, message) = refusal(link(&fx, &repo, &feature, false).await);
        assert_eq!(code, COMMIT_PATHS);
        assert_eq!(message, refused_for("src/shared.rs"));
        // A deletion is one of the commit's paths.
        owner_holds_child(&fx, json!({"src/gone.rs": 100.0})).await?;
        let (code, message) = refusal(link(&fx, &repo, &feature, false).await);
        assert_eq!(code, COMMIT_PATHS);
        assert_eq!(message, refused_for("src/gone.rs"));
        fx.client
            .execute(
                "INSERT INTO worktrees (id, project_id, machine_id, task_id, worktree_path)
                 VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3::text::uuid, $4)",
                &[&PROJECT, &MACHINE, &ROOT, &fx.checkout.to_str()],
            )
            .await?;
        assert_eq!(
            refusal(link(&fx, &repo, &feature, false).await),
            refused_in_bound_worktree("src/gone.rs", None)
        );
        // An edit begun a full second after the commit cannot have contaminated it.
        owner_holds_child(&fx, json!({"src/shared.rs": FEATURE_EPOCH + 1.0})).await?;
        link(&fx, &repo, &feature, false).await?;
        Ok(())
    })
}

const SHARED_PATH: &str = "src/shared.rs";
const ROOT_EDIT: f64 = FEATURE_EPOCH - 80.0;
const STALE_CHILD_EDIT: f64 = FEATURE_EPOCH - 60.0;
const CHILD_EDIT: f64 = FEATURE_EPOCH - 5.0;

async fn seed_later_claim(fx: &Fixture, repo: &CheckoutRepo) -> Result<serde_json::Value> {
    let checkout = fx.checkout.to_str().expect("utf-8 temp path");
    let later_checkout = fx.outside.to_str().expect("utf-8 temp path");
    repo.git(
        &["worktree", "add", "--detach", later_checkout, "trunk"],
        None,
    )?;
    for (task, root, created_at) in [
        (ROOT, checkout, FEATURE_EPOCH - 180.0),
        (CHILD, later_checkout, FEATURE_EPOCH - 20.0),
    ] {
        claim(&fx.client, task, OWNER).await?;
        fx.client
            .execute(
                "UPDATE tasks SET created_at = to_timestamp($2) WHERE id = $1::text::uuid",
                &[&task, &created_at],
            )
            .await?;
        fx.client
            .execute(
                "WITH workspace AS (
                    INSERT INTO worktrees (id, project_id, machine_id, task_id, worktree_path)
                    VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3::text::uuid, $4)
                    RETURNING id, task_id, worktree_path
                 )
                 INSERT INTO task_artifacts (task_id, worktree_id, worktree_path)
                 SELECT task_id, id, worktree_path FROM workspace",
                &[&PROJECT, &MACHINE, &task, &root],
            )
            .await?;
    }
    Ok(json!({
        "claimed_tasks": {ROOT: "#1", CHILD: "#2"},
        "active_task_id": CHILD,
        "task_selection_history": [
            {"task_id": ROOT, "epoch": "2026-01-02T23:58:00.000000"},
            {"task_id": CHILD, "epoch": "2026-01-02T23:59:50.000000"},
        ],
        "task_live_edit_starts": {CHILD: {checkout: {SHARED_PATH: STALE_CHILD_EDIT}}},
        "task_edited_file_checkouts": {CHILD: {checkout: [SHARED_PATH]}},
        "task_edited_file_checkouts_history": {
            ROOT: {checkout: [SHARED_PATH]}, CHILD: {checkout: [SHARED_PATH]},
        },
        "task_edited_checkout_times": {
            ROOT: {checkout: {SHARED_PATH: ROOT_EDIT}},
            CHILD: {checkout: {SHARED_PATH: STALE_CHILD_EDIT}},
        },
    }))
}

async fn seed_owner_variables(fx: &Fixture, variables: &serde_json::Value) -> Result<()> {
    fx.client
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, $2)
             ON CONFLICT (session_id) DO UPDATE SET variables = EXCLUDED.variables",
            &[&OWNER, variables],
        )
        .await?;
    Ok(())
}

#[test]
fn link_admits_the_earlier_tasks_edit_after_a_later_claim_in_another_checkout() -> Result<()> {
    with_fixture(async |fx| {
        let Commits { repo, feature, .. } = commits(&fx)?;
        let variables = seed_later_claim(&fx, &repo).await?;
        seed_owner_variables(&fx, &variables).await?;
        let result = link(&fx, &repo, &feature, true).await;
        #[cfg(unix)]
        assert_eq!(
            result.expect("the earlier task can link its own checkout's edit"),
            AdmittedLink {
                sha: feature,
                declared_candidate: true,
            }
        );
        #[cfg(not(unix))]
        assert_eq!(
            refusal(result),
            refused_in_bound_worktree(SHARED_PATH, Some(&fx.outside))
        );
        Ok(())
    })
}

#[test]
fn link_still_refuses_a_genuine_edit_by_the_later_task() -> Result<()> {
    with_fixture(async |fx| {
        let Commits { repo, feature, .. } = commits(&fx)?;
        let mut variables = seed_later_claim(&fx, &repo).await?;
        let checkout = fx.checkout.to_str().expect("utf-8 temp path");
        variables["task_edited_checkout_times"][CHILD][checkout][SHARED_PATH] = json!(CHILD_EDIT);
        // The live start can be stale even though the latest edit was genuinely made under CHILD.
        seed_owner_variables(&fx, &variables).await?;
        assert_eq!(
            refusal(link(&fx, &repo, &feature, true).await),
            refused_in_bound_worktree(SHARED_PATH, Some(&fx.outside))
        );

        variables["task_live_edit_starts"][CHILD][checkout][SHARED_PATH] = json!(CHILD_EDIT);
        seed_owner_variables(&fx, &variables).await?;
        assert_eq!(
            refusal(link(&fx, &repo, &feature, true).await),
            refused_in_bound_worktree(SHARED_PATH, Some(&fx.outside))
        );
        Ok(())
    })
}

#[test]
fn link_refuses_without_unambiguous_earlier_task_provenance() -> Result<()> {
    with_fixture(async |fx| {
        let Commits { repo, feature, .. } = commits(&fx)?;
        let original = seed_later_claim(&fx, &repo).await?;
        let checkout = fx.checkout.to_str().expect("utf-8 temp path");
        for (case, key, value) in [
            (
                "ordinary pre-claim adoption without the earlier task's exact pair",
                "task_edited_file_checkouts_history",
                json!({ROOT: {checkout: ["src/other.rs"]}, CHILD: {checkout: [SHARED_PATH]}}),
            ),
            (
                "missing selection history",
                "task_selection_history",
                json!(null),
            ),
            (
                "malformed epoch",
                "task_selection_history",
                json!([{"task_id": ROOT, "epoch": true}]),
            ),
            (
                "competing selection at the same epoch",
                "task_selection_history",
                json!([
                    {"task_id": ROOT, "epoch": "2026-01-02T23:58:00.000000"},
                    {"task_id": null, "epoch": "2026-01-02T23:58:00.000000"},
                    {"task_id": CHILD, "epoch": "2026-01-02T23:59:50.000000"},
                ]),
            ),
            (
                "intervening deselection",
                "task_selection_history",
                json!([
                    {"task_id": ROOT, "epoch": "2026-01-02T23:58:00.000000"},
                    {"task_id": null, "epoch": "2026-01-02T23:58:50.000000"},
                    {"task_id": ROOT, "epoch": "2026-01-02T23:58:55.000000"},
                    {"task_id": CHILD, "epoch": "2026-01-02T23:59:50.000000"},
                ]),
            ),
            (
                "later selection tied with task creation",
                "task_selection_history",
                json!([
                    {"task_id": ROOT, "epoch": "2026-01-02T23:58:00.000000"},
                    {"task_id": CHILD, "epoch": "2026-01-02T23:59:40.000000"},
                ]),
            ),
            (
                "missing latest timestamp",
                "task_edited_checkout_times",
                json!({ROOT: {checkout: {SHARED_PATH: ROOT_EDIT}}}),
            ),
            (
                "directory-only overlap",
                "task_live_edit_starts",
                json!({CHILD: {checkout: {"src": STALE_CHILD_EDIT}}}),
            ),
        ] {
            let mut variables = original.clone();
            variables[key] = value;
            let path = if case == "directory-only overlap" {
                "src"
            } else {
                SHARED_PATH
            };
            seed_owner_variables(&fx, &variables).await?;
            assert_eq!(
                refusal(link(&fx, &repo, &feature, true).await),
                refused_in_bound_worktree(path, Some(&fx.outside)),
                "{case}"
            );
        }

        seed_owner_variables(&fx, &original).await?;
        fx.client
            .execute(
                "UPDATE task_artifacts AS later
                 SET worktree_id = earlier.worktree_id, worktree_path = earlier.worktree_path
                 FROM task_artifacts AS earlier
                 WHERE later.task_id = $1::text::uuid AND earlier.task_id = $2::text::uuid",
                &[&CHILD, &ROOT],
            )
            .await?;
        assert_eq!(
            refusal(link(&fx, &repo, &feature, true).await),
            refused_in_bound_worktree(SHARED_PATH, Some(&fx.outside)),
            "later task points to the same checkout"
        );
        fx.client
            .execute(
                "UPDATE task_artifacts SET worktree_id = NULL, worktree_path = NULL
                 WHERE task_id = $1::text::uuid",
                &[&CHILD],
            )
            .await?;
        assert_eq!(
            refusal(link(&fx, &repo, &feature, true).await),
            refused_in_bound_worktree(SHARED_PATH, Some(&fx.outside)),
            "unbound later task"
        );
        Ok(())
    })
}

#[test]
fn link_refuses_a_second_conflict_even_with_proof_for_the_first() -> Result<()> {
    with_fixture(async |fx| {
        let Commits { repo, feature, .. } = commits(&fx)?;
        let mut variables = seed_later_claim(&fx, &repo).await?;
        let checkout = fx.checkout.to_str().expect("utf-8 temp path");
        variables["task_live_edit_starts"][CHILD][checkout]["src/gone.rs"] = json!(CHILD_EDIT);
        for key in [
            "task_edited_file_checkouts",
            "task_edited_file_checkouts_history",
        ] {
            variables[key][CHILD][checkout] = json!([SHARED_PATH, "src/gone.rs"]);
        }
        variables["task_edited_checkout_times"][CHILD][checkout]["src/gone.rs"] = json!(CHILD_EDIT);
        seed_owner_variables(&fx, &variables).await?;
        let (code, message) = refusal(link(&fx, &repo, &feature, true).await);
        assert_eq!(code, COMMIT_PATHS);
        assert!(message.contains("src/gone.rs"), "{message}");
        Ok(())
    })
}

#[test]
fn link_refuses_when_an_exact_ledger_path_also_covers_another_changed_path() -> Result<()> {
    with_fixture(async |fx| {
        let Commits { repo, landed, .. } = commits(&fx)?;
        let variables = seed_later_claim(&fx, &repo).await?;
        seed_owner_variables(&fx, &variables).await?;

        repo.git(&["checkout", "-q", "-b", "replacement"], None)?;
        let path = fx.checkout.join(SHARED_PATH);
        std::fs::remove_file(&path)?;
        std::fs::create_dir(&path)?;
        std::fs::write(path.join("nested.rs"), "nested\n")?;
        repo.git(&["add", "-A"], None)?;
        let replacement = repo.commit("replace a file with a directory", FEATURE_DATE)?;
        let changed = repo.git(
            &["diff", "--name-only", "--no-renames", &landed, &replacement],
            None,
        )?;
        assert_eq!(
            changed.lines().collect::<Vec<_>>(),
            [SHARED_PATH, "src/shared.rs/nested.rs"]
        );
        repo.git(&["checkout", "-q", "trunk"], None)?;

        assert_eq!(
            refusal(link(&fx, &repo, &replacement, true).await),
            refused_in_bound_worktree(SHARED_PATH, Some(&fx.outside))
        );
        Ok(())
    })
}

#[test]
fn link_persists_a_merge_with_no_conflicting_held_paths() -> Result<()> {
    with_fixture(async |fx| {
        let Commits { repo, .. } = commits(&fx)?;
        std::fs::write(fx.checkout.join("src/trunk.rs"), "trunk\n")?;
        repo.git(&["add", "-A"], None)?;
        repo.commit("trunk", FEATURE_DATE)?;
        repo.git(
            &["merge", "-q", "--no-ff", "-m", "merge feature", "feature"],
            Some(FEATURE_DATE),
        )?;
        let merge = repo.git(&["rev-parse", "--short", "HEAD"], None)?;
        claim(&fx.client, ROOT, OWNER).await?;
        owner_holds_child(&fx, json!({"src/unrelated.rs": 100.0})).await?;
        let ctx = fx.tool(Some(session_caller(OWNER, PROJECT)), OWNER);
        let request = crate::commits::LinkCommitRequest {
            task_id: "#1",
            commit_sha: &merge,
            candidate: false,
            project_path: None,
            machine_id: MACHINE,
        };
        let result = crate::commits::service::link_task_commit(&fx.pool, &ctx, &request).await?;
        assert_eq!(
            result,
            json!({"task_id": ROOT, "commits": [&merge], "declared_candidate": null})
        );
        let stored: serde_json::Value = fx
            .client
            .query_one(
                "SELECT commits FROM tasks WHERE id = $1::text::uuid",
                &[&ROOT],
            )
            .await?
            .try_get(0)?;
        assert_eq!(stored, json!([merge]));
        Ok(())
    })
}

#[test]
fn link_refuses_a_merge_whose_delivered_paths_another_held_task_is_editing() -> Result<()> {
    with_fixture(async |fx| {
        let Commits { repo, .. } = commits(&fx)?;
        repo.git(
            &["merge", "-q", "--no-ff", "-m", "merge feature", "feature"],
            Some(FEATURE_DATE),
        )?;
        let merge = repo.git(&["rev-parse", "--short", "HEAD"], None)?;
        claim(&fx.client, ROOT, OWNER).await?;
        owner_holds_child(&fx, json!({"src/shared.rs": 100.0})).await?;
        // The merge delivers the feature's edit, so its net paths meet the child's live edit.
        let (code, message) = refusal(link(&fx, &repo, &merge, false).await);
        assert_eq!(
            (code, message.as_str()),
            (COMMIT_PATHS, refused_for("src/shared.rs").as_str())
        );
        Ok(())
    })
}

#[test]
fn link_refuses_a_merge_whose_first_parent_carries_paths_another_held_task_is_editing() -> Result<()>
{
    with_fixture(async |fx| {
        let Commits { repo, .. } = commits(&fx)?;
        // The integration branch moves on a path the feature never touches.
        std::fs::write(fx.checkout.join("src/trunk.rs"), "trunk\n")?;
        repo.git(&["add", "-A"], None)?;
        repo.commit("trunk", FEATURE_DATE)?;
        // The feature merges the integration branch in: the feature is the first parent, and
        // nothing records which parent the merge will be delivered to.
        repo.git(&["checkout", "-q", "feature"], None)?;
        repo.git(
            &["merge", "-q", "--no-ff", "-m", "merge trunk", "trunk"],
            Some(FEATURE_DATE),
        )?;
        let merge = repo.git(&["rev-parse", "--short", "HEAD"], None)?;
        claim(&fx.client, ROOT, OWNER).await?;
        owner_holds_child(&fx, json!({"src/shared.rs": 100.0})).await?;
        // Delivered onto the integration branch, the merge carries the feature's edit, so the
        // child's live edit of that path refuses it whichever parent it lands on.
        let result = link(&fx, &repo, &merge, false).await;
        assert!(
            result.is_err(),
            "a merge that can deliver a held path is refused"
        );
        let (code, message) = refusal(result);
        assert_eq!(
            (code, message.as_str()),
            (COMMIT_PATHS, refused_for("src/shared.rs").as_str())
        );
        Ok(())
    })
}

#[test]
fn auto_link_skips_a_merge_whose_later_parent_carries_paths_another_held_task_is_editing()
-> Result<()> {
    with_fixture(async |fx| {
        let Commits { repo, .. } = commits(&fx)?;
        std::fs::write(fx.checkout.join("src/trunk.rs"), "trunk\n")?;
        repo.git(&["add", "-A"], None)?;
        repo.commit("trunk", FEATURE_DATE)?;
        // The feature merges the integration branch in, so the feature is the first parent.
        repo.git(&["checkout", "-q", "feature"], None)?;
        repo.git(
            &[
                "merge",
                "-q",
                "--no-ff",
                "-m",
                "[seed-primary-#1] merge trunk",
                "trunk",
            ],
            Some(FEATURE_DATE),
        )?;
        let merge = repo.git(&["rev-parse", "--short", "HEAD"], None)?;
        claim(&fx.client, ROOT, OWNER).await?;
        let checkout = fx.checkout.clone();
        let discovered = || {
            let pool = &fx.pool;
            let checkout = checkout.clone();
            let merge = merge.clone();
            async move {
                pool.transaction(None, async move |tx| {
                    auto_link_commit_available(tx, ROOT, &merge, &checkout).await
                })
                .await
            }
        };
        // The discovery check reads this repository: an edit begun after the merge admits it.
        owner_holds_child(&fx, json!({"src/shared.rs": FEATURE_EPOCH + 1.0})).await?;
        discovered().await?;
        owner_holds_child(&fx, json!({"src/shared.rs": 100.0})).await?;
        let request = AutoLinkRequest {
            session_id: ENDED,
            project_id: PROJECT,
            machine_id: MACHINE,
            task_id: None,
            since: Some("2026-01-02T00:00:00Z"),
            cwd: None,
        };
        let result = auto_link(&fx.pool, Actor::HookSessionEnd, &request, &repo.backend()).await?;
        // Delivered onto the integration branch, the merge carries the feature's edit.
        assert_eq!(
            linked(&fx.client, ROOT).await?,
            json!([]),
            "a discovered merge that can deliver a held path is never linked"
        );
        assert_eq!((result.total_linked, result.skipped), (0, 1));
        let (code, message) = refusal(discovered().await);
        assert_eq!(
            (code, message.as_str()),
            (COMMIT_PATHS, refused_for("src/shared.rs").as_str())
        );
        // The same scan links the merge once the child's edit postdates it.
        owner_holds_child(&fx, json!({"src/shared.rs": FEATURE_EPOCH + 1.0})).await?;
        auto_link(&fx.pool, Actor::HookSessionEnd, &request, &repo.backend()).await?;
        assert_eq!(linked(&fx.client, ROOT).await?, json!([&merge]));
        Ok(())
    })
}

#[test]
fn link_refuses_a_merge_whose_first_parent_paths_cannot_be_read() -> Result<()> {
    with_fixture(async |fx| {
        let repo = CheckoutRepo::init(&fx.checkout)?;
        let blob =
            |text: &str| repo.git_input(&["hash-object", "-w", "--stdin"], None, text.as_bytes());
        let tree = |entries: String| repo.git_input(&["mktree"], None, entries.as_bytes());
        let commit = |tree: &str, parents: &[&str]| {
            let mut args = vec!["commit-tree", tree];
            for parent in parents {
                args.extend(["-p", *parent]);
            }
            repo.git_input(&args, Some(FEATURE_DATE), b"fixture\n")
        };
        let (one, two, trunk) = (blob("one\n")?, blob("two\n")?, blob("trunk\n")?);
        // A tree entry named `..`: Git lists `../escaped.rs`, which is no repository path.
        let escaped = tree(format!("100644 blob {}\tescaped.rs\n", blob("escaped\n")?))?;
        let base = commit(&tree(format!("100644 blob {one}\tshared.rs\n"))?, &[])?;
        let feature = commit(
            &tree(format!(
                "040000 tree {escaped}\t..\n100644 blob {two}\tshared.rs\n"
            ))?,
            &[base.as_str()],
        )?;
        let landing = commit(
            &tree(format!(
                "100644 blob {one}\tshared.rs\n100644 blob {trunk}\ttrunk.rs\n"
            ))?,
            &[base.as_str()],
        )?;
        let merge = commit(
            &tree(format!(
                "040000 tree {escaped}\t..\n100644 blob {two}\tshared.rs\n\
                 100644 blob {trunk}\ttrunk.rs\n"
            ))?,
            &[landing.as_str(), feature.as_str()],
        )?;
        claim(&fx.client, ROOT, OWNER).await?;
        owner_holds_child(&fx, json!({"shared.rs": 100.0})).await?;
        // The merge's first-parent paths cannot be parsed, and its remerge diff is empty: the
        // paths it carries are unproven, so the link is refused instead of admitted unchecked.
        let result = link(&fx, &repo, &merge, false).await;
        assert!(
            result.is_err(),
            "a merge whose first-parent paths cannot be read is refused"
        );
        let (code, message) = refusal(result);
        assert_eq!((code, message.as_str()), (COMMIT_PATHS, NET_DIFF));
        Ok(())
    })
}

#[test]
fn a_candidate_is_declared_only_off_the_integration_branch() -> Result<()> {
    with_fixture(async |fx| {
        let Commits {
            repo,
            landed,
            feature,
        } = commits(&fx)?;
        assert!(link(&fx, &repo, &feature, true).await?.declared_candidate);
        // Landed history is never a new candidate.
        assert!(!link(&fx, &repo, &landed, true).await?.declared_candidate);
        // A detached main checkout names no integration branch: a candidate is unproven.
        repo.git(&["checkout", "-q", "--detach", "trunk"], None)?;
        let (code, message) = refusal(link(&fx, &repo, &feature, true).await);
        assert_eq!(code, COMMIT_LANDED);
        assert_eq!(
            message,
            format!(
                "Cannot determine whether {feature} is on the integration branch; refusing \
                 to declare it a candidate."
            )
        );
        assert!(!link(&fx, &repo, &feature, false).await?.declared_candidate);
        // With no registered main checkout nothing has landed.
        fx.client
            .execute("DELETE FROM project_checkouts", &[])
            .await?;
        assert!(link(&fx, &repo, &feature, true).await?.declared_candidate);
        Ok(())
    })
}

#[test]
fn unlink_refuses_landed_or_unproven_commits_and_a_blank_reason() -> Result<()> {
    with_fixture(async |fx| {
        let Commits {
            repo,
            landed,
            feature,
        } = commits(&fx)?;
        assert_eq!(
            unlink(&fx, &repo, &feature, "  moved to #2\n").await?,
            AdmittedUnlink {
                sha: feature.clone(),
                reason: "moved to #2".to_owned(),
            }
        );
        // The reason is checked before the integration branch.
        let (code, message) = refusal(unlink(&fx, &repo, &landed, " \t").await);
        assert_eq!(code, UNLINK_REASON);
        assert_eq!(message, "A reason is required to unlink a commit.");
        let (code, message) = refusal(unlink(&fx, &repo, &landed, "split").await);
        assert_eq!(code, COMMIT_LANDED);
        assert_eq!(
            message,
            format!("{landed} is on the integration branch; landed commits cannot be unlinked.")
        );
        repo.git(&["checkout", "-q", "--detach", "trunk"], None)?;
        let (code, message) = refusal(unlink(&fx, &repo, &feature, "split").await);
        assert_eq!(code, COMMIT_LANDED);
        assert_eq!(
            message,
            "Cannot determine the integration branch: the main checkout is not on a branch."
        );
        // A registered main checkout Git cannot read leaves the branch undetermined.
        let outside = fx.outside.to_str().expect("utf-8 temp path");
        fx.client
            .execute("UPDATE project_checkouts SET root_path = $1", &[&outside])
            .await?;
        let (code, message) = refusal(unlink(&fx, &repo, &feature, "split").await);
        assert_eq!(code, COMMIT_LANDED);
        assert!(
            message.starts_with(
                "Cannot determine the integration branch: git rev-parse --path-format=absolute \
                 --git-common-dir: "
            ),
            "{message}"
        );
        // With no registered main checkout nothing has landed, so the unlink proceeds.
        fx.client
            .execute("DELETE FROM project_checkouts", &[])
            .await?;
        assert_eq!(unlink(&fx, &repo, &landed, "split").await?.sha, landed);
        Ok(())
    })
}

#[test]
fn the_unlink_tool_carries_the_verified_session_into_storage() -> Result<()> {
    with_fixture(async |fx| {
        let Commits { repo, feature, .. } = commits(&fx)?;
        claim(&fx.client, ROOT, CALLER).await?;
        fx.client
            .execute(
                "UPDATE tasks SET commits = $2 WHERE id = $1::text::uuid",
                &[&ROOT, &json!([&feature])],
            )
            .await?;
        let ctx = fx.tool(Some(session_caller(CALLER, PROJECT)), CALLER);
        let request = crate::commits::UnlinkCommitRequest {
            task_id: "#1",
            commit_sha: &feature,
            reason: " split ",
            project_path: None,
            machine_id: MACHINE,
        };
        let result = crate::commits::service::unlink_task_commit_with(
            &fx.pool,
            &ctx,
            &request,
            &repo.backend(),
        )
        .await?;
        assert_eq!(
            result,
            json!({"task_id": ROOT, "commits": [], "unlinked": &feature})
        );
        let stored: Option<serde_json::Value> = fx
            .client
            .query_one(
                "SELECT commits FROM tasks WHERE id = $1::text::uuid",
                &[&ROOT],
            )
            .await?
            .try_get(0)?;
        assert_eq!(stored, None);
        let row = fx
            .client
            .query_one(
                "SELECT reason, by_actor FROM task_lifecycle_events
                 WHERE task_id = $1::text::uuid AND to_state = 'commit:unlinked'",
                &[&ROOT],
            )
            .await?;
        assert_eq!(
            row.try_get::<_, String>(0)?,
            format!("Unlinked {feature}: split")
        );
        assert_eq!(row.try_get::<_, &str>(1)?, CALLER);
        Ok(())
    })
}
