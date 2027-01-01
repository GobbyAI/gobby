use std::sync::LazyLock;

use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use regex::Regex;
use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};
use uuid::Uuid;

use super::{
    Error, Layout, Pane, Siblings, Tab, Workspace, decode, free_ref, lock_pane_tabs, missing,
    python_repr, take_locked_tab, workspace_name, write_layout,
};

const NAME_CHOICES: u8 = 8;
const TITLE_MAX_BYTES: usize = 1024;
const LABEL_LINE_WHITESPACE: &[char] = &[
    '\t', '\n', '\u{b}', '\u{c}', '\r', '\u{85}', '\u{2028}', '\u{2029}',
];
static SESSION_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:[\p{L}\p{N}_.-]+)?#[0-9]+:").expect("valid session prefix pattern")
});

pub(crate) async fn ensure_project_default(
    pool: &Pool,
    machine: Uuid,
    project: Uuid,
) -> Result<(Workspace, bool), Error> {
    pool.transaction(None, async |tx| {
        if let Some(existing) = project_default(tx, machine, project).await? {
            return Ok((existing, false));
        }
        tx.query_opt(
            "SELECT id FROM machines WHERE id = $1 FOR UPDATE",
            &[&machine],
        )
        .await?
        .ok_or_else(|| missing("machines", machine))?;
        let name: String = tx
            .query_opt("SELECT name FROM projects WHERE id = $1", &[&project])
            .await?
            .ok_or_else(|| missing("Project", project))?
            .try_get(0)
            .map_err(TransactionError::from)?;
        let fallback = format!("project-{}", &project.simple().to_string()[..8]);
        let base = workspace_name(&name).unwrap_or(&fallback);
        // The unconfined selector owns the node-wide `default` name.
        let first_choice = if base == "default" { 2 } else { 1 };
        for index in first_choice..=NAME_CHOICES {
            if let Some(existing) = project_default(tx, machine, project).await? {
                return Ok((existing, false));
            }
            let name = if index == 1 {
                base.to_owned()
            } else {
                format!("{base} {index}")
            };
            let reference = free_ref(tx, Siblings::Workspaces, machine).await?;
            let row = tx
                .query_opt(
                    "INSERT INTO workspaces AS w (id, machine_id, ref, name, default_project_id)
                 VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT DO NOTHING RETURNING to_jsonb(w)::text",
                    &[&Uuid::new_v4(), &machine, &reference, &name, &project],
                )
                .await?;
            if let Some(row) = row {
                return Ok((decode(row.get(0))?, true));
            }
        }
        Err(Error::InvalidOp(
            format!("No free workspace name near {}", python_repr(base)).into(),
        ))
    })
    .await
}

async fn project_default(
    tx: &Transaction<'_>,
    machine: Uuid,
    project: Uuid,
) -> Result<Option<Workspace>, Error> {
    tx.query_opt(
        "SELECT to_jsonb(w)::text FROM workspaces w WHERE machine_id = $1 AND default_project_id = $2",
        &[&machine, &project],
    )
    .await?
    .map(|row| decode(row.get(0)))
    .transpose()
}

pub(crate) async fn rename_workspace(
    pool: &Pool,
    workspace: Uuid,
    name: &str,
) -> Result<Workspace, Error> {
    let name = workspace_name(name)?;
    pool.transaction(None, async |tx| {
        if name == "default" {
            let row = tx
                .query_opt(
                    "SELECT default_project_id FROM workspaces WHERE id = $1 FOR UPDATE",
                    &[&workspace],
                )
                .await?
                .ok_or_else(|| missing("Workspace", workspace))?;
            let project: Option<Uuid> = row.try_get(0).map_err(TransactionError::from)?;
            if project.is_some() {
                return Err(Error::InvalidOp(
                    "The name 'default' is reserved for the node workspace".into(),
                ));
            }
        }
        let row = tx
            .query_opt(
                "UPDATE workspaces AS w SET name = $2, updated_at = now()
             WHERE id = $1 RETURNING to_jsonb(w)::text",
                &[&workspace, &name],
            )
            .await
            .map_err(|error| match &error {
                TransactionError::Server(source)
                    if source.code().is_some_and(|code| code.code() == "23505") =>
                {
                    Error::InvalidOp(
                        format!("Workspace name {} is taken", python_repr(name)).into(),
                    )
                }
                _ => Error::from(error),
            })?
            .ok_or_else(|| missing("Workspace", workspace))?;
        decode(row.get(0))
    })
    .await
}

pub(crate) async fn rename_tab(pool: &Pool, tab: Uuid, title: Option<&str>) -> Result<Tab, Error> {
    let title = title.map(truncate_title);
    pool.transaction(None, async |tx| {
        let row = tx
            .query_opt(
                "UPDATE workspace_tabs AS t SET title = $2, updated_at = now()
             WHERE id = $1 RETURNING to_jsonb(t)::text",
                &[&tab, &title],
            )
            .await?
            .ok_or_else(|| missing("Tab", tab))?;
        decode(row.get(0))
    })
    .await
}

pub(crate) async fn rename_pane(
    pool: &Pool,
    pane: Uuid,
    label: Option<&str>,
) -> Result<Pane, Error> {
    let label = label.and_then(bare_label);
    let label = label.as_deref().map(truncate_title);
    pool.transaction(None, async |tx| {
        let row = tx
            .query_opt(
                "UPDATE workspace_panes AS p SET label = $2, updated_at = now()
             WHERE id = $1 RETURNING to_jsonb(p)::text",
                &[&pane, &label],
            )
            .await?
            .ok_or_else(|| missing("Pane", pane))?;
        decode(row.get(0))
    })
    .await
}

pub(crate) fn invalid_ratio(value: impl std::fmt::Display) -> Error {
    Error::InvalidOp(format!("Split ratio must be between 0 and 1, not {value}").into())
}

pub(crate) async fn resize_pane(pool: &Pool, pane: Uuid, ratio: f64) -> Result<Tab, Error> {
    if !(0.0 < ratio && ratio < 1.0) {
        return Err(if ratio.is_nan() {
            invalid_ratio("nan")
        } else {
            invalid_ratio(format_args!("{ratio:?}"))
        });
    }
    pool.transaction(None, async |tx| {
        let (homes, mut tabs) = lock_pane_tabs(tx, &[pane], &[], None).await?;
        let mut tab = take_locked_tab(&mut tabs, homes[0])?;
        if matches!(tab.layout, Layout::Pane { .. }) {
            return Err(Error::InvalidOp(
                "A tab's only pane has no split to resize".into(),
            ));
        }
        tab.layout.set_pane_ratio(pane, ratio);
        write_layout(tx, tab.id, tab.layout).await
    })
    .await
}

fn truncate_title(title: &str) -> &str {
    let mut end = title.len().min(TITLE_MAX_BYTES);
    while !title.is_char_boundary(end) {
        end -= 1;
    }
    &title[..end]
}

fn bare_label(label: &str) -> Option<String> {
    let flat: String = label
        .replace("\r\n", "\n")
        .chars()
        .filter_map(|ch| {
            if LABEL_LINE_WHITESPACE.contains(&ch) {
                Some(' ')
            } else if matches!(
                ch.general_category(),
                GeneralCategory::Control | GeneralCategory::Format
            ) {
                None
            } else {
                Some(ch)
            }
        })
        .collect();
    let flat = flat.trim();
    let label = SESSION_PREFIX
        .find(flat)
        .map_or(flat, |prefix| flat[prefix.end()..].trim());
    (!label.is_empty()).then(|| label.to_owned())
}
