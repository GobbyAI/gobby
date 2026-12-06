use std::collections::{BTreeMap, BTreeSet};

use gobby_core::hub_identity::lowest_free_ref;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use serde::de::DeserializeOwned;
use uuid::Uuid;

use super::layout::{Axis, Layout};
use super::model::{Error, ExpectedPanes, LayoutChange, Pane, Tab, Target, Workspace};

const WORKSPACE_MISSING: Error = Error::NotFound("Workspace does not exist");
const TAB_MISSING: Error = Error::NotFound("Tab does not exist");
const PANE_MISSING: Error = Error::NotFound("Pane does not exist");

fn decode<T: DeserializeOwned>(encoded: String) -> Result<T, Error> {
    Ok(serde_json::from_str(&encoded)?)
}

fn looks_like_ref(text: &str) -> bool {
    text.contains(':') || (!text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
}

pub(crate) async fn resolve(pool: &Pool, local: Uuid, reference: &str) -> Result<Target, Error> {
    let text = reference.trim();
    pool.transaction(None, async |tx| {
        if let Ok(id) = text.parse::<Uuid>() {
            return resolve_id(tx, id).await;
        }
        if !looks_like_ref(text) {
            let row = tx.query_opt(
                "SELECT to_jsonb(w)::text FROM workspaces w WHERE machine_id = $1 AND name = $2",
                &[&local, &text],
            )
            .await?;
            return resolve_children(
                tx,
                decode(row.ok_or(WORKSPACE_MISSING)?.get(0))?,
                None,
                None,
            )
            .await;
        }
        let parts: Vec<_> = text.split(':').collect();
        if parts.len() > 4
            || parts
                .iter()
                .any(|part| part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()))
        {
            return Err(Error::InvalidRef("Malformed workspace reference"));
        }
        let refs = parts
            .iter()
            .map(|part| part.parse::<i32>().map_err(|_| WORKSPACE_MISSING))
            .collect::<Result<Vec<_>, _>>()?;
        let (machine, workspace_ref) = if let [workspace_ref] = refs.as_slice() {
            (local, *workspace_ref)
        } else {
            let machine = tx
                .query_opt(
                    "SELECT m.id FROM machines m JOIN machines local
                     ON local.owner_user_id = m.owner_user_id
                     WHERE local.id = $1 AND m.ref = $2",
                    &[&local, &refs[0]],
                )
                .await?
                .ok_or(Error::NotFound("Node does not exist"))?
                .try_get(0)
                .map_err(TransactionError::from)?;
            (machine, refs[1])
        };
        let row = tx
            .query_opt(
                "SELECT to_jsonb(w)::text FROM workspaces w WHERE machine_id = $1 AND ref = $2",
                &[&machine, &workspace_ref],
            )
            .await?;
        let workspace = decode(row.ok_or(WORKSPACE_MISSING)?.get(0))?;
        resolve_children(tx, workspace, refs.get(2).copied(), refs.get(3).copied()).await
    })
    .await
}

async fn resolve_children(
    tx: &Transaction<'_>,
    workspace: Workspace,
    tab_ref: Option<i32>,
    pane_ref: Option<i32>,
) -> Result<Target, Error> {
    let Some(tab_ref) = tab_ref else {
        return Ok(Target {
            workspace,
            tab: None,
            pane: None,
        });
    };
    let row = tx
        .query_opt(
            "SELECT to_jsonb(t)::text FROM workspace_tabs t WHERE workspace_id = $1 AND ref = $2",
            &[&workspace.id, &tab_ref],
        )
        .await?;
    let tab: Tab = decode(row.ok_or(TAB_MISSING)?.get(0))?;
    let pane = match pane_ref {
        Some(reference) => {
            let row = tx
                .query_opt(
                    "SELECT to_jsonb(p)::text FROM workspace_panes p WHERE tab_id = $1 AND ref = $2",
                    &[&tab.id, &reference],
                )
                .await?;
            Some(decode(row.ok_or(PANE_MISSING)?.get(0))?)
        }
        None => None,
    };
    Ok(Target {
        workspace,
        tab: Some(tab),
        pane,
    })
}

async fn resolve_id(tx: &Transaction<'_>, id: Uuid) -> Result<Target, Error> {
    let pane: Option<Pane> = tx
        .query_opt(
            "SELECT to_jsonb(p)::text FROM workspace_panes p WHERE id = $1",
            &[&id],
        )
        .await?
        .map(|row| decode(row.get(0)))
        .transpose()?;
    let tab_id = pane.as_ref().map_or(id, |pane| pane.tab_id);
    let tab: Option<Tab> = tx
        .query_opt(
            "SELECT to_jsonb(t)::text FROM workspace_tabs t WHERE id = $1",
            &[&tab_id],
        )
        .await?
        .map(|row| decode(row.get(0)))
        .transpose()?;
    if pane.is_some() && tab.is_none() {
        return Err(TAB_MISSING);
    }
    let workspace_id = tab.as_ref().map_or(id, |tab| tab.workspace_id);
    let row = tx
        .query_opt(
            "SELECT to_jsonb(w)::text FROM workspaces w WHERE id = $1",
            &[&workspace_id],
        )
        .await?;
    let workspace = decode(row.ok_or(WORKSPACE_MISSING)?.get(0))?;
    Ok(Target {
        workspace,
        tab,
        pane,
    })
}

#[derive(Clone, Copy)]
enum Siblings {
    Workspaces,
    Tabs,
    Panes,
}

async fn free_ref(tx: &Transaction<'_>, siblings: Siblings, parent: Uuid) -> Result<i32, Error> {
    let query = match siblings {
        Siblings::Workspaces => "SELECT ref FROM workspaces WHERE machine_id = $1",
        Siblings::Tabs => "SELECT ref FROM workspace_tabs WHERE workspace_id = $1",
        Siblings::Panes => "SELECT ref FROM workspace_panes WHERE tab_id = $1",
    };
    let refs: Vec<_> = tx
        .query(query, &[&parent])
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    Ok(lowest_free_ref(&refs))
}

pub(crate) async fn create(
    pool: &Pool,
    machine: Uuid,
    name: Option<&str>,
) -> Result<(Workspace, bool), Error> {
    let name = name.unwrap_or("default").trim();
    if name.is_empty() || looks_like_ref(name) || name.parse::<Uuid>().is_ok() {
        return Err(Error::InvalidOp(
            "Workspace name is empty or reads as a reference",
        ));
    }
    pool.transaction(None, async |tx| {
        tx.query_opt(
            "SELECT id FROM machines WHERE id = $1 FOR UPDATE",
            &[&machine],
        )
        .await?
        .ok_or(Error::NotFound("Node does not exist"))?;
        let existing = tx
            .query_opt(
                "SELECT to_jsonb(w)::text FROM workspaces w WHERE machine_id = $1 AND name = $2",
                &[&machine, &name],
            )
            .await?;
        if let Some(row) = existing {
            return Ok((decode(row.get(0))?, false));
        }
        let reference = free_ref(tx, Siblings::Workspaces, machine).await?;
        let row = tx
            .query_one(
                "INSERT INTO workspaces AS w (id, machine_id, ref, name)
                 VALUES ($1, $2, $3, $4) RETURNING to_jsonb(w)::text",
                &[&Uuid::new_v4(), &machine, &reference, &name],
            )
            .await?;
        Ok((decode(row.get(0))?, true))
    })
    .await
}

async fn lock_workspaces(tx: &Transaction<'_>, ids: &[Uuid]) -> Result<(), Error> {
    let rows = tx
        .query(
            "SELECT id FROM workspaces WHERE id = ANY($1) ORDER BY id FOR UPDATE",
            &[&ids],
        )
        .await?;
    if rows.len() != ids.iter().collect::<BTreeSet<_>>().len() {
        return Err(WORKSPACE_MISSING);
    }
    Ok(())
}

async fn tab_home(tx: &Transaction<'_>, id: Uuid) -> Result<Uuid, Error> {
    let row = tx
        .query_opt(
            "SELECT workspace_id FROM workspace_tabs WHERE id = $1",
            &[&id],
        )
        .await?;
    Ok(row.ok_or(TAB_MISSING)?.get(0))
}

async fn pane_home(tx: &Transaction<'_>, id: Uuid) -> Result<Uuid, Error> {
    let row = tx
        .query_opt("SELECT tab_id FROM workspace_panes WHERE id = $1", &[&id])
        .await?;
    Ok(row.ok_or(PANE_MISSING)?.get(0))
}

async fn lock_tabs(tx: &Transaction<'_>, ids: &[Uuid]) -> Result<BTreeMap<Uuid, Tab>, Error> {
    let rows = tx
        .query(
            "SELECT id, workspace_id FROM workspace_tabs WHERE id = ANY($1)",
            &[&ids],
        )
        .await?;
    let homes: BTreeMap<Uuid, Uuid> = rows.iter().map(|row| (row.get(0), row.get(1))).collect();
    if ids.iter().any(|id| !homes.contains_key(id)) {
        return Err(TAB_MISSING);
    }
    lock_workspaces(tx, &homes.values().copied().collect::<Vec<_>>()).await?;
    let rows = tx
        .query(
            "SELECT to_jsonb(t)::text FROM workspace_tabs t
             WHERE id = ANY($1) ORDER BY id FOR UPDATE",
            &[&ids],
        )
        .await?;
    if rows.len() != homes.len() {
        return Err(TAB_MISSING);
    }
    rows.into_iter()
        .map(|row| {
            let tab: Tab = decode(row.get(0))?;
            if homes.get(&tab.id) != Some(&tab.workspace_id) {
                return Err(Error::NotFound(
                    "A tab moved to another workspace concurrently; retry",
                ));
            }
            Ok((tab.id, tab))
        })
        .collect()
}

async fn lock_pane_tabs(
    tx: &Transaction<'_>,
    panes: &[Uuid],
    extra_tabs: &[Uuid],
) -> Result<(Vec<Uuid>, BTreeMap<Uuid, Tab>), Error> {
    let mut homes = Vec::with_capacity(panes.len());
    for &pane in panes {
        homes.push(pane_home(tx, pane).await?);
    }
    let ids: Vec<_> = homes.iter().chain(extra_tabs).copied().collect();
    let tabs = lock_tabs(tx, &ids).await?;
    for (&pane, &home) in panes.iter().zip(&homes) {
        if pane_home(tx, pane).await? != home {
            return Err(Error::NotFound(
                "A pane moved to another tab concurrently; retry",
            ));
        }
    }
    Ok((homes, tabs))
}

pub(crate) async fn create_tab(
    pool: &Pool,
    workspace: Uuid,
    pane: Uuid,
    project: Uuid,
) -> Result<LayoutChange, Error> {
    pool.transaction(None, async |tx| {
        lock_workspaces(tx, &[workspace]).await?;
        let reference = free_ref(tx, Siblings::Tabs, workspace).await?;
        let layout = serde_json::to_string(&Layout::pane(pane))?;
        let tab_id = Uuid::new_v4();
        let row = tx
            .query_one(
                "INSERT INTO workspace_tabs AS t (id, workspace_id, ref, project_id, position, layout)
                 SELECT $1, $2, $3, $4, COALESCE(MAX(position) + 1, 0), $5::text::jsonb
                 FROM workspace_tabs WHERE workspace_id = $2
                 RETURNING to_jsonb(t)::text",
                &[&tab_id, &workspace, &reference, &project, &layout],
            )
            .await?;
        let tab = decode(row.get(0))?;
        let row = tx
            .query_one(
                "INSERT INTO workspace_panes AS p (id, tab_id, ref, owns_terminal)
                 VALUES ($1, $2, 0, false) RETURNING to_jsonb(p)::text",
                &[&pane, &tab_id],
            )
            .await?;
        Ok(LayoutChange {
            tabs: vec![tab],
            panes: vec![decode(row.get(0))?],
            ..LayoutChange::default()
        })
    })
    .await
}

async fn write_positions(tx: &Transaction<'_>, order: &[Uuid]) -> Result<LayoutChange, Error> {
    let mut tabs = Vec::with_capacity(order.len());
    for (position, id) in order.iter().enumerate() {
        let position = i32::try_from(position)
            .map_err(|_| Error::InvalidOp("Tab position is out of range"))?;
        let row = tx
            .query_one(
                "UPDATE workspace_tabs AS t SET position = $2, updated_at = now()
                 WHERE id = $1 RETURNING to_jsonb(t)::text",
                &[id, &position],
            )
            .await?;
        tabs.push(decode(row.get(0))?);
    }
    Ok(LayoutChange {
        tabs,
        ..LayoutChange::default()
    })
}

pub(crate) async fn reorder_tabs(
    pool: &Pool,
    workspace: Uuid,
    order: &[Uuid],
) -> Result<LayoutChange, Error> {
    let requested: BTreeSet<Uuid> = order.iter().copied().collect();
    if requested.len() != order.len() {
        return Err(Error::InvalidOp("Tab order names a tab more than once"));
    }
    pool.transaction(None, async |tx| {
        lock_workspaces(tx, &[workspace]).await?;
        let current: BTreeSet<Uuid> = tx
            .query(
                "SELECT id FROM workspace_tabs WHERE workspace_id = $1 ORDER BY id FOR UPDATE",
                &[&workspace],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        if requested != current {
            return Err(Error::Busy("Tabs changed since the order was read"));
        }
        write_positions(tx, order).await
    })
    .await
}

pub(crate) async fn move_tab(
    pool: &Pool,
    tab: Uuid,
    target: Uuid,
    position: i64,
) -> Result<LayoutChange, Error> {
    pool.transaction(None, async |tx| {
        let source = tab_home(tx, tab).await?;
        lock_workspaces(tx, &[source, target]).await?;
        let home = tab_home(tx, tab).await?;
        if home != source && home != target {
            return Err(Error::NotFound(
                "A tab moved to another workspace concurrently; retry",
            ));
        }
        tx.query(
            "SELECT id FROM workspace_tabs WHERE workspace_id = $1 OR id = $2
             ORDER BY id FOR UPDATE",
            &[&target, &tab],
        )
        .await?;
        if home != target {
            let reference = free_ref(tx, Siblings::Tabs, target).await?;
            tx.execute(
                "UPDATE workspace_tabs SET workspace_id = $1, ref = $2 WHERE id = $3",
                &[&target, &reference, &tab],
            )
            .await?;
            clear_tab_focus(tx, home, tab).await?;
        }
        let mut order: Vec<Uuid> = tx
            .query(
                "SELECT id FROM workspace_tabs WHERE workspace_id = $1 AND id <> $2
                 ORDER BY position, ref",
                &[&target, &tab],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        let position = usize::try_from(position.max(0)).unwrap_or(usize::MAX);
        order.insert(position.min(order.len()), tab);
        write_positions(tx, &order).await
    })
    .await
}

async fn write_layout(tx: &Transaction<'_>, tab: Uuid, layout: Layout) -> Result<Tab, Error> {
    layout.validate()?;
    let layout = serde_json::to_string(&layout)?;
    let row = tx
        .query_one(
            "UPDATE workspace_tabs AS t SET layout = $2::text::jsonb, updated_at = now()
             WHERE id = $1 RETURNING to_jsonb(t)::text",
            &[&tab, &layout],
        )
        .await?;
    decode(row.get(0))
}

async fn clear_tab_focus(tx: &Transaction<'_>, workspace: Uuid, tab: Uuid) -> Result<(), Error> {
    tx.execute(
        "UPDATE workspaces SET focused_tab_id = NULL, updated_at = now()
         WHERE id = $1 AND focused_tab_id = $2",
        &[&workspace, &tab],
    )
    .await?;
    Ok(())
}

async fn delete_tab(tx: &Transaction<'_>, tab: &Tab) -> Result<(), Error> {
    tx.execute("DELETE FROM workspace_tabs WHERE id = $1", &[&tab.id])
        .await?;
    clear_tab_focus(tx, tab.workspace_id, tab.id).await
}

async fn drop_from_layout(
    tx: &Transaction<'_>,
    tab: Tab,
    pane: Uuid,
    change: &mut LayoutChange,
) -> Result<(), Error> {
    if let Some(layout) = tab.layout.clone().without(pane) {
        if tab.focused_pane_id == Some(pane) {
            tx.execute(
                "UPDATE workspace_tabs SET focused_pane_id = NULL WHERE id = $1",
                &[&tab.id],
            )
            .await?;
        }
        change.tabs.push(write_layout(tx, tab.id, layout).await?);
    } else {
        delete_tab(tx, &tab).await?;
        change.removed_tabs.push(tab);
    }
    Ok(())
}

pub(crate) async fn swap_panes(pool: &Pool, first: Uuid, second: Uuid) -> Result<Tab, Error> {
    pool.transaction(None, async |tx| {
        let (homes, mut tabs) = lock_pane_tabs(tx, &[first, second], &[]).await?;
        if homes[0] != homes[1] {
            return Err(Error::InvalidOp("Only panes in the same tab can swap"));
        }
        let tab = tabs.remove(&homes[0]).ok_or(TAB_MISSING)?;
        write_layout(tx, tab.id, tab.layout.swap(first, second)).await
    })
    .await
}

pub(crate) async fn move_pane(
    pool: &Pool,
    pane: Uuid,
    target: Uuid,
    beside: Option<Uuid>,
    axis: Axis,
) -> Result<LayoutChange, Error> {
    if beside == Some(pane) {
        return Err(Error::InvalidOp("A pane cannot move beside itself"));
    }
    pool.transaction(None, async |tx| {
        let (homes, mut tabs) = lock_pane_tabs(tx, &[pane], &[target]).await?;
        let home = homes[0];
        let tab = tabs.remove(&target).ok_or(TAB_MISSING)?;
        let mut change = LayoutChange::default();
        let (layout, row) = if home == target {
            let row = tx
                .query_opt(
                    "SELECT to_jsonb(p)::text FROM workspace_panes p WHERE id = $1",
                    &[&pane],
                )
                .await?;
            (tab.layout.without(pane), row)
        } else {
            let reference = free_ref(tx, Siblings::Panes, target).await?;
            let row = tx
                .query_opt(
                    "UPDATE workspace_panes AS p SET tab_id = $1, ref = $2, updated_at = now()
                     WHERE id = $3 RETURNING to_jsonb(p)::text",
                    &[&target, &reference, &pane],
                )
                .await?;
            drop_from_layout(
                tx,
                tabs.remove(&home).ok_or(TAB_MISSING)?,
                pane,
                &mut change,
            )
            .await?;
            (Some(tab.layout), row)
        };
        let layout = Layout::place(layout, pane, beside, axis)?;
        change.tabs.push(write_layout(tx, target, layout).await?);
        change.panes.push(decode(row.ok_or(PANE_MISSING)?.get(0))?);
        Ok(change)
    })
    .await
}

pub(crate) async fn remove_pane(pool: &Pool, pane: Uuid) -> Result<LayoutChange, Error> {
    pool.transaction(None, async |tx| {
        let (homes, mut tabs) = lock_pane_tabs(tx, &[pane], &[]).await?;
        let row = tx
            .query_opt(
                "DELETE FROM workspace_panes AS p WHERE id = $1 RETURNING to_jsonb(p)::text",
                &[&pane],
            )
            .await?;
        let mut change = LayoutChange {
            removed_panes: vec![decode(row.ok_or(PANE_MISSING)?.get(0))?],
            ..LayoutChange::default()
        };
        drop_from_layout(
            tx,
            tabs.remove(&homes[0]).ok_or(TAB_MISSING)?,
            pane,
            &mut change,
        )
        .await?;
        Ok(change)
    })
    .await
}

pub(crate) async fn close_tab(
    pool: &Pool,
    id: Uuid,
    expected: Option<&ExpectedPanes>,
) -> Result<LayoutChange, Error> {
    pool.transaction(None, async |tx| {
        let tab = lock_tabs(tx, &[id]).await?.remove(&id).ok_or(TAB_MISSING)?;
        if let Some(expected) = expected {
            let rows = tx
                .query(
                    "SELECT p.id, p.terminal_id FROM workspace_panes p
                     WHERE p.tab_id = $1 ORDER BY p.id FOR UPDATE OF p",
                    &[&id],
                )
                .await?;
            let current: ExpectedPanes = rows.iter().map(|row| (row.get(0), row.get(1))).collect();
            if &current != expected {
                return Err(Error::Busy("Panes changed since they were read"));
            }
        }
        let rows = tx
            .query(
                "DELETE FROM workspace_panes AS p WHERE tab_id = $1 RETURNING to_jsonb(p)::text",
                &[&id],
            )
            .await?;
        let removed_panes = rows
            .into_iter()
            .map(|row| decode(row.get(0)))
            .collect::<Result<_, _>>()?;
        delete_tab(tx, &tab).await?;
        Ok(LayoutChange {
            removed_tabs: vec![tab],
            removed_panes,
            ..LayoutChange::default()
        })
    })
    .await
}

pub(crate) async fn set_focus_hints(
    pool: &Pool,
    workspace: Uuid,
    project: Option<Uuid>,
    tab: Option<Uuid>,
    pane: Option<Uuid>,
) -> Result<(Workspace, Option<Tab>), Error> {
    pool.transaction(None, async |tx| {
        write_focus(tx, workspace, project, tab, pane).await
    })
    .await
}

pub(crate) async fn select(
    pool: &Pool,
    workspace: Uuid,
    tab: Uuid,
) -> Result<(Workspace, Option<Tab>), Error> {
    pool.transaction(None, async |tx| {
        lock_workspaces(tx, &[workspace]).await?;
        let row = tx
            .query_opt(
                "SELECT project_id, focused_pane_id FROM workspace_tabs WHERE id = $1",
                &[&tab],
            )
            .await?
            .ok_or(TAB_MISSING)?;
        write_focus(tx, workspace, Some(row.get(0)), Some(tab), row.get(1)).await
    })
    .await
}

async fn write_focus(
    tx: &Transaction<'_>,
    workspace: Uuid,
    project: Option<Uuid>,
    tab: Option<Uuid>,
    pane: Option<Uuid>,
) -> Result<(Workspace, Option<Tab>), Error> {
    if tab.is_none() && pane.is_some() {
        return Err(Error::InvalidOp("A focused pane needs its focused tab"));
    }
    let row = tx
        .query_opt(
            "UPDATE workspaces AS w SET focused_project_id = $2, focused_tab_id = $3,
             updated_at = now() WHERE id = $1 RETURNING to_jsonb(w)::text",
            &[&workspace, &project, &tab],
        )
        .await?;
    let updated = decode(row.ok_or(WORKSPACE_MISSING)?.get(0))?;
    let Some(tab) = tab else {
        return Ok((updated, None));
    };
    let row = tx
        .query_opt(
            "UPDATE workspace_tabs AS t SET focused_pane_id = $3, updated_at = now()
             WHERE id = $1 AND workspace_id = $2 AND ($3::uuid IS NULL OR EXISTS (
                 SELECT 1 FROM workspace_panes WHERE id = $3 AND tab_id = $1
             )) RETURNING to_jsonb(t)::text",
            &[&tab, &workspace, &pane],
        )
        .await?;
    let row = row.ok_or(Error::InvalidOp(
        "Focus hints name a tab or pane outside the workspace",
    ))?;
    Ok((updated, Some(decode(row.get(0))?)))
}
