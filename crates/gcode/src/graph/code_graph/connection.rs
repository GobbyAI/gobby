use crate::config::Context;
use gobby_core::degradation::ServiceState;
use gobby_core::falkor::GraphClient;

use super::GraphReadError;

pub fn require_graph_reads(ctx: &Context) -> anyhow::Result<()> {
    if ctx.falkordb.is_none() {
        return Err(GraphReadError::NotConfigured.into());
    }
    Ok(())
}

pub(crate) fn with_required_core_graph<T>(
    ctx: &Context,
    f: impl FnOnce(&mut GraphClient) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let config = ctx.falkordb.as_ref().ok_or(GraphReadError::NotConfigured)?;
    let connection_config = config.connection_config();
    match gobby_core::falkor::with_graph(
        Some(&connection_config),
        &config.graph_name,
        None,
        |client| {
            heal_snapshot_schedule(client);
            f(client).map(Some)
        },
    ) {
        Ok((Some(value), ServiceState::Available)) => Ok(value),
        Ok((_, ServiceState::NotConfigured)) => Err(GraphReadError::NotConfigured.into()),
        Ok((_, ServiceState::Unreachable { message })) => {
            Err(GraphReadError::Unreachable { message }.into())
        }
        Ok((None, ServiceState::Available)) => Err(GraphReadError::QueryFailed {
            message: "graph query returned no value".to_string(),
        }
        .into()),
        Err(error) if error.is::<super::SnapshotHoldFailure>() => Err(error),
        Err(error) => Err(GraphReadError::QueryFailed {
            message: format!("{error:#}"),
        }
        .into()),
    }
}

/// Restore a snapshot schedule left suspended by a holder that is gone. With no saved schedule,
/// this uses three round trips (`WATCH`, `GET`, `UNWATCH`). A saved schedule also requires `SCAN`
/// to check for holders. With none present, healing checks `CONFIG GET save` and uses watched
/// transactions to restore the schedule if needed and clear the saved key. Errors are logged at
/// debug and swallowed.
fn heal_snapshot_schedule(client: &mut GraphClient) {
    if let Err(error) = gobby_core::falkor::suspension::heal(client) {
        log::debug!("snapshot suspension heal skipped: {error:#}");
    }
}

pub(super) fn with_optional_core_graph<T>(
    ctx: &Context,
    default: impl FnOnce() -> T,
    f: impl FnOnce(&mut GraphClient) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    with_project_graph(ctx, default, false, f)
}

pub(super) fn with_project_graph<T>(
    ctx: &Context,
    default: impl FnOnce() -> T,
    report_unreachable: bool,
    f: impl FnOnce(&mut GraphClient) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let Some(config) = ctx.falkordb.as_ref() else {
        return Ok(default());
    };
    let connection_config = config.connection_config();
    match gobby_core::falkor::with_graph(
        Some(&connection_config),
        &config.graph_name,
        None,
        |client| f(client).map(Some),
    ) {
        Ok((Some(value), ServiceState::Available)) => Ok(value),
        Ok((_, ServiceState::Unreachable { message })) if report_unreachable => {
            Err(GraphReadError::Unreachable { message }.into())
        }
        Ok((_, ServiceState::NotConfigured | ServiceState::Unreachable { .. })) => Ok(default()),
        Ok((None, ServiceState::Available)) => Err(GraphReadError::QueryFailed {
            message: "graph query returned no value".to_string(),
        }
        .into()),
        Err(error) => Err(GraphReadError::QueryFailed {
            message: format!("{error:#}"),
        }
        .into()),
    }
}
