use gobby_core::admission::Confinement;

use super::*;

#[tokio::test]
async fn a_stale_binding_cannot_grant_a_peers_missing_scope() {
    let rig = Rig::new();
    rig.send("chat_message", "scope-warmup").await;
    rig.fake.finish.notify_one();
    rig.receive_frames(&mut Vec::new(), |frame| frame["done"] == true)
        .await
        .expect("warmup turn finishes");
    let peer = rig.bind_peer().await;
    {
        let mut state = rig.runtime.state();
        let delivery = state
            .connections
            .get_mut(&WsConnectionId::new(2))
            .and_then(|binding| binding.delivery.as_mut())
            .expect("peer has a live binding");
        // Keep the prior binding while presenting a caller with a different session scope.
        delivery.caller = Caller::BrowserConfined(Confinement {
            user_id: "fixture-user".into(),
            project_id: PROJECT.into(),
            session_id: Some("other-session".into()),
            run_id: None,
            expires_at: i64::MAX,
        });
    }

    rig.send("chat_message", "owner-only").await;
    rig.fake.finish.notify_one();
    let mut frames = Vec::new();
    rig.receive_frames(&mut frames, |frame| frame["done"] == true)
        .await
        .expect("owner turn finishes");
    assert_eq!(frames.last().unwrap()["request_id"], "owner-only");
    let frames = peer.0.lock().unwrap();
    assert!(frames.is_empty(), "mismatched caller received {frames:?}");
}
