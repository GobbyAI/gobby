mod support;

use anyhow::Result;
use chrono::{DateTime, Utc};
use gobby_sessions::stop::{acknowledge, clear, get_signal, signal_stop};
use support::{SESSION, with_session};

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
