use std::time::Duration;

use gobby_terminal::protocol::{SNAPSHOT_DEFAULT_MAX_BYTES, SNAPSHOT_DEFAULT_MAX_LINES};
use gobby_terminals::control::{ControlClient, ControlError, WriteKind, WriteRequest};
use gobby_terminals::direct_pane_refs::DirectPaneRefs;
use serde_json::{json, Value};
use tokio::time::timeout;
use uuid::Uuid;

use super::verbs::{output, Action, CommandOutput};
use super::CommandError;
use crate::daemon::WorkspaceOp;

const DEADLINE: Duration = Duration::from_secs(2);

pub(super) async fn run(action: Action) -> Result<CommandOutput, CommandError> {
    let Action::Op {
        op,
        kind,
        target: None,
    } = action
    else {
        return Err(CommandError::usage(
            "direct pane I/O requires a full pane reference",
        ));
    };
    let reference = match &op {
        WorkspaceOp::PaneRead { pane, .. } | WorkspaceOp::PaneSendText { pane, .. } => pane,
        _ => {
            return Err(CommandError::usage(
                "--direct requires send-keys or capture-pane",
            ))
        }
    };
    let home = gobby_core::gobby_home()
        .map_err(|_| CommandError::connection("local Gobby home unavailable"))?;
    let (terminal_id, expected_epoch, _map_lock) = match Uuid::parse_str(reference) {
        Ok(id) => (id, None, None),
        Err(_) => {
            let lock = DirectPaneRefs::read_lock(&home)
                .map_err(|_| CommandError::connection("local pane map is busy or inaccessible"))?;
            let refs = DirectPaneRefs::load(&home)
                .map_err(|_| CommandError::connection("local pane map unavailable or invalid"))?;
            let id = refs.resolve(reference).map_err(CommandError::usage)?;
            (id, Some(refs.host_epoch), Some(lock))
        }
    };
    let terminal_id = terminal_id.to_string();
    let (mut client, host_terminal_id) = timeout(DEADLINE, async {
        let mut client = ControlClient::connect_local(&home).await?;
        let inventory = client.list().await?;
        Ok::<_, ControlError>((client, inventory))
    })
    .await
    .map_err(|_| CommandError::connection("local host discovery timed out"))?
    .map_err(|error| match error {
        ControlError::NotAuthenticated | ControlError::Host { .. } => {
            CommandError::connection("local terminal host authentication or discovery refused")
        }
        _ => CommandError::connection("could not connect to the local terminal host"),
    })
    .and_then(|(client, inventory)| {
        if inventory.epoch.is_empty()
            || client.host_epoch() != Some(inventory.epoch.as_str())
            || expected_epoch.is_some_and(|epoch| epoch != inventory.epoch)
        {
            return Err(CommandError::connection(
                "local pane map is stale for this host epoch",
            ));
        }
        let mut slots = inventory.terminals.iter().filter(|slot| {
            slot["terminal_id"].as_str() == Some(terminal_id.as_str())
                && slot["commit_state"].as_str() == Some("committed")
                && slot["observation_state"].as_str() == Some("live")
        });
        let first = slots
            .next()
            .and_then(|slot| slot["host_terminal_id"].as_str());
        let host_id = first
            .filter(|id| !id.is_empty() && slots.next().is_none())
            .ok_or_else(|| {
                CommandError::connection("pane reference does not identify one live terminal")
            })?;
        Ok((client, host_id.to_owned()))
    })?;
    eprintln!("Resolved terminal {terminal_id}");
    let result = match op {
        WorkspaceOp::PaneRead { lines, .. } => {
            let snapshot = timeout(
                DEADLINE,
                client.snapshot(
                    &host_terminal_id,
                    "text",
                    SNAPSHOT_DEFAULT_MAX_BYTES,
                    lines.map_or(SNAPSHOT_DEFAULT_MAX_LINES, |value| value as usize),
                ),
            )
            .await
            .map_err(|_| CommandError::connection("direct pane capture timed out"))?
            .map_err(|_| CommandError::connection("local terminal host refused the capture"))?;
            json!({"text": snapshot.text, "truncated": snapshot.truncated})
        }
        WorkspaceOp::PaneSendText { text, submit, .. } => {
            let request = WriteRequest {
                host_terminal_id,
                kind: WriteKind::Text,
                data: text.into_bytes(),
                submit,
            };
            match timeout(DEADLINE, client.write(&request)).await {
                Ok(Ok(reply)) if reply.get("written").and_then(Value::as_bool) == Some(true) => {
                    reply
                }
                Ok(Err(ControlError::NotSent(_) | ControlError::RequestTooLarge)) => {
                    return Err(CommandError::connection("direct pane write was not sent"));
                }
                Ok(Err(ControlError::Host { .. })) => {
                    return Err(CommandError::connection(
                        "local terminal host refused the write",
                    ));
                }
                _ => {
                    return Err(CommandError::connection(
                        "direct write outcome unclear; capture the pane before retrying",
                    ))
                }
            }
        }
        _ => unreachable!("direct pane operation was checked before opening the host"),
    };
    output(result, kind)
}
