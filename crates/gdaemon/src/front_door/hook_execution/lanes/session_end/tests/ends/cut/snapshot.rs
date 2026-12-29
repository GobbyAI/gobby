use super::*;

fn ready() -> Arc<StartupProgress> {
    let progress = Arc::new(StartupProgress::new());
    progress.mark_recovery_ready();
    progress
}

#[test]
fn a_permanently_invalid_end_archives_and_the_dead_terminal_sweep_settles_once()
-> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_end_with_claim(&fixture).await?;
        fixture.seed_steps().await?;
        // AGY has Stop without SessionEnd. A completed turn normally makes the sweep try
        // the same completion decision, so this checks its invalid-snapshot fallback.
        fixture
            .sql(&format!(
                "UPDATE agent_runs SET provider = 'agy' WHERE id = '{RUN}';
                 INSERT INTO attention_states (entry_id, session_id, attention_id, payload)
                 VALUES ('session:{SESSION}', '{SESSION}', 'session:{SESSION}',
                     '{{\"turn_lifecycle\":{{\"generation\":1,\"turn_state\":\"closed\",
                         \"disposition\":\"completed\"}}}}'::jsonb)"
            ))
            .await?;
        std::fs::create_dir_all(inbox(&fixture).join("quarantine"))?;
        seed_replay_context(&fixture, &queued).await?;
        let processor = fixture
            .lanes
            .processor()
            .context("the end lane's processor")?;
        let other = fixture.homes.transcript.with_file_name("other.jsonl");
        std::fs::write(&other, record("user", "other", "Another live session"))?;
        for (session, path) in [(SESSION, &fixture.homes.transcript), (OTHER, &other)] {
            processor
                .register(uuid(session), path, "claude")
                .await
                .map_err(|error| anyhow::anyhow!("register {session}: {error:?}"))?;
            assert!(processor.state(uuid(session)).is_some());
        }
        let active = rows(&fixture).await?;
        with_spawn_worker(&fixture, async |handles| {
            let drain =
                with_terminal_proof(&fixture, handles.clone(), Presence::Absent, ready(), None)?;
            drain.pass().await?;
            assert!(!queued.exists());
            assert_eq!(
                quarantined(&fixture)?,
                [json!("invalid_step_workflow_snapshot")]
            );
            assert_eq!(rows(&fixture).await?, active, "archive writes no end state");
            assert!(drain.deliveries.runs().is_empty());

            let deliveries = Arc::new(Deliveries::default());
            assert_eq!(
                sweep_over(
                    &fixture,
                    false,
                    Arc::clone(&deliveries),
                    handles,
                    Some(Arc::clone(processor)),
                )
                .await?,
                [uuid(RUN)]
            );
            let settled = rows(&fixture).await?;
            assert_eq!(settled["run"]["status"], "error");
            assert_eq!(
                settled["run"]["error"],
                concat!(
                    "terminal session died unexpectedly\n\n",
                    "--- Last 20 lines of terminal output ---\n",
                    "[capture failed: capture-pane returned no output]\n",
                    "[full capture in agent_runs.result]",
                )
            );
            assert_eq!(settled["session"]["status"], "expired");
            assert!(processor.state(uuid(SESSION)).is_none());
            assert!(processor.state(uuid(OTHER)).is_some());
            assert_eq!(drain.pass().await?, (0, 0));
            assert!(sweep(&fixture).await?.is_empty());
            assert_eq!(rows(&fixture).await?, settled);
            assert_eq!(
                quarantined(&fixture)?,
                [json!("invalid_step_workflow_snapshot")]
            );
            Ok(())
        })
        .await?;
        Ok(())
    })
}

#[test]
fn an_invalid_end_for_a_live_terminal_does_not_settle_the_run() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_end_with_claim(&fixture).await?;
        fixture.seed_steps().await?;
        seed_replay_context(&fixture, &queued).await?;
        let active = rows(&fixture).await?;
        with_spawn_worker(&fixture, async |handles| {
            let drain = with_terminal_proof(&fixture, handles, Presence::Live, ready(), None)?;
            assert_end_retained(&fixture, &drain, &queued, &active).await
        })
        .await?;
        assert!(quarantined(&fixture)?.is_empty());
        assert!(
            sweep_with_pane(&fixture, true, Arc::new(Deliveries::default()))
                .await?
                .is_empty()
        );
        assert_eq!(rows(&fixture).await?, active);
        Ok(())
    })
}

#[test]
fn a_step_snapshot_read_error_keeps_the_end_queued() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_end_with_claim(&fixture).await?;
        seed_completed_step(&fixture).await?;
        std::fs::create_dir_all(inbox(&fixture).join("quarantine"))?;
        fixture
            .sql(&format!(
                "BEGIN;
                 SET LOCAL ROLE NONE;
                 CREATE SEQUENCE end_snapshot_reads;
                 GRANT SELECT, USAGE ON SEQUENCE end_snapshot_reads TO gobby_daemon_runtime;
                 CREATE FUNCTION read_end_snapshot(candidate uuid) RETURNS boolean
                 LANGUAGE plpgsql AS $$
                 BEGIN
                     IF candidate = '{SESSION}'::uuid
                         AND current_query() LIKE '%i.snapshot_json AS snapshot%' THEN
                         PERFORM nextval('end_snapshot_reads');
                         RAISE EXCEPTION 'test step snapshot read refusal';
                     END IF;
                     RETURN true;
                 END $$;
                 ALTER TABLE agent_step_instances RENAME TO end_snapshot_instances;
                 CREATE VIEW agent_step_instances AS
                     SELECT * FROM end_snapshot_instances WHERE read_end_snapshot(session_id);
                 GRANT SELECT, DELETE ON agent_step_instances TO gobby_daemon_runtime;
                 COMMIT"
            ))
            .await?;

        seed_replay_context(&fixture, &queued).await?;
        let active = rows(&fixture).await?;
        with_spawn_worker(&fixture, async |handles| {
            let drain = with_terminal_proof(&fixture, handles, Presence::Absent, ready(), None)?;
            let pass = drain.pass().await?;
            let hit: bool = fixture
                .pool
                .get()
                .await?
                .query_one("SELECT is_called FROM end_snapshot_reads", &[])
                .await?
                .get(0);
            assert!(hit, "the decision reached the failing snapshot read");
            assert_eq!(pass, (0, 1));
            assert!(queued.exists());
            assert!(quarantined(&fixture)?.is_empty());
            assert_eq!(rows(&fixture).await?, active);

            fixture
                .sql(
                    "BEGIN;
                     SET LOCAL ROLE NONE;
                     DROP VIEW agent_step_instances;
                     ALTER TABLE end_snapshot_instances RENAME TO agent_step_instances;
                     DROP FUNCTION read_end_snapshot(uuid);
                     DROP SEQUENCE end_snapshot_reads;
                     COMMIT",
                )
                .await?;
            assert_managed_end_settled(&fixture, &drain).await?;
            assert!(quarantined(&fixture)?.is_empty());
            Ok(())
        })
        .await?;
        Ok(())
    })
}

#[test]
fn an_invalid_snapshot_does_not_replace_committed_cleanup_debt() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_end_with_claim(&fixture).await?;
        seed_completed_step(&fixture).await?;
        std::fs::create_dir_all(inbox(&fixture).join("quarantine"))?;
        let (committed, _) = cut_after_commit(&fixture).await?;
        assert_eq!(
            committed["session"]["pending_session_end"]["spool_key"],
            ENVELOPE
        );
        assert_eq!(committed["run"]["status"], "success");
        fixture
            .sql(&format!(
                "UPDATE agent_step_instances SET snapshot_json = '{{}}'::jsonb
                 WHERE session_id = '{SESSION}'"
            ))
            .await?;

        let retry = Lifetime::new(&fixture, None)?;
        assert_eq!(retry.pass().await?, (1, 0));
        let settled = rows(&fixture).await?;
        assert_only_spawn_lease_released(&committed["run"], &settled["run"])?;
        assert_eq!(settled["session"]["pending_session_end"], Value::Null);
        assert_eq!(settled["task"]["labels"], json!(["retained"]));
        assert!(!queued.exists());
        assert!(quarantined(&fixture)?.is_empty());
        assert_eq!(retry.pass().await?, (0, 0));
        assert_eq!(rows(&fixture).await?, settled);
        Ok(())
    })
}
