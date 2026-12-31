//! The restart policy recovery arms, and the two reconciles that may idle an active session
//! before a wake reads it (Python's events/wake.py:575-605 and wake_active_recovery.py).

use std::collections::HashSet;

use gobby_agents::host::{ComposerActivity, ComposerState};
use gobby_core::postgres_pool::{FenceCapture, TransactionError};
use gobby_sessions::wake_idle::{idle_prompt, idle_restart_stale};
use tokio::sync::RwLock;
use uuid::Uuid;

use super::state::{self, Facts};
use super::{NativeAttentionHost, TARGET};

/// Python's TURN_SETTLED_SOURCES (sessions/transcript_cursor.py:59): sources whose transcript
/// records a settled turn, so an active row at an empty prompt may be idled.
const TURN_SETTLED_SOURCES: [&str; 3] = ["claude", "codex", "grok"];

/// The horizon and exclusions one recovery round armed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Armed {
    /// Unix milliseconds: rows last touched at or before it predate the restart.
    pub horizon_ms: i64,
    pub excluded: HashSet<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PolicySnapshot {
    pub round: u64,
    pub armed: Option<Armed>,
}

/// Which recovery round last began, and what that round armed. A new round disarms the
/// policy before its first step, and an arm from any other round is refused.
#[derive(Default)]
pub struct RestartPolicy {
    state: RwLock<PolicySnapshot>,
}

impl RestartPolicy {
    /// Starts round `round`. An older or equal round changes nothing.
    pub async fn begin_round(&self, round: u64) {
        let mut state = self.state.write().await;
        if round > state.round {
            *state = PolicySnapshot { round, armed: None };
        }
    }

    /// Arms `round` with its restart step's horizon and exclusions. Returns whether it armed.
    pub async fn arm(&self, round: u64, horizon_ms: i64, excluded: HashSet<String>) -> bool {
        let mut state = self.state.write().await;
        if round != state.round {
            return false;
        }
        state.armed = Some(Armed {
            horizon_ms,
            excluded,
        });
        true
    }

    pub async fn snapshot(&self) -> PolicySnapshot {
        self.state.read().await.clone()
    }
}

/// Python's `restart_activity_allows_recovery`: a known composer with no turn in flight.
fn restart_allows(activity: &ComposerActivity) -> bool {
    activity.open_turn_fingerprint.is_none()
        && matches!(
            activity.state,
            ComposerState::Empty | ComposerState::Draft | ComposerState::Held { .. }
        )
}

/// Python's `idle_decline_reason`: why one read keeps the row active, if it does.
fn idle_decline(activity: &ComposerActivity) -> Option<&'static str> {
    if activity.open_turn_fingerprint.is_some() {
        return Some("turn_in_flight");
    }
    match activity.state {
        ComposerState::Empty | ComposerState::Held { .. } => None,
        ComposerState::Draft => Some("composer_draft"),
        ComposerState::Unknown => Some("composer_unknown"),
    }
}

/// Python's `session_precedes_restart_horizon`.
fn precedes(facts: &Facts, horizon_ms: i64) -> bool {
    facts.status == "active"
        && facts.session_type == "terminal"
        && facts.last_activity.timestamp_millis() <= horizon_ms
        && facts.updated_at.timestamp_millis() <= horizon_ms
}

impl NativeAttentionHost {
    /// Sweep the local stale terminal sessions carried by a safe restart barrier.
    /// Host probes run before any write transaction or row lock.
    pub(crate) async fn sweep_restart_sessions(
        &self,
        horizon_ms: i64,
        excluded: &[Uuid],
    ) -> Result<(), TransactionError> {
        let pool = &self.pool;
        let fence = FenceCapture::current_for(pool).unwrap_or_else(|| pool.capture_fence());
        fence.with_current_binding(pool, || ())?;
        fence
            .clone()
            .scope(async {
                let policy = self.restart.snapshot().await;
                let client = pool.get().await?;
                let rows = client
                    .query(
                        "SELECT id FROM sessions
                 WHERE machine_id = $1 AND session_type = 'terminal' AND status = 'active'
                   AND NOT id = ANY($2) AND last_activity IS NOT NULL
                   AND FLOOR(EXTRACT(EPOCH FROM updated_at) * 1000)::bigint <= $3
                   AND FLOOR(EXTRACT(EPOCH FROM last_activity) * 1000)::bigint <= $3
                 ORDER BY updated_at DESC, id LIMIT 10000",
                        &[&self.machine_id, &excluded, &horizon_ms],
                    )
                    .await?;
                drop(client);
                for row in rows {
                    fence.with_current_binding(pool, || ())?;
                    let id: Uuid = row.get(0);
                    let Some(observed) = self.facts(id).await else {
                        continue;
                    };
                    let Some(terminal) = observed.terminal else {
                        continue;
                    };
                    if !precedes(&observed, horizon_ms)
                        || self
                            .confirm_restart_stale(&observed, horizon_ms)
                            .await
                            .is_err()
                    {
                        continue;
                    }
                    let held = self.restart.state.read().await;
                    if *held != policy {
                        break;
                    }
                    pool.fenced_transaction(None, async |tx| {
                        fence.with_current_binding(pool, || ())?;
                        let bound = tx
                            .query_opt(
                                "SELECT id FROM terminals WHERE id = $1 AND session_id = $2
                         AND machine_id = $3 AND state IN ('pending', 'live') FOR SHARE",
                                &[&terminal, &id, &self.machine_id],
                            )
                            .await?;
                        let local = tx
                            .query_opt(
                                "SELECT id FROM sessions WHERE id = $1 AND machine_id = $2
                         AND session_type = 'terminal' FOR NO KEY UPDATE",
                                &[&id, &self.machine_id],
                            )
                            .await?;
                        if bound.is_some() && local.is_some() {
                            fence.with_current_binding(pool, || ())?;
                            idle_restart_stale(tx, id, observed.updated_at, horizon_ms, &self.sink)
                                .await?;
                        }
                        fence.with_current_binding(pool, || ())
                    })
                    .await?;
                }
                fence.with_current_binding(pool, || ())
            })
            .await
    }

    /// Runs the restart reconcile while armed, then the idle-prompt reconcile, on an active
    /// row. Returns `idle` or why the row stayed active.
    pub(super) async fn reconcile(&self, session: Uuid) -> &'static str {
        let Some(facts) = self.facts(session).await else {
            return "no_session";
        };
        if facts.status != "active" {
            return "not_active";
        }
        if self.reconcile_restart(&facts).await == "idle" {
            return "idle";
        }
        if !TURN_SETTLED_SOURCES.contains(&facts.source.as_str()) {
            return "session_active";
        }
        self.reconcile_idle_prompt(&facts).await
    }

    async fn facts(&self, session: Uuid) -> Option<Facts> {
        match state::facts(&self.pool, self.machine_id, session).await {
            Ok(facts) => facts,
            Err(error) => {
                tracing::warn!(target: TARGET, %session, %error, "wake reconcile read failed");
                None
            }
        }
    }

    /// Python's `reconcile_restart_stale_session`, against the policy as armed when it
    /// starts. Its write commits only while the policy still holds that snapshot.
    async fn reconcile_restart(&self, observed: &Facts) -> &'static str {
        let policy = self.restart.snapshot().await;
        let Some(armed) = &policy.armed else {
            return "unarmed";
        };
        if armed.excluded.contains(&observed.id.to_string())
            || !precedes(observed, armed.horizon_ms)
        {
            return "not_stale";
        }
        if let Err(reason) = self.confirm_restart_stale(observed, armed.horizon_ms).await {
            return reason;
        }
        // A round that begins or arms meanwhile waits for this commit, or wins and stops it.
        let held = self.restart.state.read().await;
        if *held != policy {
            return "policy_changed";
        }
        let idled = self
            .pool
            .transaction(None, async |tx| -> Result<bool, TransactionError> {
                idle_restart_stale(
                    tx,
                    observed.id,
                    observed.updated_at,
                    armed.horizon_ms,
                    &self.sink,
                )
                .await
            })
            .await;
        drop(held);
        outcome(observed.id, idled)
    }

    async fn confirm_restart_stale(
        &self,
        observed: &Facts,
        horizon_ms: i64,
    ) -> Result<(), &'static str> {
        for _ in 0..2 {
            if !restart_allows(&self.probe(observed).await) {
                return Err("activity_unconfirmed");
            }
        }
        let Some(current) = self.facts(observed.id).await else {
            return Err("row_changed");
        };
        if current.updated_at != observed.updated_at
            || current.terminal != observed.terminal
            || !precedes(&current, horizon_ms)
        {
            return Err("row_changed");
        }
        Ok(())
    }

    /// Python's `reconcile_idle_prompt_session`, behind its turn-end idle hold.
    async fn reconcile_idle_prompt(&self, observed: &Facts) -> &'static str {
        if self.turn_end_idle_held(observed.id) {
            tracing::info!(
                target: TARGET,
                "Turn-end idle held for session {}: its agent run is unresolved",
                observed.id
            );
            return "held";
        }
        for _ in 0..2 {
            if let Some(reason) = idle_decline(&self.probe(observed).await) {
                return reason;
            }
        }
        let Some(current) = self.facts(observed.id).await else {
            return "row_changed";
        };
        if current.source != observed.source
            || current.status != "active"
            || current.updated_at != observed.updated_at
        {
            return "row_changed";
        }
        let idled = self
            .pool
            .transaction(None, async |tx| -> Result<bool, TransactionError> {
                idle_prompt(tx, observed.id, observed.updated_at, &self.sink).await
            })
            .await;
        outcome(observed.id, idled)
    }

    /// One activity read of the row's local terminal. Without one it reads unknown.
    async fn probe(&self, facts: &Facts) -> ComposerActivity {
        match (&self.terminal, facts.terminal) {
            (Some(handles), Some(terminal)) => handles.activity(terminal, facts.id).await,
            _ => ComposerActivity {
                state: ComposerState::Unknown,
                blocked_reason: None,
                open_turn_fingerprint: None,
            },
        }
    }
}

fn outcome(session: Uuid, idled: Result<bool, TransactionError>) -> &'static str {
    match idled {
        Ok(true) => "idle",
        Ok(false) => "row_changed",
        Err(error) => {
            tracing::warn!(target: TARGET, %session, %error, "wake reconcile write failed");
            "row_changed"
        }
    }
}
