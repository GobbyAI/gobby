//! Link and unlink admission (hub-backed; skipped without `DATABASE_URL`).

use std::path::Path;

use anyhow::Result;
use serde_json::json;

use super::super::tests::{
    CALLER, CheckoutRepo, Fixture, MACHINE, OWNER, claim, operator_kinds, refusal, session_caller,
    with_fixture,
};
use super::super::{
    CALLER_REQUIRED, COMMIT_PATHS, ClaimActor, INVALID_TASK, REPO_PATH, SCOPE_MISMATCH,
    SESSION_REQUIRED, TASK_CLAIM_CONFLICT,
};
use super::*;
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
        let anonymous = fx.tool(None, CALLER);
        for action in [CommitAction::Link, CommitAction::Unlink] {
            let (code, message) = refusal(
                authorize_task_commit(&fx.client, &anonymous, &request(action, "#999", None)).await,
            );
            assert_eq!(code, CALLER_REQUIRED);
            assert_eq!(
                message,
                format!("{} needs a verified caller.", action.name())
            );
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
        // A task resolved by UUID stays inside the verified project.
        let (code, message) = refusal(
            authorize_task_commit(
                &fx.client,
                &ctx,
                &request(CommitAction::Link, FOREIGN, None),
            )
            .await,
        );
        assert_eq!(code, SCOPE_MISMATCH);
        assert_eq!(
            message,
            format!("Task {FOREIGN} belongs to another project.")
        );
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
        // Unclaimed: the Operator links, and its unlink is refused for want of a session.
        let admitted = authorize_task_commit(
            &fx.client,
            &operator,
            &request(CommitAction::Link, "#1", None),
        )
        .await?;
        assert_eq!(admitted.claim_actor, ClaimActor::Operator);
        assert_eq!(admitted.session, None);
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
    fx.client
        .execute(
            "INSERT INTO session_variables(session_id, variables) VALUES ($1::text::uuid, $2)
             ON CONFLICT (session_id) DO UPDATE SET variables = EXCLUDED.variables",
            &[
                &OWNER,
                &json!({
                    "claimed_tasks": {ROOT: "#1", CHILD: "#2"},
                    "task_live_edit_starts": {CHILD: {checkout: starts}},
                }),
            ],
        )
        .await?;
    Ok(())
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
        // An edit begun a full second after the commit cannot have contaminated it.
        owner_holds_child(&fx, json!({"src/shared.rs": FEATURE_EPOCH + 1.0})).await?;
        link(&fx, &repo, &feature, false).await?;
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
