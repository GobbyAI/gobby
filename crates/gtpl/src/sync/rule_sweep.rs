//! Atomic upgrade of legacy rule delivery dispositions.

use std::collections::BTreeMap;

use serde_json::value::{RawValue, to_raw_value};
use serde_json::{Map, Value};
use tokio_postgres::{Client, Error, Transaction};

use crate::rule_disposition;

use super::revisions::{database_error, touch_revision};
use super::rules::DispositionReport;

const CANDIDATES: &str = "
    SELECT id::text, name, updated_at::text,
        jsonb_build_object(
            'when', definition_json -> 'when',
            'effects', COALESCE((
                SELECT jsonb_agg(
                    jsonb_build_object(
                        'type', effect -> 'type',
                        'when', effect -> 'when',
                        'variable', effect -> 'variable',
                        'acknowledge_variable', effect -> 'acknowledge_variable',
                        'success_variable', effect -> 'success_variable',
                        'inject_result', effect -> 'inject_result',
                        'delivery', effect -> 'delivery'
                    ) ORDER BY ordinal
                )
                FROM jsonb_array_elements(
                    CASE
                        WHEN jsonb_typeof(definition_json -> 'effects') = 'array'
                            THEN definition_json -> 'effects'
                        WHEN jsonb_typeof(definition_json -> 'effect') = 'object'
                            THEN jsonb_build_array(definition_json -> 'effect')
                        ELSE '[]'::jsonb
                    END
                ) WITH ORDINALITY AS effects(effect, ordinal)
            ), '[]'::jsonb)
        )::text,
        CASE WHEN $1::text IS NOT NULL THEN definition_json::text END
    FROM rule_definitions WHERE deleted_at IS NULL AND ($1::text IS NULL OR id = $1::text::uuid)
    ORDER BY name, id";

struct Rewrite {
    id: String,
    name: String,
    updated_at: String,
    definition: String,
}

enum SweepError {
    Concurrent(String),
    Database(Error),
}

impl From<Error> for SweepError {
    fn from(error: Error) -> Self {
        Self::Database(error)
    }
}

pub(super) async fn run(client: &mut Client) -> DispositionReport {
    let mut report = DispositionReport::default();
    let plans = match prepare(client, &mut report).await {
        Ok(plans) => plans,
        Err(error) => {
            report.errors.push(partial_failure(&error));
            return report;
        }
    };
    if !report.errors.is_empty() || plans.is_empty() {
        return report;
    }

    match commit_rewrites(client, &plans).await {
        Ok(()) => report.updated = plans.len(),
        Err(SweepError::Concurrent(name)) => report.errors.push(concurrent_edit(&name)),
        Err(SweepError::Database(error)) => report.errors.push(partial_failure(&error)),
    }
    report
}

async fn prepare(client: &Client, report: &mut DispositionReport) -> Result<Vec<Rewrite>, Error> {
    let mut plans = Vec::new();
    let no_id: Option<&str> = None;
    for row in client.query(CANDIDATES, &[&no_id]).await? {
        let id: &str = row.get(0);
        let name: &str = row.get(1);
        let updated_at: &str = row.get(2);
        let projection: &str = row.get(3);
        match pending(name, projection) {
            Ok(indices) if !indices.is_empty() => {}
            Ok(_) => {
                report.skipped += 1;
                continue;
            }
            Err(error) => {
                report.errors.extend(error);
                continue;
            }
        }

        let detail = client.query_opt(CANDIDATES, &[&Some(id)]).await?;
        let Some(detail) = detail.filter(|row| row.get::<_, &str>(2) == updated_at) else {
            report.errors.push(concurrent_edit(name));
            continue;
        };
        let indices = match pending(name, detail.get(3)) {
            Ok(indices) => indices,
            Err(errors) => {
                report.errors.extend(errors);
                continue;
            }
        };
        let definition = match rewrite_body(detail.get(4), &indices) {
            Ok(definition) => definition,
            Err(error) => {
                report
                    .errors
                    .push(format!("delivery disposition: Rule '{name}': {error}"));
                continue;
            }
        };
        plans.push(Rewrite {
            id: id.to_owned(),
            name: name.to_owned(),
            updated_at: updated_at.to_owned(),
            definition,
        });
    }
    Ok(plans)
}

fn pending(name: &str, projection: &str) -> Result<Vec<usize>, Vec<String>> {
    let body: Map<String, Value> = serde_json::from_str(projection)
        .map_err(|error| vec![format!("delivery disposition: Rule '{name}': {error}")])?;
    rule_disposition::pending(name, &body).map(|(_, indices)| indices)
}

fn rewrite_body(body: &str, indices: &[usize]) -> Result<String, serde_json::Error> {
    if indices.is_empty() {
        return Ok(body.to_owned());
    }
    // Rewrite only the chosen delivery fields. Unrelated values in Python rows
    // may carry integers or decimal precision beyond Rust's normal JSON DOM.
    let mut definition: BTreeMap<String, Box<RawValue>> = serde_json::from_str(body)?;
    if let Some(grouped) = definition
        .get_mut("effects")
        .filter(|effects| effects.get().starts_with('['))
    {
        let mut effects: Vec<Box<RawValue>> = serde_json::from_str(grouped.get())?;
        for &index in indices {
            if let Some(effect) = effects.get_mut(index) {
                *effect = rewrite_effect(effect)?;
            }
        }
        *grouped = to_raw_value(&effects)?;
    } else if let Some(effect) = definition.get_mut("effect") {
        *effect = rewrite_effect(effect)?;
    }
    serde_json::to_string(&definition)
}

fn rewrite_effect(effect: &RawValue) -> Result<Box<RawValue>, serde_json::Error> {
    let mut effect: BTreeMap<String, Box<RawValue>> = serde_json::from_str(effect.get())?;
    effect.insert("delivery".to_owned(), to_raw_value("on_receipt")?);
    to_raw_value(&effect)
}

async fn commit_rewrites(client: &mut Client, plans: &[Rewrite]) -> Result<(), SweepError> {
    let txn = client.transaction().await?;
    if let Err(error) = apply_rewrites(&txn, plans).await {
        txn.rollback().await?;
        return Err(error);
    }
    txn.commit().await?;
    Ok(())
}

async fn apply_rewrites(txn: &Transaction<'_>, plans: &[Rewrite]) -> Result<(), SweepError> {
    for plan in plans {
        let locked = txn
            .query_opt(
                "SELECT updated_at::text FROM rule_definitions
                 WHERE id = $1::text::uuid AND deleted_at IS NULL FOR UPDATE",
                &[&plan.id],
            )
            .await?;
        if locked.is_none_or(|row| row.get::<_, &str>(0) != plan.updated_at) {
            return Err(SweepError::Concurrent(plan.name.clone()));
        }
        txn.execute(
            "UPDATE rule_definitions
             SET definition_json = $2::text::jsonb, updated_at = clock_timestamp()
             WHERE id = $1::text::uuid",
            &[&plan.id, &plan.definition],
        )
        .await?;
    }
    touch_revision(txn, "rules").await?;
    Ok(())
}

fn concurrent_edit(name: &str) -> String {
    format!("delivery disposition: Rule '{name}' concurrent edit")
}

fn partial_failure(error: &Error) -> String {
    format!(
        "delivery disposition: partial failure: {}",
        database_error(error)
    )
}
