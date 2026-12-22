//! A wake reaches only the pane bound to the session. A pane that only the session's stored
//! `terminal_context` names carries no proof, so it counts as absent: the wake routes as it does
//! for a session whose context names no pane, and nothing is typed into that pane.

use anyhow::Result;
use gobby_agents::host::WakeRoute;
use gobby_agents::messaging::wake::LiveWake;
use gobby_terminals::repository::session_binding::{self, BindOutcome};
use serde_json::json;
use uuid::Uuid;

use super::super::super::tests::{LOCAL, PROJECT, id};
use super::{EPOCH, Rig, delivered, wake_typed};

/// A terminal seat at `depth` with an unread message whose stored context names `pane`, a live
/// pane on this machine and project that no session holds. With `pane` None the context names
/// nothing.
async fn context_seat(rig: &Rig, session: Uuid, depth: i32, pane: Option<Uuid>) -> Result<()> {
    let context = pane.map(|pane| json!({ "gobby_terminal_id": pane.to_string() }));
    rig.hub
        .session(session, "idle", depth, "terminal", context)
        .await?;
    if let Some(pane) = pane {
        rig.hub.terminal(pane, LOCAL, PROJECT, "live", None).await?;
        rig.pane
            .ledger
            .lock()
            .await
            .record_spawn(&pane.to_string(), EPOCH);
    }
    rig.hub.message(session, None).await?;
    Ok(())
}

/// The route, the wake outcome and the pane's writes for a seat whose context names an unbound
/// pane, beside the route of the same seat with no context pane.
async fn unbound_context_wake(depth: i32) -> Result<(WakeRoute, LiveWake, WakeRoute)> {
    let rig = Rig::new().await?;
    let (named, pane, plain) = (id(200), id(201), id(202));
    context_seat(&rig, named, depth, Some(pane)).await?;
    context_seat(&rig, plain, depth, None).await?;
    let route = rig.hub.state(named).await?.route;
    let wake = rig.dispatch(named).await?;
    assert!(rig.pane.writes().is_empty(), "{:?}", rig.pane.writes());
    let plain_route = rig.hub.state(plain).await?.route;
    Ok((route, wake, plain_route))
}

/// (i) A sub-agent seat whose context names an unbound pane routes as one with no context pane:
/// the SDK route, and nothing typed into the pane.
#[tokio::test]
async fn a_sub_agent_wake_never_routes_to_a_pane_only_the_context_names() -> Result<()> {
    let (route, wake, plain_route) = unbound_context_wake(1).await?;
    assert_eq!(route, WakeRoute::Sdk);
    assert_eq!(route, plain_route);
    assert_eq!(wake, LiveWake::Failed(None, "no_live_wake_channel"));
    Ok(())
}

/// (i-b) At depth 0 the same seat has no wake channel: the wake fails as
/// `no_live_wake_channel`, the message stays queued, and nothing is typed into the pane.
#[tokio::test]
async fn a_top_level_wake_never_routes_to_a_pane_only_the_context_names() -> Result<()> {
    let (route, wake, plain_route) = unbound_context_wake(0).await?;
    assert_eq!(route, WakeRoute::Unavailable);
    assert_eq!(route, plain_route);
    assert_eq!(wake, LiveWake::Failed(None, "no_live_wake_channel"));
    Ok(())
}

/// (ii) Control: the bound pane takes the wake.
#[tokio::test]
async fn a_wake_routes_to_the_bound_pane() -> Result<()> {
    let rig = Rig::new().await?;
    let (session, terminal) = rig.seat_at(210, 0).await?;
    assert_eq!(
        rig.hub.state(session).await?.route,
        WakeRoute::LocalTerminal(terminal.to_string())
    );
    assert_eq!(rig.dispatch(session).await?, delivered());
    assert_eq!(rig.pane.writes(), wake_typed());
    Ok(())
}

/// Binds `pane` to `session` through the bind every attested hook ends in
/// (terminal_owner/native.rs `bind_locked`), with `previous` as the holder it replaces.
async fn bind(rig: &Rig, pane: Uuid, session: Uuid, previous: Option<Uuid>) -> Result<BindOutcome> {
    rig.hub
        .pool
        .transaction(None, async |tx| -> anyhow::Result<_> {
            Ok(session_binding::bind_session(tx, pane, session, PROJECT, previous).await?)
        })
        .await
}

/// Sets the session that holds `pane`, keeping the last bound session when the hold clears.
async fn hold(rig: &Rig, pane: Uuid, holder: Option<Uuid>) -> Result<()> {
    rig.hub
        .pool
        .transaction(None, async |tx| -> anyhow::Result<()> {
            tx.execute(
                "UPDATE terminals SET session_id = $2,
                 last_bound_session_id = COALESCE($2, last_bound_session_id)
             WHERE id = $1",
                &[&pane, &holder],
            )
            .await?;
            Ok(())
        })
        .await
}

/// The session that holds `pane`.
async fn holder(rig: &Rig, pane: Uuid) -> Result<Option<Uuid>> {
    Ok(rig
        .hub
        .pool
        .get()
        .await?
        .query_one("SELECT session_id FROM terminals WHERE id = $1", &[&pane])
        .await?
        .try_get(0)?)
}

/// Asserts that a depth-0 seat routes as one with no context pane, that its wake finds no
/// channel and stays queued, and that nothing is typed.
async fn routes_as_unbound(rig: &Rig, session: Uuid, plain: Uuid) -> Result<()> {
    let route = rig.hub.state(session).await?.route;
    assert_eq!(route, WakeRoute::Unavailable);
    assert_eq!(route, rig.hub.state(plain).await?.route);
    assert_eq!(
        rig.dispatch(session).await?,
        LiveWake::Failed(None, "no_live_wake_channel")
    );
    assert!(rig.pane.writes().is_empty(), "{:?}", rig.pane.writes());
    Ok(())
}

/// Asserts that `session` routes to `pane` and the wake is typed there.
async fn routes_to(rig: &Rig, session: Uuid, pane: Uuid) -> Result<()> {
    assert_eq!(
        rig.hub.state(session).await?.route,
        WakeRoute::LocalTerminal(pane.to_string())
    );
    assert_eq!(rig.dispatch(session).await?, delivered());
    assert_eq!(rig.pane.writes(), wake_typed());
    Ok(())
}

/// (a) A refused bind changes nothing, so the pane the context names stays unproven and counts
/// as absent. A refused process proof on an unbound pane leaves the same state, because the
/// refusal clears the stored id only for a pane the session already held.
#[tokio::test]
async fn a_refused_bind_leaves_the_context_pane_absent() -> Result<()> {
    let rig = Rig::new().await?;
    let (named, pane, plain, stale) = (id(220), id(221), id(222), id(223));
    context_seat(&rig, named, 0, Some(pane)).await?;
    context_seat(&rig, plain, 0, None).await?;
    assert_eq!(
        bind(&rig, pane, named, Some(stale)).await?,
        BindOutcome::Refused
    );
    assert_eq!(holder(&rig, pane).await?, None);
    routes_as_unbound(&rig, named, plain).await
}

/// (b) A pane another session holds is absent while held, including after the holder expires,
/// and takes the wake once the retry after expiry binds it.
#[tokio::test]
async fn a_held_pane_takes_the_wake_only_after_the_retry_binds_it() -> Result<()> {
    let rig = Rig::new().await?;
    let (named, pane, plain, other) = (id(230), id(231), id(232), id(233));
    rig.hub.session(other, "idle", 0, "terminal", None).await?;
    context_seat(&rig, named, 0, Some(pane)).await?;
    context_seat(&rig, plain, 0, None).await?;
    hold(&rig, pane, Some(other)).await?;
    routes_as_unbound(&rig, named, plain).await?;
    rig.hub
        .pool
        .transaction(None, async |tx| -> anyhow::Result<()> {
            tx.execute(
                "UPDATE sessions SET status = 'expired' WHERE id = $1",
                &[&other],
            )
            .await?;
            Ok(())
        })
        .await?;
    routes_as_unbound(&rig, named, plain).await?;
    assert!(matches!(
        bind(&rig, pane, named, Some(other)).await?,
        BindOutcome::Bound { .. }
    ));
    routes_to(&rig, named, pane).await
}

/// (c) After expiry the session's own pane is unbound and counts as absent until the next
/// attested hook's proven bind (5379, 534d1fe7) binds it again.
#[tokio::test]
async fn an_expired_binding_takes_the_wake_only_after_the_proven_bind() -> Result<()> {
    let rig = Rig::new().await?;
    let (session, pane) = rig.seat_at(240, 0).await?;
    let plain = id(242);
    context_seat(&rig, plain, 0, None).await?;
    hold(&rig, pane, None).await?;
    routes_as_unbound(&rig, session, plain).await?;
    assert!(matches!(
        bind(&rig, pane, session, None).await?,
        BindOutcome::Bound { .. }
    ));
    routes_to(&rig, session, pane).await
}
