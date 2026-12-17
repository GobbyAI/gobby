use super::*;

#[test]
fn manager_start_registers_live_local_transcripts_only() -> anyhow::Result<()> {
    let database = database()?;
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Arc::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-manager-start-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?);
            seed(&pool).await?;
            let expired = Uuid::new_v4();
            let completed = Uuid::new_v4();
            let client = pool.get().await?;
            for (id, state) in [(expired, "expired"), (completed, "completed")] {
                client
                    .execute(
                        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
                         VALUES ($1, $2, $3, 'claude', $4, $5)",
                        &[&id, &id.to_string(), &HUB, &PROJECT, &state],
                    )
                    .await?;
            }
            let sessions = [LOCAL_SESSION, expired, completed, FOREIGN_SESSION];
            for (id, state) in sessions.into_iter().zip([
                "awaiting_handoff",
                "expired",
                "completed",
                "active",
            ]) {
                let path = root.join(format!("{id}.jsonl"));
                std::fs::File::create(&path)?;
                let path = path.to_str().expect("UTF-8 fixture transcript path");
                client
                    .execute(
                        "UPDATE sessions SET transcript_path = $2, status = $3 WHERE id = $1",
                        &[&id, &path, &state],
                    )
                    .await?;
            }
            drop(client);

            let processor = test_processor(root, HUB, sessions.to_vec());
            let fixture = Arc::new(Fixture::default());
            let driver = NativeRuleDriver::new(
                HubRuleSource::new(Arc::clone(&pool)),
                OwnedHubDriverStore::new(Arc::clone(&pool), HUB),
                hook_definition_reads(Arc::clone(&pool)),
                fixture.clone(),
            );
            let status: StatusSink = Arc::new(|_| {});
            let rows = HookRows::new(&pool, &status, None, HUB);
            let coordinator = SessionCoordinator::default();
            let (_worker_tx, worker_rx) = tokio::sync::watch::channel(None);
            let worker = WorkerOps::new(worker_rx);
            let composition = HookDispatchComposition {
                mcp_registry: None,
                pool: &pool,
                rows: &rows,
                coordinator: &coordinator,
                hub_machine: HUB,
                project: PassProject::Project(PROJECT),
                worker: &worker,
                remaining_preparation: fixture.as_ref(),
                receipt_inbox: None,
                terminal: fixture.as_ref(),
                refs: None,
                project_reads: fixture.as_ref(),
                health: fixture.as_ref(),
                transcript: &UnboundCompactionReader,
                deferred: &UnboundDeferredMaterialization,
                handlers: fixture.as_ref(),
                rules: &driver,
                observers: fixture.as_ref(),
                webhooks: fixture.as_ref(),
            };

            assert_eq!(composition.initialize(Some(&processor)).await, 1);
            assert!(processor.state(LOCAL_SESSION).is_some());
            assert!(processor.state(expired).is_none());
            assert!(processor.state(completed).is_none());
            assert!(processor.state(FOREIGN_SESSION).is_none());
            Ok::<(), anyhow::Error>(())
        })?;
    database.teardown()?;
    Ok(())
}
