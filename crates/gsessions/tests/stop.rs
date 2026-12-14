mod support;

use anyhow::Result;
use chrono::{DateTime, Utc};
use gobby_sessions::stop::{acknowledge, clear, count_active_waits, get_signal, signal_stop};
use support::{MACHINE, PROJECT, SESSION, with_session};
use uuid::Uuid;

#[test]
fn stop_signal_acknowledgement_survives_repeated_requests() -> Result<()> {
    with_session("active", async |pool| {
        let requested_at =
            DateTime::parse_from_rfc3339("2026-01-01T00:00:00+00:00")?.with_timezone(&Utc);
        let acknowledged_at =
            DateTime::parse_from_rfc3339("2026-01-01T00:01:00+00:00")?.with_timezone(&Utc);
        let id = SESSION.to_string();

        assert!(get_signal(&pool, &id).await?.is_none());
        assert!(!acknowledge(&pool, &id, acknowledged_at).await?);

        let first = signal_stop(&pool, &id, "http_api", Some("first"), requested_at).await?;
        assert_eq!(first.session_id, SESSION);
        assert_eq!(first.source, "http_api");
        assert_eq!(first.reason.as_deref(), Some("first"));
        assert_eq!(first.requested_at, requested_at);
        assert_eq!(first.acknowledged_at, None);

        let pending = signal_stop(&pool, &id, "websocket", None, acknowledged_at).await?;
        assert_eq!(pending, first);
        assert!(acknowledge(&pool, &id, acknowledged_at).await?);
        assert!(!acknowledge(&pool, &id, requested_at).await?);

        let repeated = signal_stop(&pool, &id, "websocket", None, requested_at).await?;
        assert_eq!(repeated.acknowledged_at, Some(acknowledged_at));
        assert_eq!(repeated.requested_at, first.requested_at);
        assert_eq!(repeated.source, first.source);
        assert_eq!(repeated.reason, first.reason);
        assert_eq!(get_signal(&pool, &id).await?, Some(repeated));
        assert!(clear(&pool, &id).await?);
        assert!(!clear(&pool, &id).await?);
        assert!(get_signal(&pool, &id).await?.is_none());
        Ok(())
    })
}

#[test]
fn active_coordination_wait_count_matches_stop_holds() -> Result<()> {
    const ACTIVE_OWNER: Uuid = Uuid::from_u128(701);
    const PAUSED_OWNER: Uuid = Uuid::from_u128(702);
    const TERMINAL_OWNER: Uuid = Uuid::from_u128(703);
    const OTHER_WAITER: Uuid = Uuid::from_u128(704);
    const NO_WAITS: Uuid = Uuid::from_u128(705);

    with_session("active", async |pool| {
        let client = pool.get().await?;
        client
            .batch_execute(&format!(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
                 VALUES
                   ('{ACTIVE_OWNER}', 'active-owner', '{MACHINE}', 'codex', '{PROJECT}', 10, 'active'),
                   ('{PAUSED_OWNER}', 'paused-owner', '{MACHINE}', 'codex', '{PROJECT}', 11, 'paused'),
                   ('{TERMINAL_OWNER}', 'terminal-owner', '{MACHINE}', 'codex', '{PROJECT}', 12, 'completed'),
                   ('{OTHER_WAITER}', 'other-waiter', '{MACHINE}', 'codex', '{PROJECT}', 13, 'active'),
                   ('{NO_WAITS}', 'no-waits', '{MACHINE}', 'codex', '{PROJECT}', 14, 'active');
                 INSERT INTO coordination_waits
                   (id, waiter_session_id, owner_session_id, condition_key, reply, expires_at, outcome)
                 SELECT id, waiter_id::uuid, owner_id::uuid, id, true,
                        clock_timestamp() + lifetime, outcome
                 FROM (VALUES
                   ('open', '{SESSION}', '{ACTIVE_OWNER}', interval '1 day', 'waiting'),
                   ('paused', '{SESSION}', '{PAUSED_OWNER}', interval '1 day', 'waiting'),
                   ('expired', '{SESSION}', '{ACTIVE_OWNER}', interval '-1 day', 'waiting'),
                   ('resolved', '{SESSION}', '{ACTIVE_OWNER}', interval '1 day', 'replied'),
                   ('terminal', '{SESSION}', '{TERMINAL_OWNER}', interval '1 day', 'waiting'),
                   ('other', '{OTHER_WAITER}', '{ACTIVE_OWNER}', interval '1 day', 'waiting')
                 ) AS waits(id, waiter_id, owner_id, lifetime, outcome);"
            ))
            .await?;

        assert_eq!(count_active_waits(&client, SESSION).await?, 2);
        assert_eq!(count_active_waits(&client, OTHER_WAITER).await?, 1);
        assert_eq!(count_active_waits(&client, NO_WAITS).await?, 0);
        Ok(())
    })
}
