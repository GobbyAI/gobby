//! Who an appended record is attributed to, and the effective rules a fresh write is judged by.
//!
//! Definitions and rules reach this module only as stored data. What a definition grants and
//! which closure rules it selects are decided by the trusted model behind `AdmissionPolicy`.

use std::collections::BTreeMap;

use gobby_core::json::{CANONICAL, COMPACT, Json, dumps};
use gobby_core::session_variables::decode_default_value;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio_postgres::Transaction;
use uuid::Uuid;

use super::AppendError;
use super::admission::{AuthorshipDeclaration, authorship_refusal, supersession_refusal};

const AGENT_TYPE: &str = "_agent_type";
/// Parent body keys the step workflow row replaces.
const STEP_BODY_KEYS: [&str; 4] = ["steps", "step_variables", "exit_condition", "step_workflow"];
const REGISTERED: &str = "attestation author must be a registered session in this project";
const NO_DEFINITION: &str = "attestation author requires an enabled installed definition";

/// One selected closure rule's split between the implementation kind and the maker kinds.
pub(super) struct Declaration {
    pub(super) rule: String,
    pub(super) implementation_kind: String,
    pub(super) maker_kinds: Vec<String>,
}

/// The trusted definition model an append consults.
pub(super) trait AdmissionPolicy: Send + Sync {
    /// The capabilities of `definition`, a stored body carrying its row name, or `None` when
    /// it is not a valid definition.
    fn definition_capabilities(&self, definition: &Value) -> Option<Vec<String>>;

    /// Whether `definition` waives authorship, and the declarations of the closure rules it
    /// selects from `rules`, the project's effective rule rows in order.
    fn authorship(&self, definition: &Value, rules: &[Value]) -> (bool, Vec<Declaration>);
}

/// The registered session and enabled definition an appended record is attributed to.
pub(super) struct Author {
    pub(super) session_id: String,
    pub(super) definition: String,
    pub(super) definition_hash: String,
    pub(super) capabilities: Vec<String>,
    pub(super) body: Value,
}

/// Resolve `session_id` in `project_id` to its enabled, valid definition, before any replay.
pub(super) async fn resolve_author(
    tx: &Transaction<'_>,
    project_id: Uuid,
    session_id: &str,
    policy: &dyn AdmissionPolicy,
) -> Result<Author, AppendError> {
    let refused = |text: &str| AppendError::Refused(text.to_owned());
    let session = match Uuid::parse_str(session_id.trim()) {
        Ok(id) => tx
            .query_opt(
                "SELECT id FROM sessions WHERE id = $1 AND project_id = $2",
                &[&id, &project_id],
            )
            .await?
            .map(|row| row.try_get::<_, Uuid>(0))
            .transpose()?,
        Err(_) => None,
    };
    let session = session.ok_or_else(|| refused(REGISTERED))?;
    let name = agent_type(tx, session)
        .await?
        .ok_or_else(|| refused(NO_DEFINITION))?;
    let row = tx
        .query_opt(
            "SELECT a.name, a.enabled, a.definition_json::text, w.id IS NOT NULL,
                    w.steps_json::text, w.variables_json::text, w.exit_condition
             FROM agent_definitions a
             LEFT JOIN agent_step_workflows w ON w.agent_definition_id = a.id
             WHERE a.name = $1 AND (a.project_id = $2 OR a.project_id IS NULL)
                AND a.deleted_at IS NULL
             ORDER BY a.project_id IS NULL LIMIT 1",
            &[&name, &project_id],
        )
        .await?;
    let Some(row) = row.filter(|row| row.get::<_, bool>(1)) else {
        return Err(refused(NO_DEFINITION));
    };
    let definition: String = row.try_get(0)?;
    let parsed = |column: usize| -> Result<Option<Json>, tokio_postgres::Error> {
        let text = row.try_get::<_, Option<String>>(column)?;
        Ok(text.and_then(|text| Json::parse(&text).ok()))
    };
    // `AgentDefinitionRow.from_row`: the parent body less its step fields and an empty
    // `skills` map, with its step workflow row attached when one exists.
    let mut fields = match parsed(2)? {
        Some(Json::Object(fields)) => fields,
        _ => Vec::new(),
    };
    fields.retain(|(key, value)| {
        !STEP_BODY_KEYS.contains(&key.as_str())
            && !(key == "skills" && *value == Json::Object(Vec::new()))
    });
    if row.try_get::<_, bool>(3)? {
        let variables = match parsed(5)? {
            Some(Json::Object(variables)) => variables,
            _ => Vec::new(),
        };
        let steps = match parsed(4)? {
            Some(Json::Array(steps)) => steps,
            _ => Vec::new(),
        };
        let exit = row.try_get::<_, Option<String>>(6)?;
        let workflow = vec![
            ("variables".to_owned(), Json::Object(variables)),
            (
                "exit_condition".to_owned(),
                exit.map_or(Json::Null, Json::Str),
            ),
            ("steps".to_owned(), Json::Array(steps)),
        ];
        fields.push(("step_workflow".to_owned(), Json::Object(workflow)));
    }
    let hydrated = Json::Object(fields);
    // The digest covers the hydrated body as Python's `json.dumps(sort_keys=True)` writes it.
    let digest = dumps(&hydrated, CANONICAL).ok();
    let body = dumps(&hydrated, COMPACT)
        .ok()
        .and_then(|text| serde_json::from_str::<Map<String, Value>>(&text).ok())
        .map(|mut fields| {
            fields.insert("name".to_owned(), json!(definition));
            Value::Object(fields)
        });
    let (Some(digest), Some(body)) = (digest, body) else {
        return Err(refused(NO_DEFINITION));
    };
    let capabilities = policy
        .definition_capabilities(&body)
        .ok_or_else(|| refused(NO_DEFINITION))?;
    Ok(Author {
        session_id: session.to_string(),
        definition,
        definition_hash: Sha256::digest(digest.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
        capabilities,
        body,
    })
}

/// The session's `_agent_type`: its stored variables over its project's defaults, when that is
/// a nonempty string.
async fn agent_type(tx: &Transaction<'_>, session: Uuid) -> Result<Option<String>, AppendError> {
    let stored = tx
        .query_opt(
            "SELECT variables::text FROM session_variables WHERE session_id = $1",
            &[&session],
        )
        .await?
        .map(|row| row.try_get::<_, Option<String>>(0))
        .transpose()?
        .flatten();
    // `{**defaults, **stored}`: a stored key wins, even when its value is null.
    let mut layered = defaults(tx, session).await?;
    if let Some(text) = stored
        && let Ok(Value::Object(fields)) = serde_json::from_str::<Value>(&text)
    {
        layered.extend(fields);
    }
    Ok(layered
        .remove(AGENT_TYPE)
        .and_then(|value| value.as_str().map(str::to_owned))
        .filter(|name| !name.is_empty()))
}

/// gcore's `load_defaults` on this transaction, which that function cannot take: enabled live
/// defaults of the session's project and the global ones, globals first so a project one wins.
async fn defaults(
    tx: &Transaction<'_>,
    session: Uuid,
) -> Result<Map<String, Value>, tokio_postgres::Error> {
    tx.query(
        "SELECT name, default_value FROM session_variable_defaults \
         WHERE deleted_at IS NULL AND enabled = TRUE AND (project_id IS NULL \
         OR project_id = (SELECT project_id FROM sessions WHERE id = $1)) \
         ORDER BY project_id IS NOT NULL, name",
        &[&session],
    )
    .await?
    .iter()
    .map(|row| {
        let value = row.try_get::<_, Option<Value>>(1)?;
        Ok((
            row.try_get(0)?,
            value.map_or(Value::Null, decode_default_value),
        ))
    })
    .collect()
}

/// Judge a fresh write against the locked history: authorship, then correction.
pub(super) async fn admit_fresh(
    tx: &Transaction<'_>,
    project_id: Uuid,
    author: &Author,
    submission: &Map<String, Value>,
    history: &[Value],
    policy: &dyn AdmissionPolicy,
) -> Result<(), AppendError> {
    let rules = effective_rules(tx, project_id).await?;
    let (waived, declarations) = policy.authorship(&author.body, &rules);
    let declarations: Vec<_> = declarations
        .iter()
        .map(|declaration| AuthorshipDeclaration {
            rule: &declaration.rule,
            implementation_kind: &declaration.implementation_kind,
            maker_kinds: &declaration.maker_kinds,
        })
        .collect();
    let text = |key: &str| submission.get(key).and_then(Value::as_str);
    let kind = text("kind").unwrap_or_default();
    let reference = submission
        .get("reference")
        .and_then(|reference| reference.get("value"))
        .and_then(Value::as_str);
    if let Some(refusal) = authorship_refusal(
        kind,
        &author.session_id,
        history,
        reference,
        waived,
        &declarations,
    ) {
        return Err(AppendError::Refused(refusal));
    }
    if let Some(refusal) =
        supersession_refusal(text("supersedes_id"), kind, &author.session_id, history)
    {
        return Err(AppendError::Refused(refusal.to_owned()));
    }
    Ok(())
}

/// `RuleDefinitionManager.list_effective`: live global and project rows, a project row
/// displacing the global row of its name before any enabled filter, ordered by priority, name
/// in code points, then id.
async fn effective_rules(
    tx: &Transaction<'_>,
    project_id: Uuid,
) -> Result<Vec<Value>, AppendError> {
    let rows = tx
        .query(
            "SELECT id::text, project_id::text, name, source, enabled, priority, tags,
                    definition_json
             FROM rule_definitions
             WHERE deleted_at IS NULL AND (project_id = $1 OR project_id IS NULL)",
            &[&project_id],
        )
        .await?;
    let mut by_name = BTreeMap::<String, (bool, (i32, String, String), Value)>::new();
    for row in rows {
        let id: String = row.try_get(0)?;
        let project: Option<String> = row.try_get(1)?;
        let name: String = row.try_get(2)?;
        let priority: i32 = row.try_get(5)?;
        let rule = json!({
            "id": id,
            "project_id": project,
            "name": name,
            "source": row.try_get::<_, String>(3)?,
            "enabled": row.try_get::<_, bool>(4)?,
            "priority": priority,
            "tags": row.try_get::<_, Option<Value>>(6)?,
            "definition": row.try_get::<_, Value>(7)?,
        });
        let scoped = project.is_some();
        if scoped || !by_name.get(&name).is_some_and(|(held, _, _)| *held) {
            by_name.insert(name.clone(), (scoped, (priority, name, id), rule));
        }
    }
    let mut effective: Vec<_> = by_name
        .into_values()
        .map(|(_, key, rule)| (key, rule))
        .collect();
    effective.sort_by(|(left, _), (right, _)| left.cmp(right));
    Ok(effective.into_iter().map(|(_, rule)| rule).collect())
}

#[cfg(test)]
pub(in crate::attestations) mod tests;
