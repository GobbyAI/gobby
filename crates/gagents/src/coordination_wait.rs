//! Dormant storage and delivery for cross-session coordination waits.

pub mod tools;
pub mod worker;

use std::fmt;

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_sessions::{
    model::TERMINAL_OWNER_STATUSES,
    store::{RowLock, SessionSelector, session_rows},
};
use serde_json::json;
use tokio_postgres::Row;
use uuid::Uuid;

const READ_COMMITTED: &str = "SET TRANSACTION ISOLATION LEVEL READ COMMITTED";

#[derive(Clone, Copy, Debug)]
pub enum WaitCondition<'a> {
    Key(&'a str),
    Statuses(&'a [&'a str]),
    Reply,
    Background(&'a str),
}

#[derive(Clone, Copy, Debug)]
pub struct WaitRequest<'a> {
    pub waiter: Uuid,
    pub owner: Uuid,
    pub condition: WaitCondition<'a>,
    pub timeout_seconds: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitOutcome {
    Waiting,
    Released,
    Replied,
    StatusMatched,
    OwnerEnded,
    Cancelled,
    Timeout,
}

#[derive(Debug, PartialEq, Eq)]
pub struct CoordinationWait {
    pub id: String,
    pub outcome: WaitOutcome,
    pub expires_at: DateTime<Utc>,
    pub matched_status: Option<String>,
    pub message_id: Option<String>,
    pub completed_at: Option<DateTime<Utc>>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum WaitError {
    InvalidCondition,
    InvalidTimeout,
    InvalidOwner,
    MissingOwner,
    MissingWaiter,
    NotOwned,
    Unavailable,
}

impl fmt::Display for WaitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidCondition => "invalid coordination wait condition",
            Self::InvalidTimeout => "timeout must be greater than zero and at most 3600 seconds",
            Self::InvalidOwner => "invalid coordination owner for this condition",
            Self::MissingOwner => "coordination owner session does not exist",
            Self::MissingWaiter => "waiting session does not exist",
            Self::NotOwned => "coordination wait does not belong to this session",
            Self::Unavailable => "coordination wait storage is unavailable",
        })
    }
}

impl std::error::Error for WaitError {}

impl From<TransactionError> for WaitError {
    fn from(_: TransactionError) -> Self {
        Self::Unavailable
    }
}

impl From<tokio_postgres::Error> for WaitError {
    fn from(_: tokio_postgres::Error) -> Self {
        Self::Unavailable
    }
}

pub struct CoordinationWaits<'a>(pub &'a Pool);

impl CoordinationWaits<'_> {
    pub async fn register(&self, request: WaitRequest<'_>) -> Result<CoordinationWait, WaitError> {
        let condition = StoredCondition::new(request)?;
        self.0
            .transaction_with_local(Some(READ_COMMITTED), None, async |tx| {
                // Message and status producers fence on the same owner row.
                let owner_exists = lock_owner(tx, request.owner).await?;
                let existing = tx
                    .query_opt(
                        "SELECT id FROM coordination_waits
                 WHERE waiter_session_id = $1 AND owner_session_id = $2 AND condition_key = $3
                   AND outcome = 'waiting'",
                        &[&request.waiter, &request.owner, &condition.identity],
                    )
                    .await?;
                let id: String = if let Some(row) = existing {
                    row.try_get(0)?
                } else {
                    if !owner_exists {
                        return Err(WaitError::MissingOwner);
                    }
                    if tx
                        .query_opt("SELECT id FROM sessions WHERE id = $1", &[&request.waiter])
                        .await?
                        .is_none()
                    {
                        return Err(WaitError::MissingWaiter);
                    }
                    let id = Uuid::new_v4().to_string();
                    tx.execute(
                        "INSERT INTO coordination_waits
                        (id, waiter_session_id, owner_session_id, condition_key, coordination_key,
                         statuses, reply, expires_at)
                     VALUES ($1, $2, $3, $4, $5, $6, $7,
                             clock_timestamp() + $8::double precision * interval '1 second')",
                        &[
                            &id,
                            &request.waiter,
                            &request.owner,
                            &condition.identity,
                            &condition.key,
                            &condition.statuses,
                            &condition.reply,
                            &request.timeout_seconds,
                        ],
                    )
                    .await?;
                    id
                };
                tx.query_one("SELECT resolve_coordination_wait($1)", &[&id])
                    .await?;
                read_wait(tx, &id)
                    .await?
                    .map(|state| state.delivery.wait)
                    .ok_or(WaitError::Unavailable)
            })
            .await
    }

    pub async fn refresh(
        &self,
        id: &str,
        waiter_machine: Uuid,
    ) -> Result<Option<CoordinationWait>, WaitError> {
        Ok(self
            .refresh_delivery(id, waiter_machine)
            .await?
            .map(|state| state.delivery.wait))
    }

    async fn refresh_delivery(
        &self,
        id: &str,
        waiter_machine: Uuid,
    ) -> Result<Option<DeliveryState>, WaitError> {
        self.0
            .transaction_with_local(Some(READ_COMMITTED), None, async |tx| {
                let Some(row) = tx
                    .query_opt(
                        "SELECT w.owner_session_id, w.waiter_session_id FROM coordination_waits w
                 JOIN sessions s ON s.id = w.waiter_session_id
                 WHERE w.id = $1 AND s.machine_id = $2",
                        &[&id, &waiter_machine],
                    )
                    .await?
                else {
                    return Ok(None);
                };
                let owner: Uuid = row.try_get(0)?;
                let waiter: Uuid = row.try_get(1)?;
                // Preserve session ID order while admitting message foreign-key checks.
                let sessions = session_rows(
                    tx,
                    SessionSelector::SessionIds(&[owner, waiter]),
                    RowLock::ForNoKeyUpdate,
                )
                .await?;
                if !sessions
                    .iter()
                    .any(|session| session.id == waiter && session.machine_id == waiter_machine)
                {
                    return Ok(None);
                }
                tx.query_one("SELECT resolve_coordination_wait($1)", &[&id])
                    .await?;
                read_wait(tx, id).await
            })
            .await
    }

    /// Give this machine's waits that lapsed while no worker ran a new deadline. Their waiters
    /// could not have seen the timeout.
    pub async fn rearm_lapsed(&self, waiter_machine: Uuid) -> Result<(), WaitError> {
        self.0
            .transaction_with_local(Some(READ_COMMITTED), None, async |tx| {
                tx.execute(
                    "UPDATE coordination_waits w
                     SET expires_at = clock_timestamp() + interval '900 seconds'
                     FROM sessions s
                     WHERE s.id = w.waiter_session_id AND s.machine_id = $1
                       AND w.outcome = 'waiting' AND w.expires_at <= clock_timestamp()",
                    &[&waiter_machine],
                )
                .await?;
                Ok(())
            })
            .await
    }

    /// Return waits for this machine that still need scheduling or delivery.
    pub async fn pending_ids(&self, waiter_machine: Uuid) -> Result<Vec<String>, WaitError> {
        self.0
            .transaction(None, async |tx| {
                tx.query(
                    "SELECT w.id FROM coordination_waits w
                     JOIN sessions s ON s.id = w.waiter_session_id
                     WHERE s.machine_id = $1 AND w.delivered_at IS NULL",
                    &[&waiter_machine],
                )
                .await?
                .into_iter()
                .map(|row| row.try_get(0).map_err(WaitError::from))
                .collect()
            })
            .await
    }

    /// Acknowledge a terminal wait after protected delivery succeeds.
    /// Pass the trusted local machine ID as `waiter_machine`.
    pub async fn mark_delivered(&self, id: &str, waiter_machine: Uuid) -> Result<bool, WaitError> {
        self.0
            .transaction_with_local(Some(READ_COMMITTED), None, async |tx| {
                let Some(row) = tx
                    .query_opt(
                        "SELECT w.waiter_session_id FROM coordination_waits w
                         JOIN sessions s ON s.id = w.waiter_session_id
                         WHERE w.id = $1 AND s.machine_id = $2
                           AND w.outcome <> 'waiting' AND w.delivered_at IS NULL",
                        &[&id, &waiter_machine],
                    )
                    .await?
                else {
                    return Ok(false);
                };
                let waiter: Uuid = row.try_get(0)?;
                let sessions = session_rows(
                    tx,
                    SessionSelector::SessionIds(&[waiter]),
                    RowLock::ForUpdate,
                )
                .await?;
                if !sessions
                    .iter()
                    .any(|session| session.machine_id == waiter_machine)
                {
                    return Ok(false);
                }
                let updated = tx
                    .execute(
                        "UPDATE coordination_waits SET delivered_at = clock_timestamp()
                         WHERE id = $1 AND waiter_session_id = $2
                           AND outcome <> 'waiting' AND delivered_at IS NULL",
                        &[&id, &waiter],
                    )
                    .await?;
                Ok(updated == 1)
            })
            .await
    }

    pub async fn cancel(&self, id: &str, waiter: Uuid) -> Result<CoordinationWait, WaitError> {
        self.cancel_delivery(id, waiter)
            .await
            .map(|delivery| delivery.wait)
    }

    /// Cancel the caller's own wait, keeping the owner its tool answer reports.
    async fn cancel_delivery(
        &self,
        id: &str,
        waiter: Uuid,
    ) -> Result<worker::CoordinationDelivery, WaitError> {
        self.0.transaction_with_local(Some(READ_COMMITTED), None, async |tx| {
            if tx.query_opt(
                "SELECT id FROM coordination_waits WHERE id = $1 AND waiter_session_id = $2 FOR UPDATE",
                &[&id, &waiter],
            ).await?.is_none() {
                return Err(WaitError::NotOwned);
            }
            tx.query_one("SELECT resolve_coordination_wait($1)", &[&id]).await?;
            tx.execute(
                "UPDATE coordination_waits SET outcome = 'cancelled', completed_at = clock_timestamp()
                 WHERE id = $1 AND outcome = 'waiting'",
                &[&id],
            ).await?;
            read_wait(tx, id).await?.map(|state| state.delivery).ok_or(WaitError::Unavailable)
        }).await
    }
}

async fn lock_owner(tx: &Transaction<'_>, owner: Uuid) -> Result<bool, TransactionError> {
    Ok(!session_rows(
        tx,
        SessionSelector::SessionIds(&[owner]),
        RowLock::ForUpdate,
    )
    .await?
    .is_empty())
}

struct DeliveryState {
    delivery: worker::CoordinationDelivery,
    delivered: bool,
    observed_at: DateTime<Utc>,
}

async fn read_wait(tx: &Transaction<'_>, id: &str) -> Result<Option<DeliveryState>, WaitError> {
    tx.query_opt(
        "SELECT id, outcome, expires_at, matched_status, message_id, completed_at,
                waiter_session_id, owner_session_id, delivered_at, clock_timestamp() AS observed_at
         FROM coordination_waits WHERE id = $1",
        &[&id],
    )
    .await?
    .map(|row| {
        Ok(DeliveryState {
            delivery: worker::CoordinationDelivery {
                waiter: row.try_get("waiter_session_id")?,
                owner: row.try_get("owner_session_id")?,
                wait: decode_wait(&row)?,
            },
            delivered: row
                .try_get::<_, Option<DateTime<Utc>>>("delivered_at")?
                .is_some(),
            observed_at: row.try_get("observed_at")?,
        })
    })
    .transpose()
}

fn decode_wait(row: &Row) -> Result<CoordinationWait, WaitError> {
    let outcome = match row.try_get::<_, &str>("outcome")? {
        "waiting" => WaitOutcome::Waiting,
        "released" => WaitOutcome::Released,
        "replied" => WaitOutcome::Replied,
        "status_matched" => WaitOutcome::StatusMatched,
        "owner_ended" => WaitOutcome::OwnerEnded,
        "cancelled" => WaitOutcome::Cancelled,
        "timeout" => WaitOutcome::Timeout,
        _ => return Err(WaitError::Unavailable),
    };
    Ok(CoordinationWait {
        id: row.try_get("id")?,
        outcome,
        expires_at: row.try_get("expires_at")?,
        matched_status: row.try_get("matched_status")?,
        message_id: row.try_get("message_id")?,
        completed_at: row.try_get("completed_at")?,
    })
}

struct StoredCondition<'a> {
    key: Option<&'a str>,
    statuses: Option<Vec<&'a str>>,
    reply: bool,
    identity: String,
}

impl<'a> StoredCondition<'a> {
    fn new(request: WaitRequest<'a>) -> Result<Self, WaitError> {
        // Python's order: the condition, a background wait's owner, the timeout, then
        // any other wait's owner.
        let background = matches!(request.condition, WaitCondition::Background(_));
        let (key, statuses, reply) = match request.condition {
            WaitCondition::Key(key) | WaitCondition::Background(key) => {
                if key
                    .trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
                    .is_empty()
                    || key.chars().count() > 256
                    || key.contains('\0')
                {
                    return Err(WaitError::InvalidCondition);
                }
                (Some(key), None, false)
            }
            WaitCondition::Statuses(statuses) => {
                if statuses.is_empty() || !statuses.iter().copied().all(allowed_status) {
                    return Err(WaitError::InvalidCondition);
                }
                let mut canonical = statuses.to_vec();
                canonical.sort_unstable();
                canonical.dedup();
                (None, Some(canonical), false)
            }
            WaitCondition::Reply => (None, None, true),
        };
        if background && request.waiter != request.owner {
            return Err(WaitError::InvalidOwner);
        }
        if !(request.timeout_seconds > 0.0 && request.timeout_seconds <= 3600.0) {
            return Err(WaitError::InvalidTimeout);
        }
        if !background && request.waiter == request.owner {
            return Err(WaitError::InvalidOwner);
        }
        // Python uses compact json.dumps with ensure_ascii=True for this stored identity.
        let json = json!([key, statuses]).to_string();
        let mut identity = String::with_capacity(json.len());
        for unit in json.encode_utf16() {
            if unit < 0x7f {
                identity.push(char::from(unit as u8));
            } else {
                identity.push_str(&format!("\\u{unit:04x}"));
            }
        }
        Ok(Self {
            key,
            statuses,
            reply,
            identity,
        })
    }
}

fn allowed_status(status: &str) -> bool {
    TERMINAL_OWNER_STATUSES.contains(&status)
        || matches!(
            status,
            "cancelled" | "closed" | "completed" | "deleted" | "expired"
        )
}
