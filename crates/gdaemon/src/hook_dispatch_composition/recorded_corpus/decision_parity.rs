use super::*;
use gobby_core::git_child::{GitExit, run_git};

const WORKTREE_NAME: &str = "fixture-branch";
const DETACHED_REASON: &str = "Cannot create branch 'fixture-branch': Detached HEAD requires an explicit base branch; retry with base_branch.";

fn git(checkout: &Path, args: &[&str]) -> Result<()> {
    let args = args
        .iter()
        .copied()
        .map(std::ffi::OsString::from)
        .collect::<Vec<_>>();
    let result = run_git(checkout, &args, None, Duration::from_secs(5))?;
    anyhow::ensure!(
        result.status == GitExit::Code(0),
        "fixture Git command failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(())
}

#[test]
fn hook_3_worktree_create_blocks_detached_head() -> Result<()> {
    let (response, rendered) = dispatch_worktree_create(true)?;
    assert_eq!(response.decision, HookDecision::Block);
    assert_eq!(response.reason.as_deref(), Some(DETACHED_REASON));
    assert_eq!(
        rendered,
        json!({"continue": true, "decision": "block", "reason": DETACHED_REASON})
    );
    Ok(())
}

#[test]
fn hook_3_worktree_create_allows_attached_head() -> Result<()> {
    let (response, _) = dispatch_worktree_create(false)?;
    assert_eq!(response.decision, HookDecision::Allow);
    assert_eq!(response.reason, None);
    Ok(())
}

fn dispatch_worktree_create(detached: bool) -> Result<(HookResponse, Value)> {
    let row = json!({
        "source": "claude",
        "hook_type": "worktree-create",
        "payload": {
            "session_id": "hook-3-worktree-fixture",
            "transcript_path": "<project>/fixture.jsonl",
            "hook_event_name": "WorktreeCreate",
            "name": WORKTREE_NAME,
        },
    });
    with_replay(&row, async |composition, _, checkout| {
        git(checkout, &["init", "-q", "-b", "main"])?;
        git(
            checkout,
            &[
                "-c",
                "user.name=Hook Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "commit.gpgSign=false",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "--allow-empty",
                "-qm",
                "fixture",
            ],
        )?;
        if detached {
            git(checkout, &["switch", "--detach", "-q", "HEAD"])?;
        }
        let mut event = normalized_event(&row, row["payload"].clone(), LOCAL_SESSION, checkout)?;
        let response = dispatch(composition, &mut HookManager::default(), &mut event).await?;
        let root = checkout.to_str().context("UTF-8 temporary checkout")?;
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::default();
        let mut reads = CheckoutReads::new(EpochScope::Local, root, &local, &mut backend);
        let rendered = ClaudeAdapter::new("worktree-create", EpochScope::Local, &mut reads)
            .translate_from_hook_response(response.clone())
            .map_err(|error| anyhow::anyhow!("render worktree response: {error}"))?;
        Ok((response, Value::Object(rendered)))
    })
}
