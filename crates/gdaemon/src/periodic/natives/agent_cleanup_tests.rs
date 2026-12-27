use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use anyhow::Result;
use gobby_core::family::{ConfigEpoch, ContextParts, FamilyContext, config_channel};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::write_fence::WriteFence;
use serde_json::Value;
use tokio::sync::watch;

use super::provider_capabilities::tests::migrated_database;
use super::{NativeContext, NativeEntry, registered};
use crate::periodic::registry::{AttemptContext, GroupSpec, NativeStop, SegmentSpec};
use crate::periodic::steps::groups;

const ZOMBIES: &str = "zombie-message-cleanup";
const COMMS: &str = "comms-message-cleanup";
const MAILBOX: &str = "delivered-mailbox-retention";
const SESSIONS: &str = "session-expire";
const PROMPTS: &str = "prompt-file-cleanup";
const LIVE: &str = "40000000-0000-4000-8000-000000000001";
const EXPIRED: &str = "40000000-0000-4000-8000-000000000002";
const MACHINE: &str = "30000000-0000-4000-8000-000000000001";
const PROJECT: &str = "10000000-0000-4000-8000-000000000001";
const DEPLOYMENT: &str = "agent-cleanup-fixture";
const CORPUS: &str = include_str!("../../../../../tests/contracts/periodic/cases/messaging.json");

fn worker_group<'a>(rows: &'a [GroupSpec], name: &str) -> &'a GroupSpec {
    rows.iter().find(|row| row.group == name).unwrap()
}

fn native_entry(group: &str, step: &str) -> &'static NativeEntry {
    let mut matches = registered().filter(|entry| entry.group == group && entry.step == step);
    let entry = matches
        .next()
        .unwrap_or_else(|| panic!("missing {group}/{step}"));
    assert!(matches.next().is_none(), "duplicate {group}/{step}");
    entry
}

#[test]
fn agent_cleanup_preserves_default_worker_order_and_ownership() {
    let rows = groups();
    let zombies = worker_group(&rows, ZOMBIES);
    assert_eq!(zombies.cadence.next, Duration::from_secs(6 * 3600));
    assert_eq!(
        zombies.segments,
        [SegmentSpec::Python {
            steps: vec![ZOMBIES.to_owned()],
        }]
    );
    let comms = worker_group(&rows, COMMS);
    assert_eq!(comms.cadence.next, Duration::from_secs(24 * 3600));
    assert_eq!(
        comms.segments,
        [SegmentSpec::Python {
            steps: [
                "comms-messages",
                "comms-message-attachment-files",
                MAILBOX,
                "comms-old-attachments",
            ]
            .map(str::to_owned)
            .to_vec(),
        }]
    );
    let sessions = worker_group(&rows, SESSIONS);
    assert_eq!(
        sessions.segments.last(),
        Some(&SegmentSpec::Python {
            steps: ["dream-hidden-purge", "dream-run-history-prune", PROMPTS]
                .map(str::to_owned)
                .to_vec(),
        })
    );
}

#[test]
fn agent_cleanup_registers_dormant_overlays_and_refuses_unfenced_mailbox() {
    let context = NativeContext {
        database_url: "",
        home: Path::new("/unused"),
        fence: None,
        family: None,
        native_families: None,
        clock: None,
    };
    for (group, step) in [(ZOMBIES, ZOMBIES), (COMMS, MAILBOX), (SESSIONS, PROMPTS)] {
        if step == PROMPTS && !cfg!(unix) {
            continue;
        }
        let entry = native_entry(group, step);
        assert_eq!(entry.family, Some("agents"));
        assert_eq!(entry.hub_only, step != PROMPTS);
        assert!(entry.spec.is_none());
        let cut = entry.cut.as_ref().unwrap();
        assert_eq!(cut.id, "CP-WAVE2-CUT");
        assert!(!(cut.active)(cut.id, &context));
        if step != PROMPTS {
            assert!((entry.construct)(&context).is_err());
        }
    }
}

#[derive(Clone, Copy)]
enum LeaseState {
    Admitted,
    Revoked,
    Replaced,
}

async fn seed_sessions(pool: &Pool) -> Result<()> {
    let client = pool.get().await?;
    client
        .batch_execute(&format!(
            "WITH owner AS (INSERT INTO users (id, email, name, password_hash)
                VALUES (gen_random_uuid(), 'cleanup@example.invalid', 'fixture', 'unused') RETURNING id)
             INSERT INTO machines (id, owner_user_id) SELECT '{MACHINE}', id FROM owner;
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'cleanup fixture');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
             VALUES ('{LIVE}', 'live', '{MACHINE}', 'claude', '{PROJECT}', 1, 'active'),
                    ('{EXPIRED}', 'expired', '{MACHINE}', 'claude', '{PROJECT}', 2, 'active');"
        ))
        .await?;
    Ok(())
}

async fn seed_mailbox(pool: &Pool, group: &str, attachments: &Path) -> Result<()> {
    let client = pool.get().await?;
    let corpus: Value = serde_json::from_str(CORPUS)?;
    for seed in corpus["groups"][group]["seed"].as_array().unwrap() {
        let seed = seed.as_str().unwrap();
        // The Python replay's watch view is unnecessary for direct mailbox reads.
        if seed.starts_with("CREATE OR REPLACE VIEW periodic_case_mailbox AS ") {
            continue;
        }
        let sql = seed
            .replace("%(session_id)s", &format!("'{LIVE}'"))
            .replace("%(target_session_id)s", &format!("'{EXPIRED}'"))
            .replace("%(machine_id)s", &format!("'{MACHINE}'"))
            .replace(
                "%(attachments_dir)s",
                &format!(
                    "'{}'",
                    attachments.display().to_string().replace('\'', "''")
                ),
            );
        client.batch_execute(&sql).await?;
    }
    Ok(())
}

async fn mailbox_rows(pool: &Pool) -> Result<Vec<(String, bool)>> {
    Ok(pool
        .get()
        .await?
        .query(
            "SELECT content, delivered_at IS NOT NULL FROM inter_session_messages ORDER BY content",
            &[],
        )
        .await?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect())
}

async fn replay_mailbox(state: LeaseState, batch_boundary: bool) -> Result<Vec<bool>> {
    let zombie = native_entry(ZOMBIES, ZOMBIES);
    let retention = native_entry(COMMS, MAILBOX);
    let database = tokio::task::spawn_blocking(migrated_database).await??;
    let pool = Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-agent-cleanup-test".into(),
            acquire_timeout: Duration::from_secs(10),
        },
    )?);
    let home = tempfile::tempdir()?;
    seed_sessions(&pool).await?;
    pool.get()
        .await?
        .execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ($1, 1, 'synthetic')",
            &[&DEPLOYMENT],
        )
        .await?;
    let fence = WriteFence::new(DEPLOYMENT, 1);
    pool.rebind_fence(fence.clone());
    let epoch = ConfigEpoch::unpublished();
    let (config_publisher, config) = config_channel(epoch.clone());
    let family = FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::clone(&pool)),
        config,
        home: home.path().to_owned(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions: Default::default(),
    });
    let context = NativeContext {
        database_url: database.url(),
        home: home.path(),
        fence: Some(&fence),
        family: Some(&family),
        native_families: None,
        clock: None,
    };
    let zombie = (zombie.construct)(&context)?;
    let retention = (retention.construct)(&context)?;
    match state {
        LeaseState::Admitted => {}
        LeaseState::Revoked => pool.revoke_fence(),
        LeaseState::Replaced => {
            pool.get()
                .await?
                .execute(
                    "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
                    &[&DEPLOYMENT],
                )
                .await?;
        }
    }
    let attempt = AttemptContext {
        epoch,
        utc_anchor: UNIX_EPOCH + Duration::from_secs(1_800_000_000),
    };
    let cases: [(_, _, &[_]); 2] = [
        (
            ZOMBIES,
            zombie,
            &[
                ("to-expired-delivered", true),
                ("to-expired-undelivered", true),
                ("to-live-undelivered", false),
            ],
        ),
        (
            COMMS,
            retention,
            &[("aged-undelivered", false), ("fresh-delivered", true)],
        ),
    ];
    let mut outcomes = Vec::with_capacity(cases.len());
    for (group, step, expected) in cases {
        seed_mailbox(&pool, group, home.path()).await?;
        let check_batch = group == COMMS && batch_boundary;
        if check_batch {
            pool.get()
                .await?
                .batch_execute(&format!(
                    "INSERT INTO inter_session_messages
                         (id, from_session, to_session, content, sent_at, delivered_at)
                     SELECT ('50000000-0000-4000-8000-' || lpad(n::text, 12, '0'))::uuid,
                            '{LIVE}', '{EXPIRED}', 'batch-' || n, '2021-01-01', '2021-01-01'
                     FROM generate_series(1, 500) AS n ORDER BY n DESC;
                     INSERT INTO inter_session_messages
                         (id, from_session, to_session, content, sent_at, delivered_at)
                     VALUES (gen_random_uuid(), '{LIVE}', '{EXPIRED}', 'at-cutoff',
                             '2021-01-01', to_timestamp(1800000000) - interval '30 days');"
                ))
                .await?;
        }
        let before = mailbox_rows(&pool).await?;
        assert_eq!(before.len(), if check_batch { 504 } else { 3 }, "{group}");
        let (_running, stop) = watch::channel(false);
        let outcome = step.run_attempt(NativeStop(stop), Some(&attempt)).await;
        let after = mailbox_rows(&pool).await?;
        if matches!(state, LeaseState::Admitted) {
            assert!(outcome.ok, "{group}: {:?}", outcome.error);
            let actual: Vec<_> = after
                .iter()
                .map(|(name, flag)| (name.as_str(), *flag))
                .collect();
            if check_batch {
                assert_eq!(
                    actual,
                    [
                        ("aged-undelivered", false),
                        ("at-cutoff", true),
                        ("batch-500", true),
                        ("fresh-delivered", true),
                    ]
                );
            } else {
                assert_eq!(actual, expected, "{group}");
            }
        } else {
            assert_eq!(after, before, "{group}");
        }
        outcomes.push(outcome.ok);
        pool.get()
            .await?
            .batch_execute("DELETE FROM inter_session_messages")
            .await?;
    }
    Ok(outcomes)
}

#[tokio::test]
async fn agent_cleanup_replays_recorded_mailbox_effects() -> Result<()> {
    assert_eq!(
        replay_mailbox(LeaseState::Admitted, false).await?,
        [true; 2]
    );
    Ok(())
}

#[tokio::test]
async fn agent_cleanup_refuses_writes_after_local_revocation() -> Result<()> {
    assert_eq!(
        replay_mailbox(LeaseState::Revoked, false).await?,
        [false; 2]
    );
    Ok(())
}

#[tokio::test]
async fn agent_cleanup_refuses_writes_after_durable_replacement() -> Result<()> {
    assert_eq!(
        replay_mailbox(LeaseState::Replaced, false).await?,
        [false; 2]
    );
    Ok(())
}

#[tokio::test]
async fn agent_cleanup_retention_caps_the_batch_and_keeps_the_exact_cutoff() -> Result<()> {
    assert_eq!(replay_mailbox(LeaseState::Admitted, true).await?, [true; 2]);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn agent_cleanup_stopped_prompt_sweep_leaves_stale_file() -> Result<()> {
    const CHILD: &str = "GOBBY_AGENT_CLEANUP_PROMPT_TEST_ROOT";
    if let Some(root) = std::env::var_os(CHILD) {
        let root = std::path::PathBuf::from(root);
        assert_eq!(std::env::temp_dir(), root);
        let prompts = root.join("gobby-prompts");
        std::fs::create_dir(&prompts)?;
        let prompt = prompts.join("stale.txt");
        std::fs::write(&prompt, "fixture")?;
        let step = native_entry(SESSIONS, PROMPTS);
        let context = NativeContext {
            database_url: "",
            home: &root,
            fence: None,
            family: None,
            native_families: None,
            clock: None,
        };
        let attempt = AttemptContext {
            epoch: ConfigEpoch::unpublished(),
            utc_anchor: std::time::SystemTime::now() + Duration::from_secs(7200),
        };
        let sweep = (step.construct)(&context)?;
        let (_stopping, stopped) = watch::channel(true);
        sweep.run_attempt(NativeStop(stopped), Some(&attempt)).await;
        assert!(prompt.is_file());
        let (_running, running) = watch::channel(false);
        let outcome = sweep.run_attempt(NativeStop(running), Some(&attempt)).await;
        assert!(outcome.ok, "{:?}", outcome.error);
        assert!(!prompt.exists());
    } else {
        // Isolate the step's real temp-directory lookup in a child process.
        let root = tempfile::tempdir()?;
        let module = module_path!().split_once("::").unwrap().1;
        let status = std::process::Command::new(std::env::current_exe()?)
            .arg("--exact")
            .arg(format!(
                "{module}::agent_cleanup_stopped_prompt_sweep_leaves_stale_file"
            ))
            .env("TMPDIR", root.path())
            .env(CHILD, root.path())
            .status()?;
        assert!(status.success());
        assert!(root.path().join("gobby-prompts").is_dir());
        assert!(!root.path().join("gobby-prompts/stale.txt").exists());
    }
    Ok(())
}
