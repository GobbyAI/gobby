//! The liveness monitor's guarded expiries against Python's `expire_if_active` and
//! `expire_if_paused_terminal_exited` (`storage/sessions/_field_update.py:259-368`).

use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Duration, Utc};
use gobby_core::postgres_pool::Pool;
use gobby_sessions::events::StatusEffects;
use gobby_sessions::guarded_expiry::{expire_if_active, expire_if_paused_terminal_exited};
use gobby_sessions::model::TERMINAL_OWNER_STATUSES;
use gobby_sessions::mutate::StatusSink;
use serde_json::{Value, json};
use uuid::Uuid;

mod support;

use support::{MACHINE, MARKER, PROJECT, SESSION, with_session};

const TERMINAL: Uuid = Uuid::from_u128(0x3200_0000_0000_4000_8000_0000_0000_0021);
const OTHER_TERMINAL: Uuid = Uuid::from_u128(0x3200_0000_0000_4000_8000_0000_0000_0022);
const OTHER_PROJECT: Uuid = Uuid::from_u128(0x3200_0000_0000_4000_8000_0000_0000_0023);
const OTHER_MACHINE: Uuid = Uuid::from_u128(0x3200_0000_0000_4000_8000_0000_0000_0024);
const EPOCH: &str = "epoch-exited";

/// The effects sent after each commit.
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

async fn exec(pool: &Pool, sql: &str) -> Result<()> {
    pool.get().await?.batch_execute(sql).await?;
    Ok(())
}

/// Set the status, drop the fixture's seeded marker and return the row's `updated_at`.
async fn prepare(pool: &Pool, status: &str) -> Result<DateTime<Utc>> {
    let client = pool.get().await?;
    client
        .execute(
            "UPDATE session_variables SET variables = '{\"keep\": true}' WHERE session_id = $1",
            &[&SESSION],
        )
        .await?;
    let row = client
        .query_one(
            "UPDATE sessions SET status = $2, updated_at = NOW() - INTERVAL '10 minutes'
             WHERE id = $1 RETURNING updated_at",
            &[&SESSION, &status],
        )
        .await?;
    Ok(row.get(0))
}

async fn status(pool: &Pool) -> Result<String> {
    let row = pool
        .get()
        .await?
        .query_one("SELECT status FROM sessions WHERE id = $1", &[&SESSION])
        .await?;
    Ok(row.get(0))
}

async fn variables(pool: &Pool) -> Result<Value> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT variables FROM session_variables WHERE session_id = $1",
            &[&SESSION],
        )
        .await?;
    Ok(row.get(0))
}

/// Bind the session's context to `terminal` and add the terminal rows the case needs.
async fn bind(pool: &Pool, terminal: Uuid, rows: &str) -> Result<()> {
    exec(
        pool,
        &format!(
            "UPDATE sessions SET terminal_context = jsonb_build_object('gobby_terminal_id', '{terminal}')
             WHERE id = '{SESSION}';
             DELETE FROM terminals;
             {rows}"
        ),
    )
    .await
}

fn terminal(
    id: Uuid,
    backend: &str,
    state: &str,
    project: Uuid,
    session: &str,
    epoch: &str,
) -> String {
    let (locator, key) = if state == "live" {
        (
            format!("'{{\"pane\": \"loc-{id}\"}}'"),
            format!("'key-{id}'"),
        )
    } else {
        ("NULL".to_owned(), "NULL".to_owned())
    };
    format!(
        "INSERT INTO terminals (id, backend, ownership, state, machine_id, project_id, spawn_key,
             session_id, host_epoch, locator, locator_key)
         VALUES ('{id}', '{backend}', 'gobby', '{state}', '{MACHINE}', '{project}', 'spawn-{id}',
                 {session}, {epoch}, {locator}, {key});"
    )
}

fn exited_native() -> String {
    terminal(
        TERMINAL,
        "native",
        "exited",
        PROJECT,
        "NULL",
        &format!("'{EPOCH}'"),
    )
}

/// One expiry's effects: `session_expired` and the transition to `expired`.
fn assert_expired_effects(sent: &[StatusEffects], at: &str) -> Result<()> {
    ensure!(sent.len() == 1, "{at}: one dispatch expected, got {sent:?}");
    let effects = &sent[0];
    ensure!(
        effects.session_id == SESSION && effects.project_id == PROJECT,
        "{at}: {effects:?}"
    );
    ensure!(
        effects.event == "session_expired",
        "{at}: event {:?}",
        effects.event
    );
    let transition = effects.transition.as_ref().context("transition")?;
    ensure!(
        transition.status == "expired",
        "{at}: transition {transition:?}"
    );
    Ok(())
}

#[test]
fn expire_if_active_expires_every_live_status() -> Result<()> {
    with_session("active", async |pool| {
        let sent = Sent::default();
        for live in TERMINAL_OWNER_STATUSES {
            let observed = prepare(&pool, live).await?;
            let row = expire_if_active(&pool, SESSION, MACHINE, observed, &sent.sink()).await?;
            let row = row.with_context(|| format!("{live}: expected the expired row"))?;
            ensure!(
                row.status.as_deref() == Some("expired"),
                "{live}: {:?}",
                row.status
            );
            ensure!(status(&pool).await? == "expired", "{live}: stored status");
            assert_expired_effects(&sent.take(), live)?;
        }
        Ok(())
    })
}

#[test]
fn expire_if_active_spares_a_session_that_moved_on() -> Result<()> {
    with_session("active", async |pool| {
        let sent = Sent::default();
        let observed = prepare(&pool, "active").await?;
        let cases = [
            (
                "stale observation",
                MACHINE,
                observed - Duration::seconds(1),
            ),
            ("other machine", OTHER_MACHINE, observed),
        ];
        for (case, machine, seen) in cases {
            let row = expire_if_active(&pool, SESSION, machine, seen, &sent.sink()).await?;
            ensure!(row.is_none(), "{case}: spared, got {row:?}");
            ensure!(status(&pool).await? == "active", "{case}: stored status");
        }
        for dead in ["expired", "completed", "deleted"] {
            let observed = prepare(&pool, dead).await?;
            let row = expire_if_active(&pool, SESSION, MACHINE, observed, &sent.sink()).await?;
            ensure!(row.is_none(), "{dead}: spared, got {row:?}");
            ensure!(status(&pool).await? == dead, "{dead}: stored status");
        }
        ensure!(sent.take().is_empty(), "no dispatch for a spared session");
        Ok(())
    })
}

#[test]
fn paused_terminal_exit_expires_contested_unless_the_epoch_matches() -> Result<()> {
    with_session("paused", async |pool| {
        let sent = Sent::default();
        let unknown = terminal(TERMINAL, "native", "exited", PROJECT, "NULL", "NULL");
        let cases = [
            ("paused", None, exited_native(), true),
            ("paused", Some(""), exited_native(), true),
            ("waiting", Some("epoch-other"), exited_native(), true),
            ("waiting", Some(EPOCH), unknown, true),
            ("idle", Some(EPOCH), exited_native(), false),
        ];
        for (from, live_epoch, rows, contested) in cases {
            let observed = prepare(&pool, from).await?;
            bind(&pool, TERMINAL, &rows).await?;
            let row = expire_if_paused_terminal_exited(
                &pool,
                SESSION,
                TERMINAL,
                MACHINE,
                observed,
                live_epoch,
                &sent.sink(),
            )
            .await?;
            let at = format!("{from} under {live_epoch:?}");
            let row = row.with_context(|| format!("{at}: expected the expired row"))?;
            ensure!(
                row.status.as_deref() == Some("expired"),
                "{at}: {:?}",
                row.status
            );
            ensure!(status(&pool).await? == "expired", "{at}: stored status");
            assert_expired_effects(&sent.take(), &at)?;
            let stored = variables(&pool).await?;
            ensure!(
                stored["keep"] == json!(true),
                "{at}: other variables kept: {stored}"
            );
            let marker = &stored[MARKER];
            if contested {
                ensure!(
                    marker["cause"] == json!("terminal_drain"),
                    "{at}: marker {marker}"
                );
                ensure!(
                    marker["created_at"].is_string(),
                    "{at}: marker stamp {marker}"
                );
            } else {
                ensure!(
                    marker.is_null(),
                    "{at}: no marker for a proven close, got {marker}"
                );
            }
        }
        Ok(())
    })
}

#[test]
fn paused_terminal_exit_spares_unproven_closes() -> Result<()> {
    with_session("paused", async |pool| {
        let sent = Sent::default();
        exec(
            &pool,
            &format!(
                "INSERT INTO projects (id, name) VALUES ('{OTHER_PROJECT}', 'other-project');"
            ),
        )
        .await?;
        let session = format!("'{SESSION}'");
        let epoch = format!("'{EPOCH}'");
        // A pending terminal has no identity yet, so no epoch.
        let holder = |state, epoch: &str| {
            terminal(OTHER_TERMINAL, "native", state, PROJECT, &session, epoch)
        };
        let cases: [(&str, &str, Uuid, String); 7] = [
            ("active session", "active", TERMINAL, exited_native()),
            (
                "terminal still live",
                "paused",
                TERMINAL,
                terminal(TERMINAL, "native", "live", PROJECT, "NULL", &epoch),
            ),
            ("no terminal row", "paused", TERMINAL, String::new()),
            (
                "terminal in another project",
                "paused",
                TERMINAL,
                terminal(TERMINAL, "native", "exited", OTHER_PROJECT, "NULL", &epoch),
            ),
            (
                "context names another terminal",
                "paused",
                OTHER_TERMINAL,
                exited_native(),
            ),
            (
                "session holds a pending terminal",
                "paused",
                TERMINAL,
                exited_native() + &holder("pending", "NULL"),
            ),
            (
                "session holds a live terminal",
                "waiting",
                TERMINAL,
                exited_native() + &holder("live", &epoch),
            ),
        ];
        for (case, from, bound, rows) in cases {
            let observed = prepare(&pool, from).await?;
            bind(&pool, bound, &rows).await?;
            let row = expire_if_paused_terminal_exited(
                &pool,
                SESSION,
                TERMINAL,
                MACHINE,
                observed,
                None,
                &sent.sink(),
            )
            .await?;
            ensure!(row.is_none(), "{case}: spared, got {row:?}");
            ensure!(status(&pool).await? == from, "{case}: stored status");
            ensure!(
                variables(&pool).await?.get(MARKER).is_none(),
                "{case}: no marker"
            );
        }
        let observed = prepare(&pool, "paused").await?;
        bind(&pool, TERMINAL, &exited_native()).await?;
        let stale = observed - Duration::seconds(1);
        for (case, machine, seen) in [
            ("stale observation", MACHINE, stale),
            ("other machine", OTHER_MACHINE, observed),
        ] {
            let row = expire_if_paused_terminal_exited(
                &pool,
                SESSION,
                TERMINAL,
                machine,
                seen,
                None,
                &sent.sink(),
            )
            .await?;
            ensure!(row.is_none(), "{case}: spared, got {row:?}");
            ensure!(status(&pool).await? == "paused", "{case}: stored status");
        }
        ensure!(sent.take().is_empty(), "no dispatch for a spared session");
        Ok(())
    })
}
