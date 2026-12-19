//! The hub-backed session activity port of the task claim tools.
//!
//! Python's rule: `update_status_from_activity`
//! (src/gobby/storage/sessions/_field_update.py:186-223). Coordinator rulings 32194f9f and
//! 445eaa37 narrow it: the write stays in the caller's project, and only a session that is
//! active afterwards counts as confirmed.
//!
//! A port that always refuses would satisfy every refusal, so each of those tests also expects
//! a confirmation from the same fixture.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::write_fence::WriteFence;
use gobby_daemon::task_session_activity::HubSessionActivity;
use gobby_sessions::events::StatusEffects;
use gobby_sessions::mutate::StatusSink;
use gobby_tasks::write::claims::SessionActivity;
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use uuid::Uuid;

const PROJECT: Uuid = Uuid::from_u128(0x10000000_0000_4000_8000_000000026962);
const OTHER_PROJECT: Uuid = Uuid::from_u128(0x10000000_0000_4000_8000_000000026963);
const MACHINE: Uuid = Uuid::from_u128(0x20000000_0000_4000_8000_000000026962);
const OTHER_MACHINE: Uuid = Uuid::from_u128(0x20000000_0000_4000_8000_000000026963);
const FENCE: &str = "task-session-activity-test";
const APPLICATION: &str = "gobby-gdaemon-session-activity-test";

struct Fixture {
    database: RunDatabase,
    pool: Arc<Pool>,
    activity: Arc<HubSessionActivity>,
    effects: Arc<Mutex<Vec<StatusEffects>>>,
}

impl Fixture {
    async fn open() -> Result<Self> {
        tokio::task::spawn_blocking(Self::prepare).await?
    }

    fn prepare() -> Result<Self> {
        let database =
            crate::fixture_database::ready_database().context("isolated session activity hub")?;
        let mut db = connect_readwrite_without_grant(database.url())?;
        db.batch_execute(&format!(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ('{FENCE}', 1, 'fixture');
             WITH owner AS (
                INSERT INTO users (id, email, name, password_hash)
                VALUES (gen_random_uuid(), 'activity@example.invalid', 'activity', 'unused')
                RETURNING id
             )
             INSERT INTO machines (id, owner_user_id)
             SELECT machine::uuid, id
             FROM owner, (VALUES ('{MACHINE}'), ('{OTHER_MACHINE}')) m(machine);
             INSERT INTO projects (id, name)
             VALUES ('{PROJECT}', 'session-activity'), ('{OTHER_PROJECT}', 'elsewhere')"
        ))?;
        drop(db);
        let pool = fenced_pool(&database, 1)?;
        let effects = Arc::new(Mutex::new(Vec::new()));
        let activity = Arc::new(HubSessionActivity::new(
            Arc::clone(&pool),
            recording_sink(&effects),
            MACHINE,
        ));
        Ok(Self {
            database,
            pool,
            activity,
            effects,
        })
    }

    /// A terminal session of `PROJECT`, last written `age_hours` ago.
    async fn session(&self, status: &str, age_hours: i32) -> Result<Uuid> {
        self.session_of(MACHINE, "terminal", status, age_hours)
            .await
    }

    async fn session_of(
        &self,
        machine: Uuid,
        session_type: &str,
        status: &str,
        age_hours: i32,
    ) -> Result<Uuid> {
        let id = Uuid::new_v4();
        self.pool
            .get()
            .await?
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                                       session_type, status, transcript_processed,
                                       updated_at, last_activity)
                 VALUES ($1, $2, $3, 'test', $4, (SELECT count(*) + 1 FROM sessions),
                         $7, $5, TRUE,
                         now() - make_interval(hours => $6), now() - make_interval(hours => $6))",
                &[
                    &id,
                    &id.to_string(),
                    &machine,
                    &PROJECT,
                    &status,
                    &age_hours,
                    &session_type,
                ],
            )
            .await?;
        Ok(id)
    }

    async fn row(&self, session: Uuid) -> Result<Value> {
        Ok(self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT to_jsonb(s) FROM sessions s WHERE id = $1",
                &[&session],
            )
            .await?
            .try_get(0)?)
    }

    /// Confirms `session` in `project`, expecting a refusal that leaves the row as it was.
    async fn assert_refused(&self, session: Uuid, project: Uuid) -> Result<()> {
        let before = self.row(session).await?;
        self.effects.lock().expect("status effects").clear();
        assert!(!self.activity.confirm(session, project).await);
        assert_eq!(self.row(session).await?, before);
        assert!(self.effects.lock().expect("status effects").is_empty());
        Ok(())
    }
}

fn recording_sink(effects: &Arc<Mutex<Vec<StatusEffects>>>) -> StatusSink {
    let effects = Arc::clone(effects);
    Arc::new(move |effect| effects.lock().expect("status effects").push(effect))
}

fn fenced_pool(database: &RunDatabase, epoch: i64) -> Result<Arc<Pool>> {
    Ok(Arc::new(
        Pool::build(
            database.url(),
            PoolSettings {
                max_size: 3,
                application_name: APPLICATION.into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?
        .with_fence(WriteFence::new(FENCE, epoch)),
    ))
}

/// Whether a pooled statement waits on a lock within ten seconds. Read on a direct connection:
/// the pool's role may not see another backend's wait.
fn waits_on_a_lock(url: &str) -> Result<bool> {
    let mut observer = connect_readwrite_without_grant(url)?;
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(10) {
        let waiting = observer
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                 WHERE datname = current_database() AND application_name = $1
                   AND wait_event_type = 'Lock')",
                &[&APPLICATION],
            )?
            .try_get(0)?;
        if waiting {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(false)
}

/// The answer follows the commit: a connection outside the pool already reads the write.
#[tokio::test]
async fn a_live_or_recently_expired_session_becomes_active() -> Result<()> {
    let hub = Fixture::open().await?;
    for status in ["active", "paused", "awaiting_handoff", "expired"] {
        let session = hub.session(status, 23).await?;
        let before = hub.row(session).await?;
        hub.effects.lock().expect("status effects").clear();

        assert!(hub.activity.confirm(session, PROJECT).await, "{status}");

        let url = hub.database.url().to_owned();
        let (stored, processed, recent) =
            tokio::task::spawn_blocking(move || -> Result<(String, bool, bool)> {
                let row = connect_readwrite_without_grant(&url)?.query_one(
                    "SELECT status, transcript_processed,
                            last_activity = updated_at AND updated_at > now() - interval '1 hour'
                     FROM sessions WHERE id = $1",
                    &[&session],
                )?;
                Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?))
            })
            .await??;
        assert_eq!(
            (stored.as_str(), processed, recent),
            ("active", false, true),
            "{status}"
        );

        let mut expected = before;
        let after = hub.row(session).await?;
        for field in [
            "status",
            "transcript_processed",
            "updated_at",
            "last_activity",
        ] {
            expected[field] = after[field].clone();
        }
        assert_eq!(after, expected, "{status}: only the activity fields change");

        let effects = hub.effects.lock().expect("status effects");
        let [effect] = effects.as_slice() else {
            panic!("{status}: expected one session effect, got {effects:?}");
        };
        assert_eq!(
            (effect.session_id, effect.project_id, effect.event),
            (session, PROJECT, "session_updated"),
            "{status}"
        );
        assert_eq!(effect.transition.is_some(), status != "active", "{status}");
    }
    Ok(())
}

/// Ruling 445eaa37: Python returns the unchanged row, which its caller counts as confirmed.
#[tokio::test]
async fn a_session_past_the_revival_horizon_is_refused() -> Result<()> {
    let hub = Fixture::open().await?;
    let recent = hub.session("expired", 23).await?;
    let stale = hub.session("expired", 25).await?;

    hub.assert_refused(stale, PROJECT).await?;
    assert!(hub.activity.confirm(recent, PROJECT).await);
    Ok(())
}

/// Python has no machine check, and its horizon covers terminal sessions only.
#[tokio::test]
async fn another_machine_or_an_old_web_chat_is_confirmed() -> Result<()> {
    let hub = Fixture::open().await?;
    let elsewhere = hub
        .session_of(OTHER_MACHINE, "terminal", "paused", 1)
        .await?;
    let web_chat = hub.session_of(MACHINE, "web_chat", "expired", 25).await?;

    for (kind, session) in [("another machine", elsewhere), ("web chat", web_chat)] {
        assert!(hub.activity.confirm(session, PROJECT).await, "{kind}");
        assert_eq!(hub.row(session).await?["status"], "active", "{kind}");
    }
    Ok(())
}

#[tokio::test]
async fn a_session_of_another_project_is_refused() -> Result<()> {
    let hub = Fixture::open().await?;
    for status in ["active", "paused", "expired"] {
        let session = hub.session(status, 1).await?;
        hub.assert_refused(session, OTHER_PROJECT).await?;
        assert!(hub.activity.confirm(session, PROJECT).await, "{status}");
    }
    Ok(())
}

#[tokio::test]
async fn a_deleted_or_missing_session_is_refused() -> Result<()> {
    let hub = Fixture::open().await?;
    let present = hub.session("paused", 1).await?;
    let deleted = hub.session("deleted", 1).await?;

    hub.assert_refused(deleted, PROJECT).await?;
    assert!(!hub.activity.confirm(Uuid::new_v4(), PROJECT).await);
    assert!(hub.activity.confirm(present, PROJECT).await);
    Ok(())
}

/// The project is read under the row lock, so a move that commits first wins.
#[tokio::test]
async fn a_session_moved_while_the_confirmation_waits_is_refused() -> Result<()> {
    let hub = Fixture::open().await?;
    let session = hub.session("paused", 1).await?;
    assert!(hub.activity.confirm(session, PROJECT).await);
    hub.effects.lock().expect("status effects").clear();

    let mut mover = hub.pool.get().await?;
    let moving = mover.transaction().await?;
    moving
        .execute(
            "UPDATE sessions SET project_id = $2, status = 'paused' WHERE id = $1",
            &[&session, &OTHER_PROJECT],
        )
        .await?;
    let activity = Arc::clone(&hub.activity);
    let confirmation = tokio::spawn(async move { activity.confirm(session, PROJECT).await });
    let url = hub.database.url().to_owned();
    let waited = tokio::task::spawn_blocking(move || waits_on_a_lock(&url)).await??;
    assert!(waited, "the confirmation never waited for the row lock");
    moving.commit().await?;
    drop(mover);

    assert!(!confirmation.await?);
    let row = hub.row(session).await?;
    assert_eq!(
        (&row["project_id"], &row["status"]),
        (&json!(OTHER_PROJECT), &json!("paused"))
    );
    assert!(hub.effects.lock().expect("status effects").is_empty());
    Ok(())
}

/// A write the hub refuses is not a confirmation.
#[tokio::test]
async fn a_failed_write_is_refused() -> Result<()> {
    let hub = Fixture::open().await?;
    let session = hub.session("paused", 1).await?;
    let before = hub.row(session).await?;

    let superseded = HubSessionActivity::new(
        fenced_pool(&hub.database, 2)?,
        recording_sink(&hub.effects),
        MACHINE,
    );
    assert!(!superseded.confirm(session, PROJECT).await);
    assert_eq!(hub.row(session).await?, before);
    assert!(hub.effects.lock().expect("status effects").is_empty());
    assert!(hub.activity.confirm(session, PROJECT).await);
    Ok(())
}
