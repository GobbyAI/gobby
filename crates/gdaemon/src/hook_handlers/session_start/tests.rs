use super::*;
use crate::hook_handlers::test_support::{assert_unavailable, event};

#[tokio::test]
async fn scaffold_reports_unavailable() {
    let kind = HookEventType::SessionStart;
    assert_unavailable(kind, session_start(&mut event(kind)).await);
}
