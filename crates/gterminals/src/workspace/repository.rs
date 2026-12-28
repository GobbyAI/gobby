use std::collections::{BTreeMap, BTreeSet};

use gobby_core::hub_identity::lowest_free_ref;
use gobby_core::postgres_pool::{Pool, Transaction};
use serde::de::DeserializeOwned;
use uuid::Uuid;

use super::layout::{Arrangement, Axis, Layout};
use super::model::{
    Error, ExpectedPanes, LayoutChange, Node, Pane, Tab, Target, Workspace, python_repr,
};
use super::occupancy::{self, Scope};

mod spawn_reservation;
pub(super) use spawn_reservation::reserve_spawn_pane;

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "dormant workspace row operations")
)]
pub(crate) mod rows;

// workspaces.py:208–211
fn missing(kind: &str, reference: impl std::fmt::Display) -> Error {
    Error::NotFound(format!("{kind} {reference} not found").into())
}

fn decode<T: DeserializeOwned>(encoded: String) -> Result<T, Error> {
    Ok(serde_json::from_str(&encoded)?)
}

fn looks_like_ref(text: &str) -> bool {
    text.contains(':') || (!text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
}

fn workspace_name(raw_name: &str) -> Result<&str, Error> {
    let name = raw_name.trim();
    if name.is_empty() || looks_like_ref(name) || name.parse::<Uuid>().is_ok() {
        return Err(Error::InvalidOp(
            format!(
                "Workspace name {} is empty or reads as a ref or uuid",
                python_repr(raw_name)
            )
            .into(),
        ));
    }
    Ok(name)
}

pub(crate) async fn resolve(pool: &Pool, local: Uuid, reference: &str) -> Result<Target, Error> {
    resolve_with_scope(pool, local, reference, false).await
}

/// Resolve a workspace address without loading rows owned by another machine.
pub(super) async fn resolve_local(
    pool: &Pool,
    local: Uuid,
    reference: &str,
) -> Result<Target, Error> {
    resolve_with_scope(pool, local, reference, true).await
}

async fn resolve_with_scope(
    pool: &Pool,
    local: Uuid,
    reference: &str,
    local_only: bool,
) -> Result<Target, Error> {
    let text = reference.trim();
    pool.transaction_with_local(Some(super::STATEMENT_LIMIT), None, async |tx| {
        if let Ok(id) = text.parse::<Uuid>() {
            if local_only {
                let row = tx
                    .query_opt(
                        "SELECT to_jsonb(w)::text FROM workspaces w WHERE id = $1 AND machine_id = $2",
                        &[&id, &local],
                    )
                    .await?
                    .ok_or_else(|| missing("Workspace", python_repr(text)))?;
                return Ok(Target {
                    workspace: decode(row.get(0))?,
                    tab: None,
                    pane: None,
                    node: local_node(tx, local).await?,
                });
            }
            return resolve_id(tx, id).await;
        }
        let quoted = python_repr(text);
        if !looks_like_ref(text) {
            let node = local_node(tx, local).await?;
            let row = tx.query_opt(
                "SELECT to_jsonb(w)::text FROM workspaces w WHERE machine_id = $1 AND name = $2",
                &[&local, &text],
            )
            .await?;
            // workspaces.py:398–400
            let workspace = decode(row.ok_or_else(|| missing("Workspace", &quoted))?.get(0))?;
            return Ok(Target {
                workspace,
                tab: None,
                pane: None,
                node,
            });
        }
        let parts: Vec<_> = text.split(':').collect();
        if parts.len() > 4
            || parts
                .iter()
                .any(|part| part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()))
        {
            // workspaces.py:95–98
            return Err(Error::InvalidRef(
                format!("Malformed workspace ref {quoted}").into(),
            ));
        }
        let local_node = local_node(tx, local).await?;
        let (node, refs) = if let [node_ref, refs @ ..] = parts.as_slice()
            && !refs.is_empty()
        {
            let missing_node = || missing("Node", python_repr(node_ref));
            // Native range guard: PostgreSQL refs are signed 32-bit, so a
            // larger decimal ref cannot name a node (workspaces.py:370).
            let node_ref = node_ref.parse::<i32>().map_err(|_| missing_node())?;
            let row = tx
                .query_opt(
                    "SELECT m.id, m.ref, m.hostname FROM machines m JOIN machines local
                     ON local.owner_user_id = m.owner_user_id
                     WHERE local.id = $1 AND m.ref = $2 AND (NOT $3 OR m.id = local.id)",
                    &[&local, &node_ref, &local_only],
                )
                .await?
                .ok_or_else(missing_node)?;
            (
                Node {
                    id: row.get(0),
                    reference: row.get(1),
                    hostname: row.get(2),
                },
                refs,
            )
        } else {
            (local_node, parts.as_slice())
        };
        // All stored refs are signed 32-bit. An out-of-range numeric component
        // cannot match the corresponding row (workspaces.py:388–414).
        let workspace_ref = refs[0]
            .parse::<i32>()
            .map_err(|_| missing("Workspace", &quoted))?;
        let row = tx
            .query_opt(
                "SELECT to_jsonb(w)::text FROM workspaces w WHERE machine_id = $1 AND ref = $2",
                &[&node.id, &workspace_ref],
            )
            .await?;
        // workspaces.py:398
        let workspace = decode(row.ok_or_else(|| missing("Workspace", &quoted))?.get(0))?;
        resolve_children(tx, workspace, node, &refs[1..], &quoted).await
    })
    .await
}

async fn resolve_children(
    tx: &Transaction<'_>,
    workspace: Workspace,
    node: Node,
    refs: &[&str],
    quoted: &str,
) -> Result<Target, Error> {
    let Some(tab_ref) = refs.first() else {
        return Ok(Target {
            workspace,
            tab: None,
            pane: None,
            node,
        });
    };
    let tab_ref = tab_ref.parse::<i32>().map_err(|_| missing("Tab", quoted))?;
    let row = tx
        .query_opt(
            "SELECT to_jsonb(t)::text FROM workspace_tabs t WHERE workspace_id = $1 AND ref = $2",
            &[&workspace.id, &tab_ref],
        )
        .await?;
    // workspaces.py:400–406
    let tab: Tab = decode(row.ok_or_else(|| missing("Tab", quoted))?.get(0))?;
    let pane = match refs.get(1) {
        Some(reference) => {
            let reference = reference
                .parse::<i32>()
                .map_err(|_| missing("Pane", quoted))?;
            let row = tx
                .query_opt(
                    "SELECT to_jsonb(p)::text FROM workspace_panes p WHERE tab_id = $1 AND ref = $2",
                    &[&tab.id, &reference],
                )
                .await?;
            // workspaces.py:408–414
            Some(decode(row.ok_or_else(|| missing("Pane", quoted))?.get(0))?)
        }
        None => None,
    };
    Ok(Target {
        workspace,
        tab: Some(tab),
        pane,
        node,
    })
}

async fn find_node(tx: &Transaction<'_>, id: Uuid) -> Result<Option<Node>, Error> {
    Ok(tx
        .query_opt("SELECT ref, hostname FROM machines WHERE id = $1", &[&id])
        .await?
        .map(|row| Node {
            id,
            reference: row.get(0),
            hostname: row.get(1),
        }))
}

async fn local_node(tx: &Transaction<'_>, id: Uuid) -> Result<Node, Error> {
    // workspaces.py:353–356
    find_node(tx, id)
        .await?
        .ok_or_else(|| Error::NotFound(format!("Local machine {id} is not registered").into()))
}

async fn resolve_id(tx: &Transaction<'_>, id: Uuid) -> Result<Target, Error> {
    // workspaces.py:425–427
    let missing_id = || Error::NotFound(format!("No workspace, tab, or pane has id {id}").into());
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
        return Err(missing_id());
    }
    let workspace_id = tab.as_ref().map_or(id, |tab| tab.workspace_id);
    let row = tx
        .query_opt(
            "SELECT to_jsonb(w)::text FROM workspaces w WHERE id = $1",
            &[&workspace_id],
        )
        .await?;
    let workspace: Workspace = decode(row.ok_or_else(missing_id)?.get(0))?;
    let node = find_node(tx, workspace.machine_id)
        .await?
        .ok_or_else(missing_id)?;
    Ok(Target {
        workspace,
        tab,
        pane,
        node,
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

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TERM-2 commit 9 claims workspace_op")
)]
pub(crate) async fn create(
    pool: &Pool,
    machine: Uuid,
    name: Option<&str>,
) -> Result<(Workspace, bool), Error> {
    let name = workspace_name(name.unwrap_or("default"))?;
    pool.transaction(None, async |tx| {
        tx.query_opt(
            "SELECT id FROM machines WHERE id = $1 FOR UPDATE",
            &[&machine],
        )
        .await?
        // workspaces.py:214–220, 437
        .ok_or_else(|| missing("machines", machine))?;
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
    let locked: BTreeSet<Uuid> = rows.iter().map(|row| row.get(0)).collect();
    let requested: BTreeSet<Uuid> = ids.iter().copied().collect();
    if let Some(id) = requested.difference(&locked).next() {
        // workspaces.py:214–220
        return Err(missing("workspaces", id));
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
    // workspaces.py:578, 583
    Ok(row.ok_or_else(|| missing("Tab", id))?.get(0))
}

async fn pane_home(tx: &Transaction<'_>, id: Uuid) -> Result<Uuid, Error> {
    let row = tx
        .query_opt("SELECT tab_id FROM workspace_panes WHERE id = $1", &[&id])
        .await?;
    // workspaces.py:228–230
    Ok(row.ok_or_else(|| missing("Pane", id))?.get(0))
}

async fn lock_tabs(tx: &Transaction<'_>, ids: &[Uuid]) -> Result<BTreeMap<Uuid, Tab>, Error> {
    let rows = tx
        .query(
            "SELECT id, workspace_id FROM workspace_tabs WHERE id = ANY($1)",
            &[&ids],
        )
        .await?;
    let homes: BTreeMap<Uuid, Uuid> = rows.iter().map(|row| (row.get(0), row.get(1))).collect();
    if let Some(id) = ids.iter().find(|id| !homes.contains_key(*id)) {
        // workspaces.py:295–297
        return Err(missing("Tab", id));
    }
    lock_workspaces(tx, &homes.values().copied().collect::<Vec<_>>()).await?;
    let rows = tx
        .query(
            "SELECT to_jsonb(t)::text FROM workspace_tabs t
             WHERE id = ANY($1) ORDER BY id FOR UPDATE",
            &[&ids],
        )
        .await?;
    let tabs: BTreeMap<Uuid, Tab> = rows
        .into_iter()
        .map(|row| {
            let tab: Tab = decode(row.get(0))?;
            Ok::<_, Error>((tab.id, tab))
        })
        .collect::<Result<_, _>>()?;
    for (id, home) in homes {
        // workspaces.py:214–220, 298–304
        let tab = tabs.get(&id).ok_or_else(|| missing("workspace_tabs", id))?;
        if tab.workspace_id != home {
            return Err(Error::NotFound(
                "A tab moved to another workspace concurrently; retry".into(),
            ));
        }
    }
    Ok(tabs)
}

fn take_locked_tab(tabs: &mut BTreeMap<Uuid, Tab>, id: Uuid) -> Result<Tab, Error> {
    // Native guard: the caller can consume each successfully locked row only once.
    tabs.remove(&id).ok_or_else(|| missing("Tab", id))
}

pub(super) async fn lock_pane_tabs(
    tx: &Transaction<'_>,
    panes: &[Uuid],
    extra_tabs: &[Uuid],
    expected: Option<&ExpectedPanes>,
) -> Result<(Vec<Uuid>, BTreeMap<Uuid, Tab>), Error> {
    // A pane the guard read and that is gone now changed during its probe.
    let home = async |pane| match pane_home(tx, pane).await {
        Err(Error::NotFound(_)) if expected.is_some_and(|read| read.contains_key(&pane)) => {
            Err(occupancy::changed())
        }
        other => other,
    };
    let mut homes = Vec::with_capacity(panes.len());
    for &pane in panes {
        homes.push(home(pane).await?);
    }
    let ids: Vec<_> = homes.iter().chain(extra_tabs).copied().collect();
    let tabs = lock_tabs(tx, &ids).await?;
    for (&pane, &expected_home) in panes.iter().zip(&homes) {
        if home(pane).await? != expected_home {
            // workspaces.py:308–315
            return Err(Error::NotFound(
                "A pane moved to another tab concurrently; retry".into(),
            ));
        }
    }
    occupancy::recheck(tx, Scope::Panes(panes), expected).await?;
    Ok((homes, tabs))
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TERM-2 commit 9 claims workspace_op")
)]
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
        // Native range guard: PostgreSQL stores positions as signed 32-bit integers.
        let position = i32::try_from(position)
            .map_err(|_| Error::InvalidOp("Tab position is out of range".into()))?;
        let row = tx
            .query_opt(
                "UPDATE workspace_tabs AS t SET position = $2, updated_at = now()
                 WHERE id = $1 RETURNING to_jsonb(t)::text",
                &[id, &position],
            )
            .await?;
        // workspaces.py:319–333
        tabs.push(decode(row.ok_or_else(|| missing("Tab", id))?.get(0))?);
    }
    Ok(LayoutChange {
        tabs,
        ..LayoutChange::default()
    })
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TERM-2 commit 9 claims workspace_op")
)]
pub(crate) async fn reorder_tabs(
    pool: &Pool,
    workspace: Uuid,
    order: &[Uuid],
) -> Result<LayoutChange, Error> {
    let requested: BTreeSet<Uuid> = order.iter().copied().collect();
    if requested.len() != order.len() {
        // workspaces.py:624
        return Err(Error::InvalidOp(
            "Tab order names a tab more than once".into(),
        ));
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
            // workspaces.py:632
            return Err(Error::Busy(
                "Tabs changed since the order was read; retry".into(),
            ));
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
    expected: Option<&ExpectedPanes>,
) -> Result<LayoutChange, Error> {
    pool.transaction(None, async |tx| {
        let source = tab_home(tx, tab).await?;
        lock_workspaces(tx, &[source, target]).await?;
        let home = tab_home(tx, tab).await?;
        if home != source && home != target {
            // workspaces.py:587
            return Err(Error::NotFound(
                format!("Tab {tab} moved concurrently; retry").into(),
            ));
        }
        tx.query(
            "SELECT id FROM workspace_tabs WHERE workspace_id = $1 OR id = $2
             ORDER BY id FOR UPDATE",
            &[&target, &tab],
        )
        .await?;
        occupancy::recheck(tx, Scope::Tab(tab), expected).await?;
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
        .query_opt(
            "UPDATE workspace_tabs AS t SET layout = $2::text::jsonb, updated_at = now()
             WHERE id = $1 RETURNING to_jsonb(t)::text",
            &[&tab, &layout],
        )
        .await?;
    // workspaces.py:247–252
    decode(row.ok_or_else(|| missing("Tab", tab))?.get(0))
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
    panes: &[Uuid],
    change: &mut LayoutChange,
) -> Result<(), Error> {
    // workspaces.py:269–283
    let layout = panes
        .iter()
        .try_fold(tab.layout.clone(), |layout, &pane| layout.without(pane));
    if let Some(layout) = layout {
        if tab
            .focused_pane_id
            .is_some_and(|focused| panes.contains(&focused))
        {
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

pub(crate) async fn swap_panes(
    pool: &Pool,
    first: Uuid,
    second: Uuid,
    expected: Option<&ExpectedPanes>,
) -> Result<Tab, Error> {
    pool.transaction(None, async |tx| {
        let (homes, mut tabs) = lock_pane_tabs(tx, &[first, second], &[], expected).await?;
        if homes[0] != homes[1] {
            // workspaces.py:718
            return Err(Error::InvalidOp(
                "Only panes in the same tab can swap".into(),
            ));
        }
        let tab = take_locked_tab(&mut tabs, homes[0])?;
        write_layout(tx, tab.id, tab.layout.swap(first, second)).await
    })
    .await
}

pub(super) fn refuse_beside_itself(pane: Uuid, beside: Option<Uuid>) -> Result<(), Error> {
    if beside == Some(pane) {
        // workspaces.py:742
        return Err(Error::InvalidOp("A pane cannot move beside itself".into()));
    }
    Ok(())
}

pub(crate) async fn move_pane(
    pool: &Pool,
    pane: Uuid,
    target: Uuid,
    beside: Option<Uuid>,
    axis: Axis,
    expected: Option<&ExpectedPanes>,
) -> Result<LayoutChange, Error> {
    refuse_beside_itself(pane, beside)?;
    pool.transaction(None, async |tx| {
        let (homes, mut tabs) = lock_pane_tabs(tx, &[pane], &[target], expected).await?;
        let home = homes[0];
        let tab = take_locked_tab(&mut tabs, target)?;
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
            drop_from_layout(tx, take_locked_tab(&mut tabs, home)?, &[pane], &mut change).await?;
            (Some(tab.layout), row)
        };
        let layout = Layout::place(layout, pane, beside, axis)?;
        change.tabs.push(write_layout(tx, target, layout).await?);
        // workspaces.py:763–766
        change
            .panes
            .push(decode(row.ok_or_else(|| missing("Pane", pane))?.get(0))?);
        Ok(change)
    })
    .await
}

pub(crate) async fn remove_pane(
    pool: &Pool,
    pane: Uuid,
    expected: Option<&ExpectedPanes>,
) -> Result<LayoutChange, Error> {
    pool.transaction(None, async |tx| {
        let (homes, mut tabs) = lock_pane_tabs(tx, &[pane], &[], expected).await?;
        remove_locked_pane(tx, pane, take_locked_tab(&mut tabs, homes[0])?).await
    })
    .await
}

pub(crate) async fn close_tab(
    pool: &Pool,
    id: Uuid,
    expected: Option<&ExpectedPanes>,
) -> Result<LayoutChange, Error> {
    pool.transaction(None, async |tx| {
        let tab = take_locked_tab(&mut lock_tabs(tx, &[id]).await?, id)?;
        occupancy::recheck(tx, Scope::Tab(id), expected).await?;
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

/// Rearranges a tab without changing any pane or terminal identity (workspaces.py:779).
pub(crate) async fn rebalance(
    pool: &Pool,
    id: Uuid,
    columns: i64,
    rows: Option<i64>,
    arrangement: &str,
    expected: Option<&ExpectedPanes>,
) -> Result<Tab, Error> {
    pool.transaction(None, async |tx| {
        let tab = take_locked_tab(&mut lock_tabs(tx, &[id]).await?, id)?;
        occupancy::recheck(tx, Scope::Tab(id), expected).await?;
        // Python names the arrangement as an argument, so it is checked first.
        let arrangement = Arrangement::try_from(arrangement)?;
        let layout = tab.layout.balanced(columns, rows, arrangement)?;
        write_layout(tx, id, layout).await
    })
    .await
}

/// Deletes a workspace with its tabs and panes; its ref becomes free (workspaces.py close).
pub(crate) async fn close(
    pool: &Pool,
    workspace: Uuid,
    expected: Option<&ExpectedPanes>,
) -> Result<Workspace, Error> {
    pool.transaction(None, async |tx| {
        lock_workspaces(tx, &[workspace]).await?;
        tx.query(
            "SELECT id FROM workspace_tabs WHERE workspace_id = $1 ORDER BY id FOR UPDATE",
            &[&workspace],
        )
        .await?;
        occupancy::recheck(tx, Scope::Workspace(workspace), expected).await?;
        let row = tx
            .query_opt(
                "DELETE FROM workspaces AS w WHERE id = $1 RETURNING to_jsonb(w)::text",
                &[&workspace],
            )
            .await?;
        decode(row.ok_or_else(|| missing("Workspace", workspace))?.get(0))
    })
    .await
}

/// Deletes the `dead` panes of a workspace whose terminal is still settled, collapsing
/// their splits and removing emptied tabs (workspaces.py sweep_dead_panes).
pub(crate) async fn sweep(
    pool: &Pool,
    workspace: Uuid,
    dead: &[Uuid],
) -> Result<LayoutChange, Error> {
    pool.transaction_with_local(Some(super::STATEMENT_LIMIT), None, async |tx| {
        lock_workspaces(tx, &[workspace]).await?;
        let tabs = tx
            .query(
                "SELECT to_jsonb(t)::text FROM workspace_tabs t
                 WHERE workspace_id = $1 ORDER BY id FOR UPDATE",
                &[&workspace],
            )
            .await?
            .into_iter()
            .map(|row| decode::<Tab>(row.get(0)))
            .collect::<Result<Vec<_>, _>>()?;
        let mut change = LayoutChange::default();
        if dead.is_empty() {
            return Ok(change);
        }
        // Re-check liveness in the delete: a spawn that bound its terminal after the
        // candidates were read survives. A pane that left the workspace is not swept.
        let removed = tx
            .query(
                "DELETE FROM workspace_panes AS p
                 WHERE p.id = ANY($1)
                   AND p.tab_id IN (SELECT id FROM workspace_tabs WHERE workspace_id = $2)
                   AND NOT EXISTS (
                       SELECT 1 FROM terminals term
                       WHERE term.id = p.terminal_id
                         AND term.state IN ('pending', 'live', 'orphaned')
                   )
                 RETURNING to_jsonb(p)::text",
                &[&dead, &workspace],
            )
            .await?
            .into_iter()
            .map(|row| decode::<Pane>(row.get(0)))
            .collect::<Result<Vec<_>, _>>()?;
        for tab in tabs {
            let gone: Vec<Uuid> = removed
                .iter()
                .filter(|pane| pane.tab_id == tab.id)
                .map(|pane| pane.id)
                .collect();
            if !gone.is_empty() {
                drop_from_layout(tx, tab, &gone, &mut change).await?;
            }
        }
        change.removed_panes = removed;
        Ok(change)
    })
    .await
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TERM-2 commit 9 claims workspace_op")
)]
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

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TERM-2 commit 9 claims workspace_op")
)]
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
            // workspace_ops.py:215 resolves the tab (workspaces.py:427) before writing focus.
            .ok_or_else(|| {
                Error::NotFound(format!("No workspace, tab, or pane has id {tab}").into())
            })?;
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
        // workspaces.py:816
        return Err(Error::InvalidOp(
            "A focused pane needs its focused tab".into(),
        ));
    }
    let row = tx
        .query_opt(
            "UPDATE workspaces AS w SET focused_project_id = $2, focused_tab_id = $3,
             updated_at = now() WHERE id = $1 RETURNING to_jsonb(w)::text",
            &[&workspace, &project, &tab],
        )
        .await?;
    // workspaces.py:827
    let updated = decode(row.ok_or_else(|| missing("Workspace", workspace))?.get(0))?;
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
    // workspaces.py:841–844
    let row = row.ok_or(Error::InvalidOp(
        "Focus hints name a tab or pane outside the workspace".into(),
    ))?;
    Ok((updated, Some(decode(row.get(0))?)))
}

/// Remove the pane and update the layout while its current tab is locked.
pub(super) async fn remove_locked_pane(
    tx: &Transaction<'_>,
    pane: Uuid,
    tab: Tab,
) -> Result<LayoutChange, Error> {
    let row = tx
        .query_opt(
            "DELETE FROM workspace_panes AS p WHERE id = $1 RETURNING to_jsonb(p)::text",
            &[&pane],
        )
        .await?;
    let mut change = LayoutChange {
        removed_panes: vec![decode(row.ok_or_else(|| missing("Pane", pane))?.get(0))?],
        ..LayoutChange::default()
    };
    drop_from_layout(tx, tab, &[pane], &mut change).await?;
    Ok(change)
}
