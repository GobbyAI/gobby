//! The team binding an admit step's output carries, the facts AG-5 reads, and the read port.

use serde_json::{Value, json};
use unicode_properties::{GeneralCategoryGroup, UnicodeGeneralCategory};

use super::{BoxFut, TeamError, TeamReadFailure, TeamRefusal, TeamRefusalCode};

/// The pipeline step whose output carries a team's record.
pub const ADMISSION_STEP: &str = "admit";
/// A team bound to an epic's open leaves.
pub const EPIC_MODE: &str = "epic";
/// A team bound to one task; also the mode of a record written before modes existed.
pub const SINGLE_MODE: &str = "single";
/// The checkout_mode of a treeless team, whose seats work in the main checkout.
pub const TREELESS: &str = "none";
/// The checkout_mode of a team with its own branch and worktree.
pub const WORKTREE: &str = "worktree";

/// One admitted team: its task, branch and worktree, and the admitting execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TeamBinding {
    pub team_id: String,
    pub task_id: String,
    pub project_id: String,
    pub branch: String,
    pub base_branch: String,
    /// None for a treeless team, whose record carries an explicit null.
    pub worktree_id: Option<String>,
    pub worktree_path: Option<String>,
    /// Reviewer definitions the team admits; a join must name one of them.
    pub reviewers: Vec<String>,
    pub mode: String,
    /// The resolved runbook tab, shared by replacements and later seat spawns.
    pub tab_title: Option<String>,
    pub parent_team_id: Option<String>,
}

/// Where a pipeline seat spawn asks to run, as the spawn tool received it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SeatTarget {
    pub task_id: Option<String>,
    pub checkout_mode: Option<String>,
    pub branch_name: Option<String>,
    pub base_branch: Option<String>,
    pub clone_id: Option<String>,
    pub worktree_id: Option<String>,
    pub project_path: Option<String>,
    pub main_checkout: bool,
}

/// The binding in a team record, `Ok(None)` when the record is absent or incomplete.
///
/// Fields are read in binding order, so a record missing an earlier field is incomplete before
/// its reviewers are judged. A record whose reviewers are neither a list, a mapping nor null is
/// refused.
pub fn binding_from_record(record: &Value) -> Result<Option<TeamBinding>, TeamRefusal> {
    let Some(record) = record.as_object() else {
        return Ok(None);
    };
    let text = |key: &str| {
        record
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    // A tree field present as null is a treeless team's; absent, the record is incomplete.
    let tree_field = |key: &str| match record.get(key) {
        Some(Value::Null) => Some(None),
        _ => text(key).map(Some),
    };
    // The tab and the parent read null or absent as none.
    let nullable = |key: &str| match record.get(key) {
        None | Some(Value::Null) => Some(None),
        _ => text(key).map(Some),
    };
    let (Some(team_id), Some(task_id), Some(project_id), Some(branch), Some(base_branch)) = (
        text("team_id"),
        text("task_id"),
        text("project_id"),
        text("branch"),
        text("base_branch"),
    ) else {
        return Ok(None);
    };
    let (Some(worktree_id), Some(worktree_path)) =
        (tree_field("worktree_id"), tree_field("worktree_path"))
    else {
        return Ok(None);
    };
    let reviewers = reviewer_names(record.get("reviewers"))?;
    // Records admitted before epic mode carry no mode: they are single-task teams.
    let mode = text("mode").unwrap_or_else(|| SINGLE_MODE.to_owned());
    let (Some(tab_title), Some(parent_team_id)) =
        (nullable("tab_title"), nullable("parent_team_id"))
    else {
        return Ok(None);
    };
    Ok(Some(TeamBinding {
        team_id,
        task_id,
        project_id,
        branch,
        base_branch,
        worktree_id,
        worktree_path,
        reviewers,
        mode,
        tab_title,
        parent_team_id,
    }))
}

/// The record a binding writes, with every key Python's dataclass serialization writes.
pub fn binding_record(binding: &TeamBinding) -> Value {
    json!({
        "team_id": binding.team_id,
        "task_id": binding.task_id,
        "project_id": binding.project_id,
        "branch": binding.branch,
        "base_branch": binding.base_branch,
        "worktree_id": binding.worktree_id,
        "worktree_path": binding.worktree_path,
        "reviewers": binding.reviewers,
        "mode": binding.mode,
        "tab_title": binding.tab_title,
        "parent_team_id": binding.parent_team_id,
    })
}

/// The reviewer definitions a stored admission names.
///
/// A list names them; a mapping, as persisted before reviewers became a list, names them by key;
/// null names none. Any other stored value is refused rather than read as none.
pub(crate) fn reviewer_names(value: Option<&Value>) -> Result<Vec<String>, TeamRefusal> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => Ok(items.iter().map(py_str).collect()),
        Some(Value::Object(map)) => Ok(map.keys().cloned().collect()),
        Some(other) => {
            let kind = match other {
                Value::Bool(_) => "bool",
                Value::Number(number) if number.is_f64() => "float",
                Value::Number(_) => "int",
                _ => "str",
            };
            Err(TeamRefusal::new(
                TeamRefusalCode::TeamRecordInvalid,
                format!("reviewers must be a list or a mapping, not {kind}"),
            ))
        }
    }
}

/// The team record in an admit row's output, complete or not; output that is not a JSON
/// object holds none.
pub(crate) fn recorded_team(step: Option<&StepRow>) -> Option<Value> {
    let output = step?.output_json.as_deref()?;
    serde_json::from_str::<Value>(output)
        .ok()?
        .get("team")
        .filter(|team| team.is_object())
        .cloned()
}

/// The canonical admission binding of team execution `team_id`, read from its admit row alone.
pub(crate) async fn team_binding<R: TeamReads + ?Sized>(
    reads: &R,
    team_id: &str,
) -> Result<Option<TeamBinding>, TeamError> {
    let step = reads.admission_step(team_id).await?;
    let record = recorded_team(step.as_ref()).unwrap_or(Value::Null);
    Ok(binding_from_record(&record)?)
}

/// A UUID reference in canonical lowercase hyphenated form, as Python's `uuid.UUID(str)` reads
/// it: `urn:` and `uuid:` dropped, braces stripped from both ends, hyphens removed, then exactly
/// 32 hex digits. Python's `int()` also takes surrounding whitespace, a sign and digit
/// underscores inside those 32 characters; this port refuses them, which only ever refuses a
/// reference Python would read as a different, zero-padded UUID.
pub(crate) fn parse_uuid_reference(raw: &str) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    let bare = raw.replace("urn:", "").replace("uuid:", "");
    let hex: String = bare
        .trim_matches(|c| c == '{' || c == '}')
        .chars()
        .filter(|c| *c != '-')
        .collect();
    if hex.len() != 32 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    uuid::Uuid::parse_str(&hex)
        .ok()
        .map(|parsed| parsed.hyphenated().to_string())
}

/// Python's `str()` of a stored JSON value, as an f-string writes it.
pub(crate) fn py_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => py_repr(other),
    }
}

/// Python's `repr()` of a stored JSON value, for the scalars a record field holds.
pub(crate) fn py_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::String(text) => str_repr(text),
        other => other.to_string(),
    }
}

/// Python's `repr()` of a `str`: single quotes unless the text holds one and no double quote,
/// the quote and backslash escaped, `\t`, `\n` and `\r` by name, and every other character
/// `str.isprintable()` refuses by its code point.
pub(crate) fn str_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for character in text.chars() {
        match character {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if c == ' '
                || !matches!(
                    c.general_category_group(),
                    GeneralCategoryGroup::Other | GeneralCategoryGroup::Separator
                ) =>
            {
                out.push(c);
            }
            c => {
                let code = u32::from(c);
                let escaped = match code {
                    0..=0xff => format!("\\x{code:02x}"),
                    0x100..=0xffff => format!("\\u{code:04x}"),
                    _ => format!("\\U{code:08x}"),
                };
                out.push_str(&escaped);
            }
        }
    }
    out.push(quote);
    out
}

/// Whether Python's `str.strip()` leaves nothing: every character is whitespace.
pub(crate) fn py_blank(text: &str) -> bool {
    text.chars()
        .all(|c| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}

/// A session row's fields the team checks read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionFacts {
    pub id: String,
    pub source: String,
    pub external_id: String,
    pub project_id: Option<String>,
    pub machine_id: Option<String>,
    pub parent_session_id: Option<String>,
    pub agent_run_id: Option<String>,
}

/// A stored pipeline definition as the execution row holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DefinitionRead {
    /// Null or empty definition JSON.
    Missing,
    /// Definition JSON the pipeline model refuses.
    Unparseable,
    Parsed {
        declares_admit_step: bool,
    },
}

/// A pipeline execution row's fields the team checks read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutionFacts {
    pub id: String,
    pub project_id: String,
    /// The stored status text: pending, running, waiting_approval, completed, failed, cancelled...
    pub status: String,
    pub definition: DefinitionRead,
}

/// An admit step row: its id and its stored output text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepRow {
    pub id: String,
    pub execution_id: String,
    pub output_json: Option<String>,
}

/// A task row's fields the team checks read; the owner computes the derived states.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskFacts {
    pub id: String,
    pub project_id: String,
    pub seq_num: Option<i64>,
    pub title: String,
    pub task_type: String,
    pub closed: bool,
    /// Open and not escalated (`is_task_actionable`).
    pub actionable: bool,
    /// Unresolved dependencies or a merge hold (`is_task_blocked`).
    pub blocked: bool,
    pub escalated: bool,
    pub claimed_by_session_id: Option<String>,
}

/// A live team as the shared live-team rows define it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopeTeam {
    pub team_id: String,
    pub task_id: String,
    pub mode: String,
}

/// An open task below an epic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopedTask {
    pub id: String,
    pub parent_task_id: Option<String>,
    pub task_type: String,
    pub claimed_by_session_id: Option<String>,
}

/// An agent run row's fields the seat lineage reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunFacts {
    pub id: String,
    pub task_id: Option<String>,
    pub parent_session_id: Option<String>,
    /// `resume_metadata_json.resume_previous_run_id` when it is a string.
    pub resume_previous_run_id: Option<String>,
}

/// The read port every team check uses. Owners bind it over shared rows.
pub trait TeamReads: Send + Sync {
    fn session<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxFut<'a, Result<Option<SessionFacts>, TeamReadFailure>>;

    /// Project-scoped when `project_id` is given; unscoped for a team id read.
    fn execution<'a>(
        &'a self,
        project_id: Option<&'a str>,
        id: &'a str,
    ) -> BoxFut<'a, Result<Option<ExecutionFacts>, TeamReadFailure>>;

    /// The execution's admit step row.
    fn admission_step<'a>(
        &'a self,
        execution_id: &'a str,
    ) -> BoxFut<'a, Result<Option<StepRow>, TeamReadFailure>>;

    fn task<'a>(&'a self, id: &'a str) -> BoxFut<'a, Result<Option<TaskFacts>, TeamReadFailure>>;

    /// A task reference resolved in `project_id`; None when it names no task there.
    fn resolve_task_ref<'a>(
        &'a self,
        reference: &'a str,
        project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, TeamReadFailure>>;

    /// A worktree reference resolved to its id; None when it names none.
    fn resolve_tree_ref<'a>(
        &'a self,
        reference: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, TeamReadFailure>>;

    /// The live teams bound to `task_ids`, in admit row order.
    fn live_teams<'a>(
        &'a self,
        task_ids: &'a [String],
    ) -> BoxFut<'a, Result<Vec<ScopeTeam>, TeamReadFailure>>;

    /// Every ancestor of a task, open or closed.
    fn ancestor_ids<'a>(
        &'a self,
        task_id: &'a str,
    ) -> BoxFut<'a, Result<Vec<String>, TeamReadFailure>>;

    /// Every open task below a task, at any depth, ordered by id.
    fn open_descendants<'a>(
        &'a self,
        task_id: &'a str,
    ) -> BoxFut<'a, Result<Vec<ScopedTask>, TeamReadFailure>>;

    /// Whether any task names this one as its parent.
    fn has_children<'a>(&'a self, task_id: &'a str) -> BoxFut<'a, Result<bool, TeamReadFailure>>;

    fn agent_run<'a>(
        &'a self,
        run_id: &'a str,
    ) -> BoxFut<'a, Result<Option<RunFacts>, TeamReadFailure>>;

    fn agent_run_by_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Result<Option<RunFacts>, TeamReadFailure>>;

    /// Whether the session's installed definition declares the team manager variable true.
    fn declares_team_manager<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Result<bool, TeamReadFailure>>;
}
