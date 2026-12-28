use super::*;

async fn stored_effort(pool: &Pool) -> anyhow::Result<Option<String>> {
    Ok(pool
        .get()
        .await?
        .query_one(
            "SELECT reasoning_effort FROM sessions WHERE id = $1",
            &[&Uuid::parse_str(SESSION)?],
        )
        .await?
        .try_get(0)?)
}

async fn send_effort(rig: &Rig, name: &str, effort: Option<&str>) {
    send_effort_and_model(rig, name, effort, None).await;
}

async fn send_effort_and_model(rig: &Rig, name: &str, effort: Option<&str>, model: Option<&str>) {
    let mut frame = json!({
        "type": "chat_message", "conversation_id": ID, "request_id": name,
        "content": "hello", "provider": "agy", "model": model,
    });
    if let Some(effort) = effort {
        frame["reasoning_effort"] = json!(effort);
    }
    rig.runtime
        .handle(&rig.connection, "chat_message", frame)
        .await
        .unwrap();
}

#[tokio::test]
async fn combined_model_and_effort_change_restarts_once_and_commits_after_start()
-> anyhow::Result<()> {
    let Some((_database, pool)) = storage::fixture().await? else {
        return Ok(());
    };
    seed_model(&pool, "agy").await?;
    let pool = Arc::new(pool);
    let (provider, mut rig) = rig();
    let updates = Arc::new(AtomicUsize::new(0));
    let observed = updates.clone();
    rig.runtime = rig.runtime.with_turn_storage(
        pool.clone(),
        Some(Arc::new(move |effect| {
            if effect.transition.is_none() {
                observed.fetch_add(1, Ordering::SeqCst);
            }
        })),
    );
    complete(&rig, "original", Some("high")).await?;
    let initial_updates = updates.load(Ordering::SeqCst);
    *rig.fake.launch_resume_id.lock().unwrap() = Some("combined-resume".into());

    provider.fail_start.store(true, Ordering::SeqCst);
    send_effort_and_model(&rig, "failed-combined", Some("low"), Some("new-model")).await;
    let mut failed_frames = Vec::new();
    rig.receive_frames(&mut failed_frames, |frame| frame["type"] == "chat_error")
        .await?;
    assert!(
        !failed_frames
            .iter()
            .any(|frame| frame["type"] == "model_switched")
    );
    assert_eq!(rig.hosts.live_model(&target()).as_deref(), Some("old"));
    assert_eq!(stored_model(&pool).await?, "old");
    assert_eq!(stored_effort(&pool).await?.as_deref(), Some("high"));
    assert_eq!(updates.load(Ordering::SeqCst), initial_updates);

    provider.fail_start.store(false, Ordering::SeqCst);
    complete(&rig, "restore-old", None).await?;
    let peer = rig.bind_peer().await;
    assert_eq!(provider.launch_count(), 3);
    send_effort_and_model(&rig, "changed-combined", Some("low"), Some("new-model")).await;
    tokio::time::timeout(WAIT, rig.fake.started.notified()).await?;
    assert_eq!(provider.launch_count(), 4);
    assert_eq!(provider.calls_to("switch new-model"), 0);
    assert_eq!(
        provider.launches.lock().unwrap()[3]
            .request_model
            .as_deref(),
        Some("new-model")
    );
    assert_eq!(stored_model(&pool).await?, "new-model");
    assert_eq!(stored_effort(&pool).await?.as_deref(), Some("low"));
    assert_eq!(updates.load(Ordering::SeqCst), initial_updates + 1);
    let calls: Vec<_> = rig
        .fake
        .calls()
        .into_iter()
        .filter(|call| {
            call.starts_with("effort ")
                || call.starts_with("resume ")
                || call.starts_with("stream ")
        })
        .collect();
    assert!(calls.windows(3).any(|calls| calls
        == [
            "effort low",
            "resume combined-resume",
            "stream changed-combined"
        ]));
    rig.fake.finish.notify_one();
    let mut frames = Vec::new();
    rig.receive_frames(&mut frames, |frame| frame["done"] == true)
        .await?;
    let switched: Vec<_> = frames
        .iter()
        .filter(|frame| frame["type"] == "model_switched")
        .collect();
    assert_eq!(switched.len(), 1);
    assert_eq!(switched[0]["old_model"], "old");
    assert_eq!(switched[0]["new_model"], "new-model");
    assert!(
        peer.0
            .lock()
            .unwrap()
            .iter()
            .all(|frame| frame["type"] != "model_switched")
    );
    Ok(())
}

async fn complete(rig: &Rig, name: &str, effort: Option<&str>) -> anyhow::Result<()> {
    send_effort(rig, name, effort).await;
    tokio::time::timeout(WAIT, rig.fake.started.notified()).await?;
    rig.fake.finish.notify_one();
    let mut frames = Vec::new();
    rig.receive_frames(&mut frames, |frame| {
        frame["request_id"] == name && frame["done"] == true
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn selected_effort_reaches_start_and_changes_relaunch_with_resume() -> anyhow::Result<()> {
    let Some((_database, pool)) = storage::fixture().await? else {
        return Ok(());
    };
    seed_model(&pool, "agy").await?;
    let pool = Arc::new(pool);
    let (provider, mut rig) = rig();
    rig.runtime = rig.runtime.with_turn_storage(pool.clone(), None);
    complete(&rig, "initial", Some("high")).await?;
    let initial = stored_effort(&pool).await?;
    complete(&rig, "same", Some("high")).await?;
    complete(&rig, "missing", None).await?;
    let before_change = provider.launch_count();
    *rig.fake.launch_resume_id.lock().unwrap() = Some("fixture-resume".into());
    complete(&rig, "changed", Some("low")).await?;
    let after_change = provider.launch_count();
    provider.needed.store(true, Ordering::SeqCst);
    complete(&rig, "other-relaunch", None).await?;

    assert_eq!(initial.as_deref(), Some("high"));
    assert_eq!(before_change, 1);
    assert_eq!(after_change, 2);
    assert_eq!(provider.launch_count(), 3);
    assert_eq!(stored_effort(&pool).await?.as_deref(), Some("low"));
    let calls = rig.fake.calls();
    let starts: Vec<_> = calls
        .iter()
        .map(String::as_str)
        .filter(|call| {
            call.starts_with("effort ")
                || call.starts_with("resume ")
                || call.starts_with("stream ")
        })
        .collect();
    assert_eq!(
        starts,
        [
            "effort high",
            "stream initial",
            "stream same",
            "stream missing",
            "effort low",
            "resume fixture-resume",
            "stream changed",
            "effort low",
            "resume fixture-resume",
            "stream other-relaunch",
        ]
    );
    Ok(())
}

#[tokio::test]
async fn explicit_auto_is_stored_without_relaunching_default_effort() -> anyhow::Result<()> {
    let Some((_database, pool)) = storage::fixture().await? else {
        return Ok(());
    };
    seed_model(&pool, "agy").await?;
    let pool = Arc::new(pool);
    let (provider, mut rig) = rig();
    rig.runtime = rig.runtime.with_turn_storage(pool.clone(), None);
    complete(&rig, "default", None).await?;
    complete(&rig, "auto", Some("auto")).await?;
    assert_eq!(provider.launch_count(), 1);
    assert_eq!(stored_effort(&pool).await?.as_deref(), Some("auto"));
    Ok(())
}

#[tokio::test]
async fn failed_effort_relaunch_preserves_old_row_and_retries() -> anyhow::Result<()> {
    let Some((_database, pool)) = storage::fixture().await? else {
        return Ok(());
    };
    seed_model(&pool, "agy").await?;
    let pool = Arc::new(pool);
    let (provider, mut rig) = rig();
    rig.runtime = rig.runtime.with_turn_storage(pool.clone(), None);
    complete(&rig, "first-effort", Some("high")).await?;
    provider.fail_start.store(true, Ordering::SeqCst);
    send_effort(&rig, "failed-effort", Some("low")).await;
    let mut frames = Vec::new();
    tokio::select! {
        () = rig.fake.started.notified() => anyhow::bail!("the failed effort relaunch reached the provider stream"),
        result = rig.receive_frames(&mut frames, |frame| matches!(frame["type"].as_str(), Some("error" | "chat_error"))) => result?,
    }
    assert!(frames.iter().any(|frame| {
        frame["type"] == "chat_error"
            && frame["error"] == "Failed to start chat session. Please try again."
    }));
    assert_eq!(stored_effort(&pool).await?.as_deref(), Some("high"));
    provider.fail_start.store(false, Ordering::SeqCst);
    complete(&rig, "omitted-effort", None).await?;
    assert_eq!(stored_effort(&pool).await?.as_deref(), Some("high"));
    assert_eq!(
        &rig.fake
            .calls()
            .into_iter()
            .filter(|call| call.starts_with("effort "))
            .collect::<Vec<_>>(),
        &["effort high", "effort low", "effort high"]
    );
    complete(&rig, "retried-effort", Some("low")).await?;
    assert_eq!(stored_effort(&pool).await?.as_deref(), Some("low"));
    assert_eq!(provider.launch_count(), 4);
    Ok(())
}

#[tokio::test]
async fn auto_relaunches_nondefault_effort_without_a_launch_override() -> anyhow::Result<()> {
    let Some((_database, pool)) = storage::fixture().await? else {
        return Ok(());
    };
    seed_model(&pool, "agy").await?;
    let pool = Arc::new(pool);
    let (provider, mut rig) = rig();
    rig.runtime = rig.runtime.with_turn_storage(pool.clone(), None);
    complete(&rig, "high", Some("high")).await?;
    *rig.fake.launch_resume_id.lock().unwrap() = Some("fixture-resume".into());
    complete(&rig, "auto", Some("auto")).await?;
    complete(&rig, "omitted", None).await?;
    assert_eq!(provider.launch_count(), 2);
    assert_eq!(stored_effort(&pool).await?.as_deref(), Some("auto"));
    let calls = rig.fake.calls();
    let launch_options: Vec<_> = calls
        .iter()
        .filter(|call| call.starts_with("effort ") || call.starts_with("resume "))
        .map(String::as_str)
        .collect();
    assert_eq!(launch_options, ["effort high", "resume fixture-resume"]);
    Ok(())
}

#[tokio::test]
async fn invalid_effort_has_no_launch_or_durable_effect() -> anyhow::Result<()> {
    let Some((_database, pool)) = storage::fixture().await? else {
        return Ok(());
    };
    seed_model(&pool, "agy").await?;
    let pool = Arc::new(pool);
    let (provider, mut rig) = rig();
    rig.runtime = rig.runtime.with_turn_storage(pool.clone(), None);
    send_effort(&rig, "invalid-effort", Some("invalid effort")).await;
    let mut frames = Vec::new();
    tokio::select! {
        () = rig.fake.started.notified() => anyhow::bail!("invalid effort reached the provider stream"),
        result = rig.receive_frames(&mut frames, |frame| frame["type"] == "error") => result?,
    }
    assert!(
        frames
            .iter()
            .any(|frame| frame["request_id"] == "invalid-effort" && frame["type"] == "error")
    );
    assert_eq!(provider.launch_count(), 0);
    assert!(stored_effort(&pool).await?.is_none());
    assert!(
        crate::store::history(&pool, SESSION, 0, 10)
            .await?
            .messages
            .is_empty()
    );
    Ok(())
}
