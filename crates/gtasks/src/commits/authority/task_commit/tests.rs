//! Link and unlink admission (hub-backed; skipped without `DATABASE_URL`).

use std::path::Path;

use anyhow::Result;

use super::super::tests::support::{FOREIGN, PROJECT, ROOT};
use super::super::tests::{
    CALLER, MACHINE, OWNER, claim, operator_kinds, refusal, session_caller, with_fixture,
};
use super::super::{
    CALLER_REQUIRED, ClaimActor, INVALID_TASK, REPO_PATH, SCOPE_MISMATCH, SESSION_REQUIRED,
    TASK_CLAIM_CONFLICT,
};
use super::*;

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
