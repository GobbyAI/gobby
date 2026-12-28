//! A live hook binds the pane its session's row stores only when the delivery's own peer is
//! the CLI the row records and is proven to sit in that pane. Python binds the stored terminal
//! id with no such proof (`_terminal_revival.py`), a recorded difference.

use gobby_core::admission::{PeerClaimant, VerifiedSocketPeer};
use gobby_ingress::sessions::cli_claim::{StartupPin, same_process};
use gobby_sessions::hook_rows::{HookMutationScope, HookRows};
use gobby_sessions::model::{SessionRow, TERMINAL_OWNER_STATUSES};
use gobby_workflows::event::{HookEventType, SessionSource};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::reported_pane::{PaneProbe, reported_terminal, without_pane};
use super::{NativeTerminalStore, parse_context};
use crate::hook_handlers::session_start::admission::{StartRow, StartRowKind};
use crate::hook_handlers::session_start::terminal_owner::{LocalCliProof, TerminalStore};

/// The pane binding one local delivery may make for its session.
pub struct ProvenPane {
    store: NativeTerminalStore,
    probe: PaneProbe,
    peer: Option<VerifiedSocketPeer>,
    /// The delivery's own claim brought the session back.
    revived: bool,
}

impl ProvenPane {
    /// `peer` is the delivery's kernel-verified local peer, never anything its body names.
    pub fn new(
        store: NativeTerminalStore,
        probe: PaneProbe,
        peer: Option<VerifiedSocketPeer>,
        revived: bool,
    ) -> Self {
        Self {
            store,
            probe,
            peer,
            revived,
        }
    }

    /// Merges the terminal context this delivery reported into `session`. The pane it names is
    /// stored and bound only when the delivery's own peer is proven to sit in it.
    pub(crate) async fn backfill(
        &self,
        rows: &HookRows<'_>,
        session: Uuid,
        scope: HookMutationScope,
        context: &Map<String, Value>,
    ) -> anyhow::Result<Option<SessionRow>> {
        let Some(reported) = reported_terminal(context) else {
            return Ok(rows
                .backfill_terminal_context_in_scope(session, scope, Some(&without_pane(context)))
                .await?);
        };
        // A session bound to the pane it reports costs no kernel read.
        if self.store.held_pane(session).await? != Some(reported) {
            let cli = match &self.peer {
                Some(peer) => LocalCliProof::from_verified_peer(peer).await,
                None => None,
            };
            if let Some(probed) = self
                .store
                .probe_pane(&self.probe, session, reported, cli)
                .await?
            {
                return self
                    .store
                    .backfill_probed(session, scope, context, probed)
                    .await;
            }
        }
        Ok(rows
            .backfill_terminal_context_in_scope(session, scope, Some(context))
            .await?)
    }

    /// Binds the pane `row` stores. A pane the session holds already is proven again only when
    /// this delivery `revived` the row, and is released when its CLI is proven elsewhere. A
    /// failure is logged and never blocks the hook.
    pub async fn attempt(&self, event: HookEventType, row: &SessionRow, revived: bool) {
        if let Err(error) = self.bind(event, row, revived || self.revived).await {
            tracing::warn!(target: "gobby.hooks", %error, "the proven pane could not be bound");
        }
    }

    async fn bind(
        &self,
        event: HookEventType,
        row: &SessionRow,
        revived: bool,
    ) -> anyhow::Result<()> {
        let (Some(peer), Some((start_row, stored))) = (&self.peer, candidate(event, row, self))
        else {
            return Ok(());
        };
        let held = self.store.held_pane(row.id).await?;
        if held.is_some() && !revived {
            return Ok(());
        }
        let Some(proof) = LocalCliProof::from_verified_peer(peer).await else {
            return Ok(());
        };
        if let Some(held) = held {
            self.store.bind_verified(&start_row, held, &proof).await?;
            if held == stored {
                return Ok(());
            }
        }
        self.store.bind_verified(&start_row, stored, &proof).await?;
        Ok(())
    }
}

/// The row to bind and the pane it stores, when the peer is the CLI a live terminal row records.
/// A start binds its own pane and an end binds none.
fn candidate(
    event: HookEventType,
    row: &SessionRow,
    pane: &ProvenPane,
) -> Option<(StartRow, Uuid)> {
    if matches!(
        event,
        HookEventType::SessionStart | HookEventType::SessionEnd
    ) {
        return None;
    }
    let PeerClaimant::Cli { cli_pid, start, .. } = pane.peer.as_ref()?.claimant()? else {
        return None;
    };
    let status = row.status.as_deref()?;
    if row.session_type != "terminal" || !TERMINAL_OWNER_STATUSES.contains(&status) {
        return None;
    }
    let context = parse_context(row.terminal_context.clone()?)?;
    let stored = context.get("gobby_terminal_id")?.as_str()?.parse().ok()?;
    let recorded = match context.get("parent_pid")? {
        Value::Number(pid) => pid.as_u64()?,
        Value::String(pid) => pid.trim().parse().ok()?,
        _ => return None,
    };
    let pin = StartupPin {
        cli_pid: *cli_pid,
        cli_create_time: start.legacy_seconds(),
    };
    // A recorded CLI without a birth is no proof.
    if !same_process(
        pin,
        u32::try_from(recorded).ok()?,
        context.get("parent_create_time"),
    ) {
        return None;
    }
    let row = StartRow {
        id: row.id,
        external_id: row.external_id.clone(),
        machine_id: row.machine_id,
        project_id: row.project_id,
        source: SessionSource::from_wire(&row.source)?,
        kind: StartRowKind::Terminal,
        status: row.status.clone(),
    };
    Some((row, stored))
}

impl NativeTerminalStore {
    /// The pending or live pane `session` holds.
    async fn held_pane(&self, session: Uuid) -> anyhow::Result<Option<Uuid>> {
        self.pool
            .transaction(None, async |tx| -> anyhow::Result<_> {
                let held = tx
                    .query_opt(
                        "SELECT id FROM terminals WHERE session_id = $1
                           AND state IN ('pending', 'live') ORDER BY updated_at DESC LIMIT 1",
                        &[&session],
                    )
                    .await?;
                Ok(held.map(|row| row.try_get(0)).transpose()?)
            })
            .await
    }
}
