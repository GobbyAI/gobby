use super::*;
use crate::hook_handlers::test_support::{assert_unavailable, event};

#[tokio::test]
async fn scaffold_reports_unavailable() {
    let kind = HookEventType::SessionEnd;
    assert_unavailable(kind, session_end(&mut event(kind)).await);
}
