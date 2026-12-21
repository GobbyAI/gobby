//! The two compare-and-set idlings a live wake uses, at parity with Python's
//! `_field_update.py` conditions.

use std::sync::{Arc, Mutex};

use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_sessions::events::StatusEffects;
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::wake_idle::{idle_prompt, idle_restart_stale};

mod support;

use support::{SESSION, with_session};

/// The fixture's last update and last activity, before any write.
const AT: &str = "2026-01-01T00:00:00Z";

#[derive(Clone, Default)]
struct Sent(Arc<Mutex<Vec<StatusEffects>>>);

impl Sent {
    fn sink(&self) -> StatusSink {
        let sent = Arc::clone(&self.0);
        Arc::new(move |effects| sent.lock().unwrap().push(effects))
    }

    fn take(&self) -> Vec<StatusEffects> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

fn at() -> DateTime<Utc> {
    AT.parse().unwrap()
}

/// Pins the fixture row's clocks, so each case knows the horizon it sits against.
async fn pin(pool: &Pool, updated_at: DateTime<Utc>, last_activity: DateTime<Utc>) -> Result<()> {
    pool.transaction(None, async |tx| -> Result<(), TransactionError> {
        tx.execute(
            "UPDATE sessions SET updated_at = $2, last_activity = $3 WHERE id = $1",
            &[&SESSION, &updated_at, &last_activity],
        )
        .await?;
        Ok(())
    })
    .await?;
    Ok(())
}

/// The row's status, last update and last activity.
async fn row(pool: &Pool) -> Result<(String, DateTime<Utc>, DateTime<Utc>)> {
    Ok(pool
        .transaction(None, async |tx| -> Result<_, TransactionError> {
            let row = tx
                .query_one(
                    "SELECT status, updated_at, last_activity FROM sessions WHERE id = $1",
                    &[&SESSION],
                )
                .await?;
            Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?))
        })
        .await?)
}

async fn restart(
    pool: &Pool,
    observed: DateTime<Utc>,
    horizon: DateTime<Utc>,
    sent: &Sent,
) -> Result<bool> {
    let sink = sent.sink();
    Ok(pool
        .transaction(None, async |tx| {
            idle_restart_stale(tx, SESSION, observed, horizon.timestamp_millis(), &sink).await
        })
        .await?)
}

async fn prompt(pool: &Pool, observed: DateTime<Utc>, sent: &Sent) -> Result<bool> {
    let sink = sent.sink();
    Ok(pool
        .transaction(None, async |tx| {
            idle_prompt(tx, SESSION, observed, &sink).await
        })
        .await?)
}

/// One idling: the row reads idle with a fresh update, its last activity unchanged, and the
/// commit sent exactly one effect, an idle transition for this session.
async fn assert_idled(pool: &Pool, sent: &Sent, last_activity: DateTime<Utc>) -> Result<()> {
    let (status, updated_at, activity) = row(pool).await?;
    assert_eq!(status, "idle");
    assert!(updated_at > at(), "the idling stamps a fresh update");
    assert_eq!(
        activity, last_activity,
        "the idling leaves last_activity alone"
    );
    let effects = sent.take();
    assert_eq!(effects.len(), 1, "one effect per idling");
    assert_eq!(effects[0].session_id, SESSION);
    assert_eq!(effects[0].event, "session_updated");
    let transition = effects[0].transition.as_ref().expect("a transition");
    assert_eq!(transition.status, "idle");
    Ok(())
}

/// A refusal: the row is exactly as pinned and nothing was sent.
async fn assert_unchanged(
    pool: &Pool,
    sent: &Sent,
    status: &str,
    updated_at: DateTime<Utc>,
) -> Result<()> {
    let (now_status, now_updated, _) = row(pool).await?;
    assert_eq!(now_status, status);
    assert_eq!(now_updated, updated_at);
    assert!(sent.take().is_empty(), "a refused idling sends nothing");
    Ok(())
}

#[test]
fn restart_stale_idles_a_row_at_or_before_the_horizon() -> Result<()> {
    with_session("active", async |pool| {
        let sent = Sent::default();
        let activity = at() - Duration::seconds(5);
        pin(&pool, at(), activity).await?;
        assert!(restart(&pool, at(), at(), &sent).await?);
        assert_idled(&pool, &sent, activity).await
    })
}

#[test]
fn restart_stale_refuses_every_condition_python_checks() -> Result<()> {
    // Each case pins (status, updated_at, last_activity), then passes (observed, horizon).
    let later = at() + Duration::milliseconds(1);
    let cases = [
        ("idle", at(), at(), at(), at(), "not active"),
        ("active", at(), at(), later, later, "updated_at moved"),
        (
            "active",
            later,
            at(),
            later,
            at(),
            "updated_at after the horizon",
        ),
        (
            "active",
            at(),
            later,
            at(),
            at(),
            "last_activity after the horizon",
        ),
    ];
    for (status, updated_at, last_activity, observed, horizon, case) in cases {
        with_session(status, async |pool| {
            let sent = Sent::default();
            pin(&pool, updated_at, last_activity).await?;
            assert!(!restart(&pool, observed, horizon, &sent).await?, "{case}");
            assert_unchanged(&pool, &sent, status, updated_at).await
        })?;
    }
    Ok(())
}

#[test]
fn restart_stale_compares_whole_milliseconds() -> Result<()> {
    // 0.9 ms past the horizon floors to the horizon's millisecond, as Python's FLOOR does.
    with_session("active", async |pool| {
        let sent = Sent::default();
        let inside = at() + Duration::microseconds(900);
        pin(&pool, inside, inside).await?;
        assert!(restart(&pool, inside, at(), &sent).await?);
        assert_idled(&pool, &sent, inside).await
    })
}

#[test]
fn idle_prompt_idles_an_unchanged_active_row() -> Result<()> {
    with_session("active", async |pool| {
        let sent = Sent::default();
        // No horizon applies: a row active a moment ago still idles.
        let recent = Utc::now();
        pin(&pool, at(), recent).await?;
        assert!(prompt(&pool, at(), &sent).await?);
        assert_idled(&pool, &sent, recent).await
    })
}

#[test]
fn idle_prompt_refuses_a_moved_or_inactive_row() -> Result<()> {
    let later = at() + Duration::milliseconds(1);
    let cases = [
        ("paused", at(), "not active"),
        ("active", later, "updated_at moved"),
    ];
    for (status, observed, case) in cases {
        with_session(status, async |pool| {
            let sent = Sent::default();
            pin(&pool, at(), at()).await?;
            assert!(!prompt(&pool, observed, &sent).await?, "{case}");
            assert_unchanged(&pool, &sent, status, at()).await
        })?;
    }
    Ok(())
}

#[test]
fn a_rolled_back_idling_sends_nothing() -> Result<()> {
    with_session("active", async |pool| {
        let sent = Sent::default();
        pin(&pool, at(), at()).await?;
        let sink = sent.sink();
        let undone = pool
            .transaction(None, async |tx| -> Result<()> {
                assert!(idle_prompt(tx, SESSION, at(), &sink).await?);
                Err(anyhow::anyhow!("roll back"))
            })
            .await;
        assert!(undone.is_err());
        assert_unchanged(&pool, &sent, "active", at()).await
    })
}
