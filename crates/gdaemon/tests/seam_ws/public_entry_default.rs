#[tokio::test]
async fn daemon_defaults_keep_old_bridge_corpora() {
    let (terminal_frames, envelope_cases) =
        crate::native_ws_transport::replay_default_bridge_corpora().await;
    assert!(terminal_frames > 0, "terminal manifest lists no fixtures");
    assert!(envelope_cases > 0, "envelope corpus lists no cases");
}
