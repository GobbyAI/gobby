//! Pure closure policy evaluation over the transaction's captured inputs.

use gobby_core::json::{CANONICAL, Json, dumps};
use gobby_tasks::closure::{ClosureDecision, ClosurePolicy, ClosureSnapshot};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::closure_helpers::ClosureScope;
use crate::definitions::RuleDefinitionBody;
use crate::evidence::hex;
use crate::matching::selectors::{RuleFacts, resolve_rules_for_agent};

#[derive(Debug, Default)]
pub struct NativeClosurePolicy;

struct Row<'a> {
    id: &'a Value,
    name: &'a str,
    priority: &'a Value,
    definition: &'a Value,
    source: &'a str,
    tags: Vec<String>,
}

impl<'a> Row<'a> {
    fn enabled(row: &'a Value) -> Option<Self> {
        if row["enabled"] != true || !row["deleted_at"].is_null() {
            return None;
        }
        Some(Self {
            id: &row["id"],
            name: row["name"].as_str()?,
            priority: &row["priority"],
            definition: &row["definition_json"],
            source: row["source"].as_str().unwrap_or_default(),
            tags: row["tags"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|tag| tag.as_str().map(str::to_owned))
                .collect(),
        })
    }

    fn facts(&self) -> RuleFacts<'_> {
        RuleFacts {
            name: self.name,
            source: self.source,
            tags: &self.tags,
            definition: self.definition,
        }
    }

    fn revision_data(&self) -> Value {
        json!({"id": self.id, "name": self.name, "priority": self.priority, "definition": self.definition})
    }
}

impl ClosurePolicy for NativeClosurePolicy {
    fn evaluate(
        &self,
        snapshot: &ClosureSnapshot,
        agent: &Value,
        rules: &[Value],
    ) -> ClosureDecision {
        let mut rows: Vec<_> = rules.iter().filter_map(Row::enabled).collect();
        let names =
            resolve_rules_for_agent(agent, &rows.iter().map(Row::facts).collect::<Vec<_>>());
        rows.retain(|row| names.contains(row.name) && row.definition["event"] == snapshot.event);
        rows.sort_by_key(|row| (row.priority.as_i64(), row.name, row.id.as_str()));

        let policy_revision = digest(
            &json!({"agent": agent, "rules": rows.iter().map(Row::revision_data).collect::<Vec<_>>() }),
        );
        let raw_snapshot = json!(snapshot);
        let snapshot_revision =
            digest(&json!({"snapshot": raw_snapshot, "policy": policy_revision}));
        let mut blockers = Vec::new();
        match ClosureScope::from_snapshot(raw_snapshot, &snapshot.attestations) {
            Ok(mut scope) => {
                for row in rows {
                    if let Err(error) =
                        evaluate_rule(&row, &snapshot.event, &mut scope, &mut blockers)
                    {
                        blockers.push(format!("Invalid closure rule {}: {error}", row.name));
                    }
                }
            }
            Err(error) => blockers.push(error.to_string()),
        }
        ClosureDecision {
            allowed: blockers.is_empty(),
            blockers,
            policy_revision,
            snapshot_revision,
        }
    }
}

fn evaluate_rule(
    row: &Row<'_>,
    event: &str,
    scope: &mut ClosureScope,
    blockers: &mut Vec<String>,
) -> Result<(), String> {
    let body = RuleDefinitionBody::parse(row.definition).map_err(|error| {
        let reason = error.to_string();
        if reason == "closure rule effects allow only block, reason and when" {
            format!("{event} effects allow only block, reason and when")
        } else {
            reason
        }
    })?;
    if !scope.matches(body.when.as_deref())? {
        return Ok(());
    }
    for effect in body.effects {
        if scope.matches(effect.when.as_deref())? {
            blockers.push(
                effect
                    .reason
                    .filter(|reason| !reason.is_empty())
                    .unwrap_or_else(|| format!("Closure blocked by {}", row.name)),
            );
        }
    }
    Ok(())
}

fn digest(value: &Value) -> String {
    let text =
        dumps(&Json::from(value), CANONICAL).expect("Python canonical style accepts JSON numbers");
    hex(&Sha256::digest(text.as_bytes()))
}
