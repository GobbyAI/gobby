//! The task each placeholder deferral section gets at apply (`tasks/expansion/_deferrals.py`).

use std::collections::{BTreeMap, HashMap};

use serde_json::Value;
use uuid::Uuid;

use super::{Apply, is_placeholder, items, owned, text, texts};
use crate::write::create::{Extras, NewTask};
use crate::write::{WriteError, column};

const NEEDS_PLANNING: &str = "needs-planning";

/// Whether a prior holder keeps its section, and whether it still takes blockers. The caller holds
/// its row lock.
async fn holder_state(apply: &Apply<'_, '_>, holder: Uuid) -> Result<Option<bool>, WriteError> {
    let row = apply
        .tx
        .query_opt(
            "SELECT closed_at IS NULL FROM tasks WHERE id = $1
                 AND (closed_at IS NULL OR closed_reason IS DISTINCT FROM 'moot')",
            &[&holder],
        )
        .await?;
    row.map(|row| column(&row, 0)).transpose()
}

/// Creates or keeps the holder task of every placeholder deferral, by section.
pub(super) async fn create(
    apply: &Apply<'_, '_>,
    spec: &Value,
    leaves: &HashMap<&str, Uuid>,
    prior: &BTreeMap<String, Uuid>,
) -> Result<BTreeMap<String, Uuid>, WriteError> {
    let mut created = BTreeMap::new();
    let Some(plan_id) = text(spec, "plan_id") else {
        return Ok(created);
    };
    for deferral in items(spec, "deferrals") {
        if !is_placeholder(deferral) {
            continue;
        }
        let section = text(deferral, "section_id").unwrap_or_default();
        let depends_on = texts(deferral, "depends_on");
        let mut blockers = Vec::new();
        for dependency in &depends_on {
            let leaf = leaves.get(format!("{dependency}::single").as_str());
            blockers.push(*leaf.ok_or_else(|| {
                WriteError::Invalid(format!(
                    "deferred section '{section}' depends on '{dependency}', which produced no \
                     task in this expansion run"
                ))
            })?);
        }
        for reference in texts(deferral, "external_blocked_by") {
            blockers.push(apply.declared(&reference).await?);
        }
        if let Some(holder) = prior.get(section)
            && let Some(open) = holder_state(apply, *holder).await?
        {
            created.insert(section.to_owned(), *holder);
            if open {
                for blocker in blockers {
                    apply.block(*holder, blocker).await?;
                }
            }
            continue;
        }

        let task = holder_task(apply, deferral, plan_id, section, &depends_on);
        let holder = apply.create(&task, Extras::default()).await?;
        for blocker in blockers {
            apply.block(holder, blocker).await?;
        }
        apply.block(apply.parent, holder).await?;
        created.insert(section.to_owned(), holder);
    }
    Ok(created)
}

fn holder_task(
    apply: &Apply<'_, '_>,
    deferral: &Value,
    plan_id: &str,
    section: &str,
    depends_on: &[String],
) -> NewTask {
    let acceptance: Vec<String> = items(deferral, "original_acceptance_items")
        .iter()
        .map(|item| {
            let id = text(item, "item_id").unwrap_or_default();
            format!("- {id}: {}", text(item, "prose").unwrap_or(id))
        })
        .collect();
    let acceptance = acceptance.join("\n");
    let gate = if depends_on.is_empty() {
        String::new()
    } else {
        format!("Gated by plan sections: {}\n", depends_on.join(", "))
    };
    let title =
        owned(deferral, "title").unwrap_or_else(|| format!("Deferred work from section {section}"));
    let base = apply.task(title, apply.parent);
    NewTask {
        description: Some(format!(
            "{}Deferred from plan `{plan_id}` section {section}; created at expansion apply.\n\n\
             Reason: {}\nOwner: {}\n{gate}\n\
             This task holds the obligation only; it carries `needs-planning` until its spec is \
             written once the gate passes.\n\nOriginal acceptance items:\n{acceptance}",
            apply.plan_block,
            text(deferral, "reason").unwrap_or_default(),
            text(deferral, "owner").unwrap_or_default(),
        )),
        category: Some("planning".to_owned()),
        validation_criteria: Some(format!(
            "Plan this deferred work (a plan or an expansion of this task) before it is \
             dispatched, then deliver the acceptance items deferred from plan `{plan_id}` section \
             {section}:\n{acceptance}"
        )),
        labels: Some(vec![
            format!("deferred-from:{plan_id}:{section}"),
            apply.run_label.clone(),
            NEEDS_PLANNING.to_owned(),
        ]),
        ..base
    }
}
