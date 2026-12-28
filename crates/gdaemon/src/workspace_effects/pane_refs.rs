use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gobby_core::postgres_pool::Pool;
use gobby_terminals::{control::ControlClient, direct_pane_refs::DirectPaneRefs};
use tokio::{sync::watch, time::timeout};
use uuid::Uuid;

const BUDGET: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub(crate) struct Publisher {
    home: PathBuf,
    notice: watch::Sender<()>,
}

pub(crate) struct LayoutEdit {
    publisher: Publisher,
    _lock: File,
}

impl Drop for LayoutEdit {
    fn drop(&mut self) {
        self.publisher.refresh();
    }
}

impl Publisher {
    pub(crate) fn refresh(&self) {
        let _ = self.notice.send(());
    }

    pub(crate) async fn begin_layout_edit(&self) -> anyhow::Result<LayoutEdit> {
        let home = self.home.clone();
        let lock = tokio::task::spawn_blocking(move || DirectPaneRefs::write_lock(&home)).await??;
        let edit = LayoutEdit {
            publisher: self.clone(),
            _lock: lock,
        };
        DirectPaneRefs::invalidate(&self.home)?;
        Ok(edit)
    }
}

/// The broker owns the sender. A single publisher refreshes after startup and for
/// committed workspace events from either route owner, even without viewers.
pub(crate) fn start(pool: Arc<Pool>, home: PathBuf, machine: Uuid) -> Publisher {
    let (notice, mut committed) = watch::channel(());
    let publisher = Publisher {
        home: home.clone(),
        notice,
    };
    tokio::spawn(async move {
        loop {
            if refresh_locked(&pool, &home, machine).await.is_err() {
                tracing::warn!(target: "gobby.workspace", "Could not refresh the local pane map");
            }
            if committed.changed().await.is_err() {
                break;
            }
        }
    });
    publisher
}

async fn refresh_locked(pool: &Pool, home: &Path, machine: Uuid) -> anyhow::Result<()> {
    let lock_home = home.to_owned();
    let _lock =
        tokio::task::spawn_blocking(move || DirectPaneRefs::write_lock(&lock_home)).await??;
    let result = refresh(pool, home, machine).await;
    if result.is_err() {
        let map_home = home.to_owned();
        let invalidated =
            tokio::task::spawn_blocking(move || DirectPaneRefs::invalidate(&map_home)).await;
        if !matches!(invalidated, Ok(Ok(()))) {
            tracing::warn!(target: "gobby.workspace", "Could not invalidate the local pane map");
        }
    }
    result
}

async fn refresh(pool: &Pool, home: &Path, machine: Uuid) -> anyhow::Result<()> {
    let client = timeout(BUDGET, ControlClient::connect_local(home)).await??;
    let epoch = client
        .host_epoch()
        .filter(|epoch| !epoch.is_empty())
        .ok_or_else(|| anyhow::anyhow!("terminal host epoch unavailable"))?
        .to_owned();
    drop(client);
    let rows = timeout(
        BUDGET,
        pool.transaction(None, async |tx| -> anyhow::Result<_> {
            Ok(tx
                .query(
                    "SELECT m.ref, w.ref, t.ref, p.ref, p.terminal_id
               FROM machines m
               LEFT JOIN workspaces w ON w.machine_id = m.id
               LEFT JOIN workspace_tabs t ON t.workspace_id = w.id
               LEFT JOIN workspace_panes p ON p.tab_id = t.id AND p.terminal_id IS NOT NULL
              WHERE m.id = $1",
                    &[&machine],
                )
                .await?)
        }),
    )
    .await??;
    let node: i32 = rows
        .first()
        .ok_or_else(|| anyhow::anyhow!("local machine is missing"))?
        .try_get(0)?;
    let mut panes = BTreeMap::new();
    for row in rows {
        let Some(terminal) = row.try_get::<_, Option<Uuid>>(4)? else {
            continue;
        };
        let workspace: i32 = row.try_get(1)?;
        let tab: i32 = row.try_get(2)?;
        let pane: i32 = row.try_get(3)?;
        if panes
            .insert(format!("{node}:{workspace}:{tab}:{pane}"), terminal)
            .is_some()
        {
            anyhow::bail!("duplicate local pane reference");
        }
    }
    let refs = DirectPaneRefs::new(epoch, node, panes);
    let home = home.to_owned();
    tokio::task::spawn_blocking(move || refs.publish(&home)).await??;
    Ok(())
}
