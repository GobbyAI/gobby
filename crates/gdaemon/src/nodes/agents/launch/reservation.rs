//! Reserve and prepare a node child on one authenticated host connection.
use super::{ExitReason, LaunchFailure, NodeAgents, cancelled_failure};
use crate::nodes::agents::host::deadline_error;
use gobby_terminals::{
    control::{ControlClient, ControlError, SpawnRequest},
    host::READY_DEADLINE,
};
use tokio::{net::UnixStream, time::timeout};

pub(super) async fn prepare(
    agents: &NodeAgents,
    mut request: SpawnRequest,
) -> Result<(String, String), LaunchFailure> {
    let mut client = agents
        .host
        .connect()
        .await
        .map_err(|error| failed("connect to host", error))?;
    let epoch = client
        .host_epoch()
        .filter(|epoch| !epoch.is_empty())
        .ok_or_else(|| failed("connect to host", ControlError::NotAuthenticated))?
        .to_owned();
    let reserve_key = format!("node-run:{}", request.spawn_key);
    // Closing this connection retires an unprepared reservation even if its reply was lost.
    let reserved = timeout(
        READY_DEADLINE,
        client.reserve_observer(&request.terminal_id, &reserve_key),
    )
    .await
    .unwrap_or_else(|_| Err(deadline_error()))
    .map_err(|error| failed("reserve observer", error))?;
    let reservation_id = reserved["reservation_id"]
        .as_str()
        .filter(|id| !id.is_empty() && reserved["reserve_key"] == reserve_key)
        .ok_or_else(|| {
            failed(
                "reserve observer",
                ControlError::Malformed("reservation identity".into()),
            )
        })?;

    if agents
        .state
        .lock()
        .await
        .cancelled
        .contains_key(&request.spawn_key)
    {
        release(&mut client, reservation_id, &reserve_key).await;
        return Err(cancelled_failure());
    }
    request.reservation_id = Some(reservation_id.to_owned());
    request.reserve_key = Some(reserve_key.clone());
    let prepared = timeout(READY_DEADLINE, client.spawn(&request))
        .await
        .unwrap_or_else(|_| Err(deadline_error()));
    let error = match prepared {
        Ok(child)
            if child.terminal_id == request.terminal_id
                && child.spawn_key == request.spawn_key
                && child.reservation_id.as_deref() == Some(reservation_id)
                && !child.host_terminal_id.is_empty() =>
        {
            return Ok((child.host_terminal_id, epoch));
        }
        Ok(_) => ControlError::Malformed("prepared child identity".into()),
        Err(error) => error,
    };

    if matches!(
        error,
        ControlError::Host { .. } | ControlError::NotSent(_) | ControlError::RequestTooLarge
    ) {
        release(&mut client, reservation_id, &reserve_key).await;
        return Err(failed("spawn", error));
    }

    // A partial roundtrip cannot be reused. Never resend prepare after an uncertain result.
    drop(client);
    let mut failure = failed("spawn", error);
    failure.maybe_launched = !matches!(
        timeout(
            READY_DEADLINE,
            retire_prepared(agents, &epoch, &request, reservation_id)
        )
        .await,
        Ok(Ok(true))
    );
    Err(failure)
}

async fn release(client: &mut ControlClient<UnixStream>, reservation_id: &str, reserve_key: &str) {
    // Disconnect is the fallback when release cannot be confirmed.
    let _ = timeout(
        READY_DEADLINE,
        client.release_observer(reservation_id, reserve_key),
    )
    .await;
}

async fn retire_prepared(
    agents: &NodeAgents,
    epoch: &str,
    request: &SpawnRequest,
    reservation_id: &str,
) -> Result<bool, ControlError> {
    let mut client = agents.host.connect().await?;
    require_epoch(&client, epoch)?;
    let inventory = client.list().await?;
    let host_terminal_id = inventory
        .terminals
        .iter()
        .find(|row| {
            row["terminal_id"] == request.terminal_id
                && row["spawn_key"] == request.spawn_key
                && row["reservation_id"] == reservation_id
                && row["commit_state"] == "prepared"
        })
        .and_then(|row| row["host_terminal_id"].as_str())
        .filter(|id| !id.is_empty());
    match host_terminal_id {
        Some(id) => client.kill_reporting(id, 0).await,
        // Inventory can precede a prepare still in flight on the original connection.
        None => Ok(false),
    }
}

pub(super) fn require_epoch(
    client: &ControlClient<UnixStream>,
    expected: &str,
) -> Result<(), ControlError> {
    let actual = client.host_epoch().ok_or(ControlError::NotAuthenticated)?;
    if actual != expected {
        return Err(ControlError::EpochChanged {
            expected: expected.to_owned(),
            actual: actual.to_owned(),
        });
    }
    Ok(())
}

fn failed(stage: &str, error: ControlError) -> LaunchFailure {
    LaunchFailure::new(ExitReason::LaunchFailed, format!("{stage}: {error}"))
}
