use super::*;
use crate::hook_handlers::test_support::{assert_unavailable, event};

#[tokio::test]
async fn scaffold_reports_unavailable() {
    let kind = HookEventType::WorktreeCreate;
    assert_unavailable(kind, worktree_create(&mut event(kind)).await);
    let kind = HookEventType::WorktreeRemove;
    assert_unavailable(kind, worktree_remove(&mut event(kind)).await);
}
