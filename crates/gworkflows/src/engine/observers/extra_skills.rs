//! The claimed-task extra-skill refresh (workflows/claimed_task_extra_skills.py:36-106,
//! :127-142): the four variables the skill gates read, rebuilt from the stored rows of every
//! claimed task after each claim change. The skill a task needing TDD adds is the one the host
//! declares (`ObserverReads::tdd_skill`), where Python hardcodes it (:33); with none declared,
//! nothing is added and no name is matched.

use serde_json::{Map, Value};

use super::mcp_skills::instruction_identity;
use super::reads::ReadDeadline;
use super::{ObserverRead, ObserverReads, TaskRow};
use crate::normalize::pyre::{py_strip, py_word_char};

const UNRESOLVABLE: &str = "unresolvable_claimed_task_extra_skills";
/// The categories whose deliverable is source (:32).
const SOURCE_WORK: [&str; 3] = ["code", "refactor", "test"];

/// Read the optional TDD skill name from the host's flat active configuration values.
pub fn tdd_skill_from_config(values: &Map<String, Value>) -> Option<String> {
    let declared = values.get("workflow.tdd_skill")?.as_str()?;
    let (name, is_reference) = instruction_identity(declared)?;
    (!is_reference).then_some(name)
}

/// `refresh_claimed_task_extra_skills` (:99-106) over `claimed`, the `claimed_tasks` value after
/// the change. Anything but a mapping claims nothing. The result holds all four variables.
pub(super) async fn refresh(
    reads: &dyn ObserverReads,
    variables: &Map<String, Value>,
    claimed: Option<&Value>,
) -> Result<Map<String, Value>, ReadDeadline> {
    let declared = reads.tdd_skill();
    let mut tasks = Vec::new();
    let claimed = claimed.and_then(Value::as_object);
    for task_id in claimed.into_iter().flat_map(Map::keys) {
        // `_load_task` (:127-142) logs a task that is gone or a store raise, and skips it.
        if let ObserverRead::Available(task) = reads.task(task_id).await.check_deadline()? {
            tasks.push(task);
        }
    }
    Ok(skill_state(&tasks, declared.as_deref(), variables))
}

/// `build_claimed_task_extra_skill_state` (:55-97) over the loaded claimed tasks in claim order,
/// with `declared` the TDD skill name and `variables` the post-change variables.
pub(crate) fn skill_state(
    tasks: &[TaskRow],
    declared: Option<&str>,
    variables: &Map<String, Value>,
) -> Map<String, Value> {
    let mut extras: Vec<String> = Vec::new();
    let mut requires_tdd = false;
    let mut is_source_work = false;
    for task in tasks {
        let skills = string_list(task.additional_skills.as_ref());
        let needs_tdd = task_requires_tdd(task, &skills, declared);
        is_source_work |= task.category.as_deref().is_some_and(|category| {
            SOURCE_WORK.contains(&py_strip(category).to_lowercase().as_str())
        });
        extend_unique(&mut extras, skills);
        if needs_tdd {
            requires_tdd = true;
            extend_unique(&mut extras, declared.map(str::to_owned));
        }
    }
    // A malformed identity can never load, so it must not hold the gate (:88-90).
    let mut unresolvable = string_list(variables.get(UNRESOLVABLE));
    extend_unique(
        &mut unresolvable,
        extras
            .iter()
            .filter(|skill| instruction_identity(skill).is_none())
            .cloned(),
    );
    unresolvable.retain(|skill| extras.contains(skill));
    let mut merge = Map::new();
    merge.insert("claimed_task_extra_skills".into(), extras.into());
    merge.insert(UNRESOLVABLE.into(), unresolvable.into());
    merge.insert("claimed_task_requires_tdd".into(), requires_tdd.into());
    merge.insert("claimed_task_is_source_work".into(), is_source_work.into());
    merge
}

/// `task_requires_tdd` (:36-51).
fn task_requires_tdd(task: &TaskRow, skills: &[String], declared: Option<&str>) -> bool {
    if string_list(task.labels.as_ref())
        .iter()
        .any(|label| label == "tdd:required")
        || declared.is_some_and(|name| skills.iter().any(|skill| skill == name))
    {
        return true;
    }
    let text = task
        .validation_criteria
        .as_deref()
        .unwrap_or_default()
        .to_lowercase();
    // `\bword\b`: the word stands as a whole run of word characters.
    let has_word = |word: &str| text.split(|ch| !py_word_char(ch)).any(|run| run == word);
    declared.is_some_and(|name| text.contains(name))
        || text.contains("tdd evidence")
        || ["red", "green", "refactor"].into_iter().all(has_word)
        || (text.contains("failing test") && text.contains("before implementation"))
}

/// `_string_list` (:145-148): a list's non-blank text items, stripped.
fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(py_strip)
        .filter(|item| !item.is_empty())
        .map(String::from)
        .collect()
}

/// `_extend_unique` (:169-171).
fn extend_unique(items: &mut Vec<String>, values: impl IntoIterator<Item = String>) {
    for value in values {
        if !items.contains(&value) {
            items.push(value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::tdd_skill_from_config;
    use serde_json::{Map, Value, json};

    #[test]
    fn tdd_skill_config_preserves_the_declared_name() {
        let names = ["fixture-check-2", "fixture-other"];
        let observed = names.map(|name| {
            tdd_skill_from_config(&Map::from_iter([
                ("workflow.tdd_skill".into(), json!(name)),
                ("tdd_skill".into(), json!("fixture-ignored")),
            ]))
        });
        assert_eq!(observed, names.map(|name| Some(name.to_owned())));
    }

    #[test]
    fn tdd_skill_config_skips_missing_or_invalid_declarations() {
        assert_eq!(tdd_skill_from_config(&Map::new()), None);
        let unqualified = Map::from_iter([("tdd_skill".into(), json!("fixture-check"))]);
        assert_eq!(tdd_skill_from_config(&unqualified), None);
        for value in [
            Value::Null,
            json!(false),
            json!(["fixture-check"]),
            json!(""),
            json!(" fixture-check "),
            json!("Fixture/check"),
            json!("fixture-check:references/entry.md"),
        ] {
            let values = Map::from_iter([("workflow.tdd_skill".into(), value.clone())]);
            assert_eq!(tdd_skill_from_config(&values), None, "{value}");
        }
    }
}
