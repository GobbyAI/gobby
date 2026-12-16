//! A project as the read routes answer it, with the policy its checkout's file holds.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use gobby_core::admission::py_strip;
use gobby_core::json::python_float_repr;
use gobby_core::postgres_pool::Pool;
use serde_json::{Map, Value, json};

use super::repository::ProjectRow;
use crate::user_document::Refused;

/// How a route writes `last_activity_at`. Python's routes differ by their return annotation;
/// every other time carries the offset.
#[derive(Clone, Copy)]
pub enum Times {
    Offset,
    Z,
}

/// The project's checkout, or null.
pub fn checkout(row: &ProjectRow) -> Value {
    row.checkout.as_ref().map_or(
        Value::Null,
        |checkout| json!({"machine_id": checkout.machine_id, "root_path": checkout.root_path}),
    )
}

/// The project's answer. `read_files` is false for a checkout on another machine.
pub fn payload(row: &ProjectRow, times: Times, read_files: bool) -> Value {
    let policy = row
        .checkout
        .as_ref()
        .filter(|checkout| read_files && !checkout.root_path.is_empty())
        .and_then(|checkout| policy(Path::new(&checkout.root_path)))
        .unwrap_or_default();
    payload_with_policy(row, times, &policy)
}

pub(super) async fn materialize(
    pool: &Arc<Pool>,
    row: &ProjectRow,
    times: Times,
    read_files: bool,
) -> Result<Value, Refused> {
    #[cfg(not(unix))]
    {
        let _ = pool;
        Ok(payload(row, times, read_files))
    }
    #[cfg(unix)]
    {
        use super::repository::{CheckoutMachine, Selection, projects_in};
        use super::update_recovery::{
            RecoveryRequired, lock_checkout, pin_checkout, set_lock_budget,
        };
        use uuid::Uuid;

        let Some(checkout) = row
            .checkout
            .as_ref()
            .filter(|c| read_files && !c.root_path.is_empty())
        else {
            return Ok(payload_with_policy(row, times, &Map::new()));
        };
        let project = Uuid::parse_str(&row.id).map_err(|_| RecoveryRequired)?;
        let machine = Uuid::parse_str(&checkout.machine_id).map_err(|_| RecoveryRequired)?;
        let root = std::path::PathBuf::from(&checkout.root_path);
        let pool = Arc::clone(pool);
        let selection = if row.deleted_at.is_some() {
            Selection::OneIncludingPersonal(project)
        } else {
            Selection::One(project)
        };
        // Keep the witness and policy-read transactions alive through their blocking I/O even
        // if the client abandons its request.
        let (fresh, policy, _locked) = tokio::spawn(async move {
            let locked = lock_checkout(&pool, project, machine, root.clone(), false).await?;
            pool.transaction(None, async |tx| {
                set_lock_budget(tx).await?;
                tx.query_one(
                    "SELECT 1 FROM public.projects WHERE id = $1 FOR SHARE",
                    &[&project],
                )
                .await?;
                pin_checkout(tx, project, machine, &root).await?;
                let fresh = projects_in(
                    tx,
                    selection,
                    CheckoutMachine {
                        id: Some(machine),
                        required: true,
                    },
                )
                .await?
                .pop()
                .ok_or(RecoveryRequired)?;
                let (policy, locked) = crate::user_document::blocking(move || {
                    let policy = locked
                        .as_ref()
                        .map_or(Ok(None), |locked| locked.read_policy())?;
                    Ok((policy, locked))
                })
                .await?;
                Ok::<_, Refused>((fresh, policy, locked))
            })
            .await
        })
        .await
        .map_err(|_| RecoveryRequired)??;
        Ok(payload_with_policy(
            &fresh,
            times,
            &policy.unwrap_or_default(),
        ))
    }
}

fn payload_with_policy(row: &ProjectRow, times: Times, policy: &Map<String, Value>) -> Value {
    let display_name = match row.name.as_str() {
        "_personal" => "Personal",
        name => name,
    };
    let last_activity_at = row.last_activity_at.as_ref().map(|time| match times {
        Times::Offset => format!("{time}+00:00"),
        Times::Z => format!("{time}Z"),
    });
    let mut body = json!({
        "id": row.id,
        "name": row.name,
        "display_name": display_name,
        "created_at": format!("{}+00:00", row.created_at),
        "updated_at": format!("{}+00:00", row.updated_at),
        "session_count": row.session_count,
        "open_task_count": row.open_task_count,
        "last_activity_at": last_activity_at,
        "checkout": checkout(row),
        "approval_rules": approval_rules(policy),
        "validation_detection": policy.get("validation_detection").filter(|value| value.is_object()),
    });
    if let Some(deleted_at) = &row.deleted_at {
        body["deleted_at"] = json!(format!("{deleted_at}+00:00"));
    }
    body
}

/// The checkout's `.gobby/project.json`, when it can be read as a JSON object.
fn policy(root: &Path) -> Option<Map<String, Value>> {
    let bytes = fs::read(root.join(".gobby/project.json")).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// The allowed rules, trimmed, without empty or repeated ones, in their order.
pub(super) fn approval_rules(policy: &Map<String, Value>) -> Vec<String> {
    let allow = policy
        .get("tool_approvals")
        .and_then(|approvals| approvals.get("allow"))
        .and_then(Value::as_array);
    let mut rules = Vec::new();
    for rule in allow.into_iter().flatten().filter_map(python_str) {
        let rule = py_strip(&rule);
        if !rule.is_empty() && !rules.iter().any(|known| known == rule) {
            rules.push(rule.to_owned());
        }
    }
    rules
}

/// Python's `str` of a JSON scalar. A list or an object, which Python writes as its `repr`, is
/// no rule here.
fn python_str(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Null => Some("None".to_owned()),
        Value::Bool(true) => Some("True".to_owned()),
        Value::Bool(false) => Some("False".to_owned()),
        Value::Number(number) if number.is_f64() => number.as_f64().map(python_float_repr),
        Value::Number(number) => Some(number.to_string()),
        Value::Array(_) | Value::Object(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored(text: &str) -> Option<Map<String, Value>> {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join(".gobby")).unwrap();
        fs::write(root.path().join(".gobby/project.json"), text).unwrap();
        policy(root.path())
    }

    /// Python also lists the `repr` of the nested list and object.
    #[test]
    fn scalar_rules_are_written_as_python_writes_them() {
        let policy = stored(
            r#"{"tool_approvals": {"allow":
                [" a ", "a", "", "\u001f", 5, 1.0, true, false, null, ["b"], {"c": 1}]}}"#,
        )
        .unwrap();
        assert_eq!(
            approval_rules(&policy),
            ["a", "5", "1.0", "True", "False", "None"]
        );
    }

    /// Python's `json.loads` reads the last four. It returns their rules, and answers 500 when
    /// `validation_detection` holds the NaN.
    #[test]
    fn a_file_serde_json_refuses_holds_no_policy() {
        let deep = format!("{{\"a\": {}{}}}", "[".repeat(200), "]".repeat(200));
        for text in [
            "",
            "[]",
            "{",
            r#"{"validation_detection": {"a": NaN}}"#,
            r#"{"a": Infinity}"#,
            r#"{"a": "\ud800"}"#,
            &deep,
        ] {
            assert_eq!(stored(text), None, "{text}");
        }
        let missing = tempfile::tempdir().unwrap();
        assert_eq!(policy(missing.path()), None);
    }

    #[test]
    fn misshapen_policy_gives_no_rules() {
        for text in [
            "{}",
            r#"{"tool_approvals": ["allow"]}"#,
            r#"{"tool_approvals": {"allow": "a"}}"#,
        ] {
            let policy = stored(text).unwrap();
            assert_eq!(approval_rules(&policy), Vec::<String>::new(), "{text}");
        }
    }
}
