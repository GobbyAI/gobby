//! An admitted renewal's handshake and the capability_expired notice (rulings R17, R20, R31):
//! the renewed grant outlives the expired token, and a renewal whose issuance is refused leaves
//! one notice for the run's parent while the seat keeps its 403.

use anyhow::{Result, bail};
use axum::http::StatusCode;
use gobby_core::admission::AgentClaims;
use gobby_core::grant::{PostgresCapability, PrincipalKind};
use gobby_runtime::notice::{CapabilityExpiryNotice, HubNotice};
use serde_json::{Value, json};
use uuid::Uuid;

use super::common::{TestDb, database_case, pool};
use super::handshake_managed::{
    Seat, granted, issue_first, redacted, renewal_handshake, run_claims, seat,
};

/// Every message row, oldest first, in the shape of the Python-generated notice vector.
pub(super) async fn notices(db: &TestDb) -> Result<Vec<Value>> {
    let rows = db
        .admin()
        .query(
            &format!(
                "SELECT jsonb_build_object( \
                     'columns', ARRAY(SELECT jsonb_object_keys(to_jsonb(m)) COLLATE \"C\" ORDER BY 1), \
                     'content', m.content, \
                     'delivered_at_is_null', m.delivered_at IS NULL, \
                     'from_session', m.from_session, \
                     'id', m.id, \
                     'message_type', m.message_type, \
                     'metadata_json', m.metadata_json::text, \
                     'priority', m.priority, \
                     'to_session', m.to_session)::text \
                 FROM \"{}\".inter_session_messages m ORDER BY m.sent_at, m.id",
                db.schema
            ),
            &[],
        )
        .await?;
    rows.iter()
        .map(|row| Ok(serde_json::from_str(&row.try_get::<_, String>(0)?)?))
        .collect()
}

/// A seat holding generation 1 whose run then ended, so every rotation is refused.
async fn ended_seat(db: &TestDb) -> Result<Seat> {
    let seat = seat(db).await?;
    issue_first(db, &seat).await?;
    db.admin()
        .execute(
            &format!(
                "UPDATE \"{}\".agent_runs SET status = 'success' WHERE id = $1",
                db.schema
            ),
            &[&seat.run],
        )
        .await?;
    Ok(seat)
}

/// The status and body of `claims`' renewal.
async fn renew(seat: &Seat, claims: &AgentClaims) -> (StatusCode, Value) {
    let (status, _, body) = renewal_handshake(&seat.family, claims, None).await;
    (status, redacted(&body))
}

fn issuance_refused() -> (StatusCode, Value) {
    (
        StatusCode::FORBIDDEN,
        json!({
            "code": "credential_issuance_failed",
            "error": "credential_issuance_failed",
            "message": "credential issuance failed",
        }),
    )
}

/// The renewed grant is bounded by the hour and the credential alone. The token's own expiry,
/// already past, would leave it one second (runtime_handshake.py:183-186).
#[tokio::test]
async fn renewed_grant_outlives_the_expired_token() -> Result<()> {
    database_case(async |db| {
        let seat = seat(db).await?;
        issue_first(db, &seat).await?;
        let claims = run_claims(&seat, -60);

        let answer = renewal_handshake(&seat.family, &claims, None).await;
        assert_eq!(
            answer.0,
            StatusCode::OK,
            "the renewal, code {}",
            answer.2["code"]
        );
        let grant = granted(&seat, &answer)?;
        assert_eq!(
            (grant.principal.kind, &grant.principal.execution_id),
            (PrincipalKind::AgentRun, &Some(seat.run.to_string())),
            "the grant is the seat's own run's"
        );
        let PostgresCapability::Direct { valid_until, .. } = &grant.capabilities.postgres else {
            bail!("a managed grant issues PostgresDirect");
        };
        assert_eq!(
            grant.expires_at - grant.issued_at,
            3600.min(valid_until - grant.issued_at)
        );
        assert!(
            grant.expires_at - grant.issued_at > 60,
            "the grant is usable, not bounded by the expired token"
        );
        assert_eq!(notices(db).await?, Vec::<Value>::new(), "no notice");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn renewal_issuance_refusal_writes_one_notice() -> Result<()> {
    database_case(async |db| {
        let seat = ended_seat(db).await?;
        let claims = run_claims(&seat, -60);

        // A body that names another machine is refused before issuance and reports nothing.
        let foreign = json!({
            "machine_id": Uuid::new_v4().to_string(),
            "project_id": claims.project_id,
        });
        let (status, _, body) = renewal_handshake(&seat.family, &claims, Some(foreign)).await;
        assert_eq!(
            (status, &body["code"], notices(db).await?.len()),
            (StatusCode::FORBIDDEN, &json!("claims_mismatch"), 0)
        );

        assert_eq!(renew(&seat, &claims).await, issuance_refused());
        let rows = notices(db).await?;
        let contents: Vec<&Value> = rows.iter().map(|row| &row["content"]).collect();
        assert_eq!(
            contents,
            [&json!(format!(
                "Managed capability for run {} expired at {} and could not be renewed; this seat \
                 cannot refresh its Gobby access.",
                seat.run, claims.exp
            ))]
        );
        Ok(())
    })
    .await
}

/// The notice is keyed by the token's expiry: the same expired token reports once, and a later
/// token reports again.
#[tokio::test]
async fn repeat_failure_adds_no_row() -> Result<()> {
    database_case(async |db| {
        let seat = ended_seat(db).await?;
        let claims = run_claims(&seat, -60);
        let later = AgentClaims {
            exp: claims.exp + 1,
            ..claims.clone()
        };

        let mut rows = Vec::new();
        for presented in [&claims, &claims, &later] {
            assert_eq!(renew(&seat, presented).await, issuance_refused());
            rows.push(notices(db).await?.len());
        }
        assert_eq!(rows, [1, 1, 2]);
        Ok(())
    })
    .await
}

/// `agent_runs.parent_session_id` is NOT NULL, so a run with no parent is one that does not
/// exist. Claims with no run report nothing either. The seat's own run is the control.
#[tokio::test]
async fn no_parent_no_row() -> Result<()> {
    database_case(async |db| {
        let seat = seat(db).await?;
        let notice = HubNotice::new(pool(&db.url)?);
        let claims = run_claims(&seat, -60);

        let mut rows = Vec::new();
        for agent_run_id in [None, Some(Uuid::new_v4()), Some(seat.run)] {
            let claims = AgentClaims {
                agent_run_id: agent_run_id.map(|run| run.to_string()),
                ..claims.clone()
            };
            notice.report(&claims).await;
            rows.push(notices(db).await?.len());
        }
        assert_eq!(rows, [0, 0, 1], "no run, an unknown run, the seat's run");
        Ok(())
    })
    .await
}

/// A notice that cannot be written leaves the seat's refusal as it was. The table is moved away
/// for one renewal and back for the next, which shows that the first one had a notice to write.
#[tokio::test]
async fn failed_notice_insert_keeps_403() -> Result<()> {
    database_case(async |db| {
        let seat = ended_seat(db).await?;
        let claims = run_claims(&seat, -60);
        let rename = async |from: &str, to: &str| {
            db.admin()
                .batch_execute(&format!(
                    "ALTER TABLE \"{}\".{from} RENAME TO {to}",
                    db.schema
                ))
                .await
        };

        rename("inter_session_messages", "messages_away").await?;
        assert_eq!(renew(&seat, &claims).await, issuance_refused());

        rename("messages_away", "inter_session_messages").await?;
        assert_eq!(notices(db).await?.len(), 0, "the failed write left no row");
        assert_eq!(renew(&seat, &claims).await, issuance_refused());
        assert_eq!(notices(db).await?.len(), 1, "the next one is written");
        Ok(())
    })
    .await
}
