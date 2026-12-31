use std::{future::Future, pin::Pin};

use gobby_core::{
    domain_error::DomainError,
    postgres_pool::{Pool, Transaction},
};
use serde_json::{Map, Value};

use super::Existing;
use super::{
    ImportError, Kind, PROJECT_IMPORT_TAG, bundled, check_global_bundle, check_kind,
    definition_name, document, explicit_override, has_tag, lock_existing,
    lock_landed_definition_names, push_tag,
};
use crate::{
    rule_normalization::{normalize_rule_yaml_entry, prepare_rule_definition_for_persist, strings},
    sync::{
        BUNDLED_TAG,
        revisions::touch_revision_in_pool,
        rule_store::{PreparedRule, PublishError, RegexExtractor, validate_regex_cap},
        rules::prepare_for_sync,
    },
};

const USER_TAG: &str = "user";

impl From<PublishError> for ImportError {
    fn from(error: PublishError) -> Self {
        match error {
            PublishError::RegexCap(message) => Self::validation(message),
            other => Self::internal(other),
        }
    }
}

struct Rule<'a> {
    name: &'a str,
    definition: PreparedRule,
    sources: Option<String>,
    priority: i32,

    override_requested: bool,
}

fn prepare_rule<'a>(
    name: &'a str,
    entry: &Map<String, Value>,
    defaults: &Map<String, Value>,
    grouped: bool,
) -> Result<Rule<'a>, ImportError> {
    if name.trim().is_empty() {
        return Err(ImportError::validation(
            "Workflow definition requires a name",
        ));
    }
    let setting = |key| entry.get(key).or_else(|| defaults.get(key));
    let mut tags = match setting("tags") {
        Some(value) if strings(value) => value.as_array().cloned().unwrap_or_default(),
        None => Vec::new(),
        Some(Value::Null) if !grouped => Vec::new(),
        _ => {
            return Err(ImportError::validation(
                "Rule tags must be a list of strings",
            ));
        }
    };
    // Installation ownership comes from the locked row and the admitted scope.
    tags.retain(|tag| !matches!(tag.as_str(), Some(BUNDLED_TAG | PROJECT_IMPORT_TAG)));
    if grouped {
        push_tag(&mut tags, USER_TAG);
    }
    let sources = setting("sources")
        .filter(|value| !value.is_null())
        .map(Value::to_string);
    let definition = if grouped {
        prepare_for_sync(name, entry, defaults, tags)
    } else {
        prepare_named_rule(name, entry, tags)
    }
    .map_err(ImportError::validation)?;
    let priority = definition
        .priority
        .parse::<i32>()
        .map_err(|_| ImportError::validation("Rule priority must fit a PostgreSQL integer"))?;

    Ok(Rule {
        name,
        definition,
        sources,
        priority,

        override_requested: explicit_override(setting("override")),
    })
}

fn prepare_named_rule(
    name: &str,
    entry: &Map<String, Value>,
    tags: Vec<Value>,
) -> Result<PreparedRule, String> {
    let mut entry = entry.clone();
    entry.shift_remove("type");
    entry.insert("tags".to_owned(), Value::Array(tags));
    let mut normalized = normalize_rule_yaml_entry(&entry, &Map::new())?;
    let tags = match normalized.metadata.shift_remove("tags") {
        Some(Value::Array(tags)) => tags,
        _ => return Err("Invalid rule definition: invalid tags".to_owned()),
    };
    Ok(PreparedRule {
        body: Value::Object(prepare_rule_definition_for_persist(name, normalized.body)?),
        description: match normalized.metadata.get("description") {
            None => Some(String::new()),
            Some(description) => description.as_str().map(str::to_owned),
        },
        enabled: normalized
            .metadata
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        priority: normalized
            .metadata
            .get("priority")
            .map_or_else(|| "100".to_owned(), Value::to_string),
        tags,
    })
}

type RuleAdmission =
    for<'a> fn(&'a str, &'a Value) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>>;

/// Imports a landed rule file. `admit` is the engine's per-rule check: a refused rule is not
/// written, a grouped file still writes its admitted siblings, and the file then fails as a
/// validation error, as Python's `sync_rule_file` reports it.
pub async fn upsert_landed_rule_file(
    pool: &Pool,
    project_id: Option<&str>,
    body: Value,
    extract: RegexExtractor,
    admit: RuleAdmission,
) -> Result<(), DomainError> {
    import_rules(pool, project_id, body, extract, admit)
        .await
        .map_err(|error| error.0)
}

async fn import_rules(
    pool: &Pool,
    project_id: Option<&str>,
    body: Value,
    extract: RegexExtractor,
    admit: RuleAdmission,
) -> Result<(), ImportError> {
    let entry = document(&body)?;
    let grouped = !entry.contains_key("name") && entry.contains_key("rules");
    let prepared = if grouped {
        document(&entry["rules"])?
            .iter()
            .map(|(name, rule)| prepare_rule(name, document(rule)?, entry, true))
            .collect::<Result<Vec<_>, _>>()?
    } else {
        vec![prepare_rule(
            definition_name(entry.get("name"))?,
            entry,
            &Map::new(),
            false,
        )?]
    };
    let mut rules = Vec::with_capacity(prepared.len());
    let mut refused = false;
    for rule in prepared {
        if admit(rule.name, &rule.definition.body).await {
            rules.push(rule);
        } else {
            refused = true;
        }
    }
    if refused && !grouped {
        return Err(ImportError::validation("Invalid rule definition"));
    }
    rules.sort_unstable_by_key(|rule| rule.name);
    pool.transaction::<_, ImportError, _>(None, async |txn| {
        lock_landed_definition_names(txn, rules.iter().map(|rule| rule.name)).await?;
        let mut writes = Vec::with_capacity(rules.len());
        for mut rule in rules {
            let override_bundle =
                check_global_bundle(txn, Kind::Rule, rule.name, rule.override_requested).await?;
            if !grouped {
                check_kind(txn, Kind::Rule, project_id, rule.name).await?;
            }
            validate_regex_cap(txn, rule.name, &rule.definition.body, extract).await?;
            let exact = lock_existing(txn, Kind::Rule, project_id, rule.name, grouped).await?;
            let stored_tags = exact
                .as_ref()
                .map(Existing::tags)
                .transpose()?
                .unwrap_or(Value::Null);
            let is_bundle = exact
                .as_ref()
                .is_some_and(|row| bundled(&row.source, &stored_tags));
            let managed = exact.as_ref().is_none_or(|row| {
                row.source == "installed"
                    && !is_bundle
                    && (has_tag(&stored_tags, USER_TAG)
                        || (project_id.is_some() && has_tag(&stored_tags, PROJECT_IMPORT_TAG)))
            });
            if grouped
                && !override_bundle
                && !managed
                && exact.as_ref().is_some_and(|row| !row.deleted)
            {
                continue;
            }
            let restore = managed || override_bundle;
            let retained = exact.as_ref().filter(|row| !row.deleted || restore);
            if retained.is_some() && has_tag(&stored_tags, BUNDLED_TAG) {
                push_tag(&mut rule.definition.tags, BUNDLED_TAG);
            }
            if project_id.is_some()
                && retained.is_none_or(|row| row.source == "installed" && !is_bundle)
            {
                push_tag(&mut rule.definition.tags, PROJECT_IMPORT_TAG);
            }
            writes.push((rule, exact, restore));
        }
        let mut changed = false;
        for (rule, exact, restore) in writes {
            changed |= write_rule(txn, project_id, rule, exact, grouped, restore).await?;
        }
        if changed {
            touch_revision_in_pool(txn, Kind::Rule.revision()).await?;
        }
        Ok(())
    })
    .await?;
    if refused {
        return Err(ImportError::validation("Invalid rule definition"));
    }
    Ok(())
}

async fn write_rule(
    txn: &Transaction<'_>,
    project_id: Option<&str>,
    rule: Rule<'_>,
    exact: Option<Existing>,
    grouped: bool,
    restore: bool,
) -> Result<bool, ImportError> {
    let Rule {
        name,
        definition,
        sources,
        priority,
        ..
    } = rule;
    let body = definition.body.to_string();
    let tags = Value::Array(definition.tags).to_string();
    let changed = if let Some(row) = exact.as_ref().filter(|row| !row.deleted || restore) {
        txn.execute(
            "UPDATE rule_definitions SET definition_json = $2::text::jsonb, description = $3,
                 enabled = CASE WHEN $8 AND enabled_pinned THEN enabled ELSE $4 END,
                 priority = $5, sources = $6::text::jsonb, tags = $7::text::jsonb,
                 deleted_at = NULL, updated_at = clock_timestamp()
             WHERE id = $1::text::uuid AND (deleted_at IS NOT NULL OR
                 (definition_json, description, enabled, priority, sources, tags) IS DISTINCT FROM
                 ($2::text::jsonb, $3, CASE WHEN $8 AND enabled_pinned THEN enabled ELSE $4 END,
                  $5, $6::text::jsonb, $7::text::jsonb))",
            &[
                &row.id,
                &body,
                &definition.description,
                &definition.enabled,
                &priority,
                &sources,
                &tags,
                &grouped,
            ],
        )
        .await?
    } else {
        if let Some(row) = exact {
            txn.execute(
                "DELETE FROM rule_definitions WHERE id = $1::text::uuid",
                &[&row.id],
            )
            .await?;
        }
        txn.execute(
            "INSERT INTO rule_definitions
                 (id, project_id, name, definition_json, description, enabled, priority, sources, tags, source)
             VALUES (gen_random_uuid(), $1::text::uuid, $2, $3::text::jsonb, $4, $5,
                     $6, $7::text::jsonb, $8::text::jsonb, 'installed')",
            &[&project_id, &name, &body, &definition.description, &definition.enabled, &priority, &sources, &tags],
        ).await?
    };
    Ok(changed != 0)
}

#[derive(Default)]
pub struct OperatorRuleImport {
    pub synced: usize,
    pub updated: usize,
    pub errors: Vec<String>,
}

/// Import the uploaded grouped document. Landed-file reconciliation keeps its own
/// atomic write and ownership semantics.
pub async fn import_operator_rules(
    pool: &Pool,
    project: Option<&str>,
    canonical: bool,
    body: &Value,
    extract: RegexExtractor,
    admit: RuleAdmission,
) -> Result<OperatorRuleImport, DomainError> {
    let mut report = OperatorRuleImport::default();
    let Some(entry) = body.as_object() else {
        if canonical {
            return Err(ImportError::validation("Rule file must be a mapping").0);
        }
        return Ok(report);
    };
    let Some(entries) = entry
        .get("rules")
        .and_then(Value::as_object)
        .filter(|_| !canonical || !entry.contains_key("name"))
    else {
        if canonical {
            return Err(ImportError::validation(
                "Project rule file requires a grouped rules mapping",
            )
            .0);
        }
        return Ok(report);
    };
    let mut entries: Vec<_> = entries.iter().collect();
    entries.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
    if canonical {
        pool.transaction::<_, ImportError, _>(None, async |txn| {
            lock_landed_definition_names(txn, entries.iter().map(|(name, _)| name.as_str()))
                .await?;
            for (name, value) in &entries {
                let override_requested =
                    explicit_override(value.get("override").or_else(|| entry.get("override")));
                check_global_bundle(txn, Kind::Rule, name, override_requested).await?;
            }
            Ok(())
        })
        .await
        .map_err(|error| error.0)?;
    }
    for (name, value) in entries {
        let prepared = document(value).and_then(|rule| {
            if rule
                .get("sources")
                .or_else(|| entry.get("sources"))
                .is_some_and(|sources| !sources.is_null() && !strings(sources))
            {
                return Err(ImportError::validation(
                    "Rule sources must be a list of strings",
                ));
            }
            prepare_rule(name, rule, entry, true)
        });
        let rule = match prepared {
            Ok(rule) if admit(rule.name, &rule.definition.body).await => rule,
            Ok(_) => {
                report
                    .errors
                    .push(format!("Invalid rule definition '{name}'"));
                continue;
            }
            Err(error) => {
                report
                    .errors
                    .push(format!("Rule '{name}': {}", error.0.message()));
                continue;
            }
        };
        match pool
            .transaction::<_, ImportError, _>(None, async |txn| {
                write_operator_rule(txn, project, canonical, rule, extract).await
            })
            .await
        {
            Ok(Some(true)) => report.synced += 1,
            Ok(Some(false)) => report.updated += 1,
            Ok(None) => {}
            Err(error) => report
                .errors
                .push(format!("Rule '{name}': {}", error.0.message())),
        }
    }
    Ok(report)
}

async fn write_operator_rule(
    txn: &Transaction<'_>,
    project: Option<&str>,
    canonical: bool,
    mut rule: Rule<'_>,
    extract: RegexExtractor,
) -> Result<Option<bool>, ImportError> {
    lock_landed_definition_names(txn, [rule.name]).await?;
    let global = lock_existing(txn, Kind::Rule, None, rule.name, false).await?;
    let global_bundle = global
        .as_ref()
        .map(|row| Ok::<_, ImportError>(bundled(&row.source, &row.tags()?)))
        .transpose()?
        .unwrap_or(false);
    if global_bundle && !rule.override_requested {
        if canonical {
            check_global_bundle(txn, Kind::Rule, rule.name, false).await?;
        }
        return Ok(None);
    }
    validate_regex_cap(txn, rule.name, &rule.definition.body, extract).await?;
    let mut existing = lock_existing(txn, Kind::Rule, project, rule.name, true).await?;
    let mut adopted = false;
    if let Some(project) = project.filter(|_| existing.is_none()) {
        if let Some(row) = global.filter(|row| row.source == "installed" && !global_bundle) {
            if has_tag(&row.tags()?, USER_TAG) {
                txn.execute("UPDATE rule_definitions SET project_id = $2::text::uuid WHERE id = $1::text::uuid", &[&row.id, &project]).await?;
                existing = Some(row);
                adopted = true;
            }
        }
    }
    let mut marked = false;
    if let Some(row) = &existing {
        let tags = row.tags()?;
        let is_bundle = bundled(&row.source, &tags);
        if !is_bundle
            && (row.source != "installed"
                || !has_tag(&tags, USER_TAG) && !has_tag(&tags, PROJECT_IMPORT_TAG))
        {
            return Ok(None);
        }
        if is_bundle && !rule.override_requested {
            return Ok(None);
        }
        if has_tag(&tags, BUNDLED_TAG) {
            push_tag(&mut rule.definition.tags, BUNDLED_TAG);
        }
        if canonical && !is_bundle && !has_tag(&tags, PROJECT_IMPORT_TAG) {
            txn.execute(
                "UPDATE rule_definitions SET tags = COALESCE(tags, '[]'::jsonb) || jsonb_build_array($2::text) WHERE id = $1::text::uuid",
                &[&row.id, &PROJECT_IMPORT_TAG],
            ).await?;
            marked = true;
        }
        if marked || has_tag(&tags, PROJECT_IMPORT_TAG) {
            push_tag(&mut rule.definition.tags, PROJECT_IMPORT_TAG);
        }
    }
    if canonical && existing.is_none() {
        push_tag(&mut rule.definition.tags, PROJECT_IMPORT_TAG);
    }
    let new = existing.is_none();
    let changed = write_rule(txn, project, rule, existing, true, true).await?;
    if changed || adopted || marked {
        touch_revision_in_pool(txn, Kind::Rule.revision()).await?;
    }
    Ok((changed || adopted).then_some(new))
}
