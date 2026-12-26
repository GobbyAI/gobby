use super::*;

#[test]
fn send_wake_admits_a_recipient_without_a_worker() -> Result<()> {
    let key = api_key_format::generate();
    let Some(run) = database(&key, State::Sessions)? else {
        return Ok(());
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let pool = pool_for(&run)?;
        let context = verified_context(Arc::clone(&pool), &key).await?;
        let ops: WorkerOps = WorkerOps::new(watch::channel(None).1);
        let registry = ToolRegistry::new(vec![family_with(
            pool,
            ops,
            Arc::new(|| None),
            WORKER_REPLY_BUDGET,
        )])?;
        let response = registry
            .call(
                "gobby-sessions",
                "send_wake",
                context,
                json!({"session_id": TARGET}),
            )
            .await?;

        // Reaching the terminal lookup proves admission without typing a wake.
        assert_eq!(
            response["error_code"], "send_keys_no_live_terminal",
            "{response}"
        );
        Ok(())
    })
}
