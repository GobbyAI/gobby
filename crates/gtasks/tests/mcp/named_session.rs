//! An operator key or browser call that names a session acts as that session (RED 5177, #26985).
//!
//! Python's proxy lets an operator principal speak for any session it names
//! (`mcp_proxy/server.py:478-500`, `_speaks_for_caller`): the tool then answers as that session.
//! A named session that does not resolve is refused before the tool body (`server.py:442-446`).
//! Natively the operator principal is `ToolCaller::ApiKey` or `ToolCaller::Browser`; nothing
//! compares the named session's project or machine (ruling 50).
//!
//! Each equivalence row runs the same seeded call twice, each on its own fresh hub database:
//! once as the session's own bearer, once as the operator naming that session. The answers and
//! every public table's rows must match once the run-specific values are masked: ids that exist
//! in only one run's seed or are new, and times.
//!
//! The refused callers keep each tool's existing answer (ruling a94fd45f): no caller, or a
//! daemon-owned caller, naming a session (D1), and a session bearer dispatched as another
//! session. A refused caller is answered before any lookup, so naming an unknown task or a
//! known one gets the same answer.

use std::collections::BTreeSet;

use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::mcp::LauncherScope;
use gobby_tasks::mcp::{claim_candidate_fragments, create_candidate_fragment};

use super::claim::Activity;
use super::claim_answers::{
    CALLER, OWNER, PROJECT, TASK, de_escalate_ok, delete_ok, escalate_ok, link_ok, reopen_ok, seed,
    snapshot_with_sessions,
};
use super::update::{insert_definitions, insert_session, seed_recorded, update_registry};
use super::*;

/// The project and machine a moved session is stored in.
const OTHER_PROJECT: &str = "da200000-0000-4000-8000-000000000001";
const OTHER_MACHINE: &str = "da200000-0000-4000-8000-000000000002";
/// A session and a task that no row holds.
const MISSING_SESSION: &str = "da200000-0000-4000-8000-0000000000fe";
const MISSING_TASK: &str = "da200000-0000-4000-8000-0000000000ff";

/// The 13 tools whose caller check this pair changes.
const TOOLS: [&str; 13] = [
    "create_task",
    "delegate_task",
    "claim_task",
    "update_task",
    "add_label",
    "remove_label",
    "reopen_task",
    "escalate_task",
    "de_escalate_task",
    "link_task_to_session",
    "release_task_claim",
    "hand_off_task_claim",
    "delete_task",
];

macro_rules! recorded_case {
    ($name:literal, $project:literal, $sql:expr) => {
        Case {
            name: $name,
            project: $project,
            json: include_str!(concat!("../../../../tests/contracts/v3/", $name, ".json")),
            sql: $sql,
        }
    };
}

macro_rules! recorded_seed {
    ($name:literal) => {
        include_str!(concat!(
            "../../../../tests/contracts/v3/seeds/",
            $name,
            ".sql"
        ))
    };
}

fn recorded(tool: &str) -> Case {
    match tool {
        "update_task" => recorded_case!(
            "tasks_mcp_update_task_ok",
            "75a8c869-4f16-53ca-be7e-14c6847d4824",
            recorded_seed!("tasks_mcp_update_task_ok")
        ),
        "add_label" => recorded_case!(
            "tasks_mcp_add_label_ok",
            "9cb939f0-d535-571a-8d3d-8c7bb7d1c1f9",
            recorded_seed!("tasks_mcp_add_label_ok")
        ),
        "remove_label" => recorded_case!(
            "tasks_mcp_remove_label_ok",
            "b8801b58-2336-5172-9431-34b2e2627cc4",
            recorded_seed!("tasks_mcp_remove_label_ok")
        ),
        "create_task" => recorded_case!(
            "tasks_mcp_create_task_ok",
            "6ccaa446-7b3b-565f-94f1-036e07b364bf",
            ""
        ),
        "delegate_task" => recorded_case!(
            "tasks_mcp_delegate_task_ok",
            "429a68f5-7ca5-57a3-ad3d-f42679ba8a5b",
            recorded_seed!("tasks_mcp_delegate_task_ok")
        ),
        "reopen_task" => reopen_ok(),
        "escalate_task" => escalate_ok(),
        "de_escalate_task" => de_escalate_ok(),
        "link_task_to_session" => link_ok(),
        "release_task_claim" => release_ok(),
        "hand_off_task_claim" => hand_off_ok(),
        "delete_task" => delete_ok(),
        other => panic!("no recorded case for {other}"),
    }
}

/// One seeded call: the registry serving the tool, the session bearer's own context, and the
/// arguments.
struct Fixture {
    registry: ToolRegistry,
    context: ToolContext,
    arguments: Value,
}

/// Seed the call `tool` makes as a session that may make it, as its recorded success seeds it;
/// `claim_task` claims an open task of [`seed`] as [`CALLER`].
async fn fixture(tool: &str, url: &str, client: &Client) -> Result<Fixture> {
    if tool == "claim_task" {
        seed(client).await?;
        return Ok(Fixture {
            registry: registry(claim_candidate_fragments(
                pool(url)?,
                MACHINE.parse()?,
                None,
                None,
                Some(Activity::new(url, true)?),
            ))?,
            context: session_context(CALLER, PROJECT),
            arguments: json!({"task_id": TASK}),
        });
    }
    let case = recorded(tool);
    let arguments = parsed(case.json)["invocation"]["arguments"].clone();
    let (registry, context) = match tool {
        "update_task" | "add_label" | "remove_label" => {
            let (context, _checkout) = seed_recorded(client, &case, None).await?;
            (update_registry(url, &Vacated::new(true))?, context)
        }
        "create_task" => {
            let (context, _checkout) = seed_recorded(client, &case, None).await?;
            let config = config_channel(ConfigEpoch::unpublished()).1;
            let create =
                create_candidate_fragment(pool(url)?, MACHINE.parse()?, config, None, None);
            (registry(vec![create])?, context)
        }
        "delegate_task" => {
            let (context, _checkout) = seed_recorded(client, &case, None).await?;
            let claims = claim_candidate_fragments(pool(url)?, MACHINE.parse()?, None, None, None);
            (registry(claims)?, context)
        }
        "release_task_claim" | "hand_off_task_claim" => {
            seed_transfer(client, &case, "coordinator", &coordinator()).await?;
            let probe = ScriptedProbe::new(CheckoutState::Clean);
            let registry = transfer_registry(url, Some(probe))?.0;
            (registry, session_context(TRANSFER_CALLER, case.project))
        }
        _ => {
            seed_machine(client).await?;
            replay(client, &case).await?;
            insert_definitions(client, case.project).await?;
            insert_session(
                client,
                (REOPEN_WRITER, case.name, case.project, 1),
                "synthetic-plain",
                false,
            )
            .await?;
            let registry = if tool == "delete_task" {
                delete_registry(url, &Vacated::new(true))?
            } else {
                let probe = ScriptedProbe::new(CheckoutState::Clean);
                transfer_registry(url, Some(probe))?.0
            };
            (registry, session_context(REOPEN_WRITER, case.project))
        }
    };
    Ok(Fixture {
        registry,
        context,
        arguments,
    })
}

/// Store the session `context` names in [`OTHER_PROJECT`] on [`OTHER_MACHINE`].
async fn move_session(client: &Client, context: &ToolContext) -> Result<()> {
    let session = context.session_id.as_deref().expect("a named session");
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'moved session')",
            &[&OTHER_PROJECT],
        )
        .await?;
    insert_definitions(client, OTHER_PROJECT).await?;
    client
        .execute(
            "INSERT INTO machines (id, hostname, owner_user_id)
             SELECT $1::text::uuid, 'other', owner_user_id FROM machines
             WHERE id = $2::text::uuid",
            &[&OTHER_MACHINE, &MACHINE],
        )
        .await?;
    let moved = client
        .execute(
            "UPDATE sessions SET project_id = $2::text::uuid, machine_id = $3::text::uuid
             WHERE id = $1::text::uuid",
            &[&session, &OTHER_PROJECT, &OTHER_MACHINE],
        )
        .await?;
    assert_eq!(moved, 1, "the named session is stored");
    Ok(())
}

/// Call `tool` and answer as the REST transport does; an error the registry raises answers
/// `{"raised": <its text>}`.
async fn call(
    registry: &ToolRegistry,
    tool: &str,
    context: ToolContext,
    arguments: Value,
) -> Value {
    match registry.call(TASKS, tool, context, arguments).await {
        Ok(output) => rest_payload(output),
        Err(error) => json!({"raised": error.to_string()}),
    }
}

/// Every row of every public table, as `<table> <row JSON>`, sorted.
async fn every_row(client: &Client) -> Result<Vec<String>> {
    let tables: Vec<String> = client
        .query(
            "SELECT table_name::text FROM information_schema.tables
             WHERE table_schema = 'public' AND table_type = 'BASE TABLE' ORDER BY 1",
            &[],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    let mut rows = Vec::new();
    for table in tables {
        let query = format!("SELECT to_jsonb(t)::text FROM public.\"{table}\" t");
        for row in client.query(query.as_str(), &[]).await? {
            rows.push(format!("{table} {}", row.get::<_, String>(0)));
        }
    }
    rows.sort();
    Ok(rows)
}

/// One run of a call: the rows before and after it, and its answer.
struct Run {
    before: Vec<String>,
    answer: Value,
    after: Vec<String>,
}

/// Seed `tool`'s fixture on a fresh hub database, optionally move its session, and call it as
/// `caller`: `None` keeps the session bearer, `Some(caller)` swaps the caller in and keeps the
/// dispatched session, project and machine. `session` replaces the dispatched session.
fn run(
    tool: &str,
    caller: Option<Option<ToolCaller>>,
    session: Option<Option<&str>>,
    moved: bool,
) -> Result<Option<Run>> {
    let mut out = None;
    with_database_url(async |url, client| {
        let mut fixture = fixture(tool, &url, &client).await?;
        if moved {
            // A `#N` reference resolves in the named session's stored project, which moves with
            // it; a UUID names the same task in any project.
            if let Some(reference) = fixture.arguments["task_id"].as_str()
                && let Some(seq) = reference.strip_prefix('#')
            {
                let project = fixture.context.project_id.as_deref().expect("a project");
                let task: String = client
                    .query_one(
                        "SELECT id::text FROM tasks
                         WHERE project_id = $1::text::uuid AND seq_num = $2::text::int",
                        &[&project, &seq],
                    )
                    .await?
                    .get(0);
                fixture.arguments["task_id"] = json!(task);
            }
            move_session(&client, &fixture.context).await?;
        }
        let mut context = fixture.context;
        if let Some(caller) = caller {
            context.caller = caller;
        }
        if let Some(session) = session {
            context.session_id = session.map(str::to_owned);
        }
        let before = every_row(&client).await?;
        let answer = call(&fixture.registry, tool, context, fixture.arguments).await;
        let after = every_row(&client).await?;
        out = Some(Run {
            before,
            answer,
            after,
        });
        Ok(())
    })?;
    Ok(out)
}

fn is_hex(byte: u8) -> bool {
    byte.is_ascii_hexdigit()
}

/// Whether `text` starts with a UUID in its hyphenated form.
fn uuid_at(text: &[u8]) -> bool {
    text.len() >= 36
        && text[..36]
            .iter()
            .enumerate()
            .all(|(index, byte)| match index {
                8 | 13 | 18 | 23 => *byte == b'-',
                _ => is_hex(*byte),
            })
}

/// The length of the time that starts `text`, if one does: `YYYY-MM-DD[T ]HH:MM:SS` with any
/// fraction and offset.
fn time_at(text: &[u8]) -> Option<usize> {
    let digits =
        |range: std::ops::Range<usize>| range.into_iter().all(|i| text[i].is_ascii_digit());
    if text.len() < 19
        || !digits(0..4)
        || text[4] != b'-'
        || !digits(5..7)
        || text[7] != b'-'
        || !digits(8..10)
        || !matches!(text[10], b'T' | b' ')
        || !digits(11..13)
        || text[13] != b':'
        || !digits(14..16)
        || text[16] != b':'
        || !digits(17..19)
    {
        return None;
    }
    let mut end = 19;
    if text.get(end) == Some(&b'.') {
        end += 1;
        while text.get(end).is_some_and(u8::is_ascii_digit) {
            end += 1;
        }
    }
    match text.get(end) {
        Some(b'Z') => end += 1,
        Some(b'+' | b'-') => {
            let mut offset = end + 1;
            while text
                .get(offset)
                .is_some_and(|byte| byte.is_ascii_digit() || *byte == b':')
            {
                offset += 1;
            }
            if offset > end + 1 {
                end = offset;
            }
        }
        _ => {}
    }
    Some(end)
}

/// Every UUID in `rows`.
fn uuids<'a>(rows: impl IntoIterator<Item = &'a String>) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for row in rows {
        let bytes = row.as_bytes();
        let mut index = 0;
        while index < bytes.len() {
            if uuid_at(&bytes[index..]) {
                found.insert(row[index..index + 36].to_owned());
                index += 36;
            } else {
                index += 1;
            }
        }
    }
    found
}

/// `text` with every UUID outside `kept` as `<uuid>`, every time as `<time>`, and every number
/// of ten or more integer digits (an epoch time) as `<epoch>`.
fn mask(text: &str, kept: &BTreeSet<String>) -> String {
    let bytes = text.as_bytes();
    let mut masked = String::with_capacity(text.len());
    let mut index = 0;
    while index < bytes.len() {
        let free = index == 0 || !bytes[index - 1].is_ascii_alphanumeric();
        let time = if free { time_at(&bytes[index..]) } else { None };
        if free && uuid_at(&bytes[index..]) {
            let id = &text[index..index + 36];
            masked.push_str(if kept.contains(id) { id } else { "<uuid>" });
            index += 36;
        } else if let Some(length) = time {
            masked.push_str("<time>");
            index += length;
        } else if free && bytes[index].is_ascii_digit() {
            let mut end = index;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if end - index >= 10 {
                if bytes.get(end) == Some(&b'.') {
                    end += 1;
                    while end < bytes.len() && bytes[end].is_ascii_digit() {
                        end += 1;
                    }
                }
                masked.push_str("<epoch>");
            } else {
                masked.push_str(&text[index..end]);
            }
            index = end;
        } else {
            let character = text[index..].chars().next().expect("a character");
            masked.push(character);
            index += character.len_utf8();
        }
    }
    masked
}

fn masked_rows(rows: &[String], kept: &BTreeSet<String>) -> Vec<String> {
    let mut masked: Vec<String> = rows.iter().map(|row| mask(row, kept)).collect();
    masked.sort();
    masked
}

/// The operator run answers and changes rows exactly as the session run does. With
/// `changes`, the session run must change rows, so a refusal on both sides is not equivalence.
fn assert_equivalent(label: &str, session: Option<Run>, operator: Option<Run>, changes: bool) {
    // Both runs are skipped without a test hub.
    let (Some(session), Some(operator)) = (session, operator) else {
        return;
    };
    if changes {
        assert_ne!(
            session.after, session.before,
            "{label}: the session's own call changes rows"
        );
    }
    let kept: BTreeSet<String> = uuids(&session.before)
        .intersection(&uuids(&operator.before))
        .cloned()
        .collect();
    assert_eq!(
        mask(&operator.answer.to_string(), &kept),
        mask(&session.answer.to_string(), &kept),
        "{label}: answer"
    );
    assert_eq!(
        masked_rows(&operator.after, &kept),
        masked_rows(&session.after, &kept),
        "{label}: rows"
    );
}

fn operator_key() -> ToolCaller {
    ToolCaller::ApiKey {
        user_id: "operator".to_owned(),
    }
}

fn browser() -> ToolCaller {
    ToolCaller::Browser {
        user_id: "operator".to_owned(),
    }
}

/// Row A, B: `caller` naming the session acts as it.
fn acts_as_the_session(tool: &str, caller: ToolCaller) -> Result<()> {
    let session = run(tool, None, None, false)?;
    let operator = run(tool, Some(Some(caller)), None, false)?;
    assert_equivalent(tool, session, operator, true);
    Ok(())
}

#[test]
fn an_operator_key_naming_a_session_creates_a_task_as_it() -> Result<()> {
    acts_as_the_session("create_task", operator_key())
}

#[test]
fn an_operator_key_naming_a_session_delegates_a_task_as_it() -> Result<()> {
    acts_as_the_session("delegate_task", operator_key())
}

#[test]
fn an_operator_key_naming_a_session_claims_a_task_as_it() -> Result<()> {
    acts_as_the_session("claim_task", operator_key())
}

#[test]
fn an_operator_key_naming_a_session_updates_a_task_as_it() -> Result<()> {
    acts_as_the_session("update_task", operator_key())
}

#[test]
fn an_operator_key_naming_a_session_adds_a_label_as_it() -> Result<()> {
    acts_as_the_session("add_label", operator_key())
}

#[test]
fn an_operator_key_naming_a_session_removes_a_label_as_it() -> Result<()> {
    acts_as_the_session("remove_label", operator_key())
}

#[test]
fn an_operator_key_naming_a_session_reopens_a_task_as_it() -> Result<()> {
    acts_as_the_session("reopen_task", operator_key())
}

#[test]
fn an_operator_key_naming_a_session_escalates_a_task_as_it() -> Result<()> {
    acts_as_the_session("escalate_task", operator_key())
}

#[test]
fn an_operator_key_naming_a_session_de_escalates_a_task_as_it() -> Result<()> {
    acts_as_the_session("de_escalate_task", operator_key())
}

#[test]
fn an_operator_key_naming_a_session_links_a_task_as_it() -> Result<()> {
    acts_as_the_session("link_task_to_session", operator_key())
}

#[test]
fn an_operator_key_naming_a_session_releases_a_claim_as_it() -> Result<()> {
    acts_as_the_session("release_task_claim", operator_key())
}

#[test]
fn an_operator_key_naming_a_session_hands_off_a_claim_as_it() -> Result<()> {
    acts_as_the_session("hand_off_task_claim", operator_key())
}

#[test]
fn an_operator_key_naming_a_session_deletes_a_task_as_it() -> Result<()> {
    acts_as_the_session("delete_task", operator_key())
}

#[test]
fn a_browser_naming_a_session_claims_a_task_as_it() -> Result<()> {
    acts_as_the_session("claim_task", browser())
}

/// Row C: the named session is stored in another project on another machine, in both runs.
/// Nothing compares them (ruling 50), so the operator still acts as the session.
fn acts_as_a_session_of_another_project(tool: &str) -> Result<()> {
    let session = run(tool, None, None, true)?;
    let operator = run(tool, Some(Some(operator_key())), None, true)?;
    assert_equivalent(tool, session, operator, true);
    Ok(())
}

#[test]
fn an_operator_key_reopens_a_task_as_a_session_of_another_project() -> Result<()> {
    acts_as_a_session_of_another_project("reopen_task")
}

#[test]
fn an_operator_key_updates_a_task_as_a_session_of_another_project() -> Result<()> {
    acts_as_a_session_of_another_project("update_task")
}

#[test]
fn an_operator_key_deletes_a_task_as_a_session_of_another_project() -> Result<()> {
    acts_as_a_session_of_another_project("delete_task")
}

/// Row D: an operator naming a session no row holds is refused with Python's text
/// (`server.py:442-446`, the dispatched id quoted: D4) and changes nothing.
fn refuses_an_unknown_session(tool: &str) -> Result<()> {
    let Some(refused) = run(
        tool,
        Some(Some(operator_key())),
        Some(Some(MISSING_SESSION)),
        false,
    )?
    else {
        return Ok(());
    };
    assert_answer(
        &refused.answer,
        &json!({"raised": format!(
            "EXECUTION_ERROR: session_id '{MISSING_SESSION}' not found. \
             Use a session UUID, <project>#N, or local #N reference."
        )}),
        tool,
    );
    assert_eq!(refused.after, refused.before, "{tool}: no row changes");
    Ok(())
}

#[test]
fn an_operator_key_naming_an_unknown_session_cannot_reopen() -> Result<()> {
    refuses_an_unknown_session("reopen_task")
}

#[test]
fn an_operator_key_naming_an_unknown_session_cannot_update() -> Result<()> {
    refuses_an_unknown_session("update_task")
}

#[test]
fn an_operator_key_naming_an_unknown_session_cannot_delete() -> Result<()> {
    refuses_an_unknown_session("delete_task")
}

/// Row E: an operator key that names no session answers as a call with no caller does.
fn answers_without_a_session(tool: &str) -> Result<()> {
    let anonymous = run(tool, Some(None), Some(None), false)?;
    let operator = run(tool, Some(Some(operator_key())), Some(None), false)?;
    assert_equivalent(tool, anonymous, operator, false);
    Ok(())
}

#[test]
fn an_operator_key_with_no_session_reopens_as_no_caller_does() -> Result<()> {
    answers_without_a_session("reopen_task")
}

#[test]
fn an_operator_key_with_no_session_updates_as_no_caller_does() -> Result<()> {
    answers_without_a_session("update_task")
}

#[test]
fn an_operator_key_with_no_session_deletes_as_no_caller_does() -> Result<()> {
    answers_without_a_session("delete_task")
}

/// The registries serving [`TOOLS`] over [`seed`]'s rows; `claim_task` confirms activity
/// through `activity`.
struct Registries {
    claims: ToolRegistry,
    updates: ToolRegistry,
    creates: ToolRegistry,
    deletes: ToolRegistry,
}

impl Registries {
    fn new(url: &str, activity: &Arc<Activity>) -> Result<Self> {
        Ok(Self {
            claims: registry(claim_candidate_fragments(
                pool(url)?,
                MACHINE.parse()?,
                None,
                Some(ScriptedProbe::new(CheckoutState::Clean)),
                Some(Arc::clone(activity) as _),
            ))?,
            updates: update_registry(url, &Vacated::new(true))?,
            creates: registry(vec![create_candidate_fragment(
                pool(url)?,
                MACHINE.parse()?,
                config_channel(ConfigEpoch::unpublished()).1,
                Some(Arc::clone(activity) as _),
                None,
            )])?,
            deletes: delete_registry(url, &Vacated::new(true))?,
        })
    }

    fn serving(&self, tool: &str) -> &ToolRegistry {
        match tool {
            "update_task" | "add_label" | "remove_label" => &self.updates,
            "create_task" => &self.creates,
            "delete_task" => &self.deletes,
            _ => &self.claims,
        }
    }
}

/// The argument through which `tool` looks a task up, and arguments for a call naming `task`
/// through it. `create_task` names no task of its own: it looks its parent up.
fn naming(tool: &str, task: &str) -> (&'static str, Value) {
    match tool {
        "create_task" => (
            "parent_task_id",
            json!({"title": "Synthetic child", "category": "code", "parent_task_id": task}),
        ),
        "delegate_task" => (
            "task_id",
            json!({"task_id": task, "delegated_to_session_ref": OWNER, "reason": "Synthetic"}),
        ),
        "update_task" => ("task_id", json!({"task_id": task, "title": "Synthetic"})),
        "add_label" | "remove_label" => ("task_id", json!({"task_id": task, "label": "synthetic"})),
        "reopen_task" | "escalate_task" | "de_escalate_task" => {
            ("task_id", json!({"task_id": task, "reason": "Synthetic"}))
        }
        "link_task_to_session" => ("task_id", json!({"task_id": task, "action": "worked_on"})),
        "release_task_claim" => (
            "task_id",
            json!({"task_id": task, "holder_session_ref": OWNER, "reason": "Synthetic"}),
        ),
        "hand_off_task_claim" => (
            "task_id",
            json!({
                "task_id": task,
                "holder_session_ref": OWNER,
                "recipient_session_ref": CALLER,
                "reason": "Synthetic",
            }),
        ),
        _ => ("task_id", json!({"task_id": task})),
    }
}

/// Call every tool as `context` with [`TASK`] named, and answer each tool's answer, with every
/// row change or session activity any call caused.
async fn refused_everywhere(
    url: &str,
    client: &Client,
    context: &ToolContext,
) -> Result<(Vec<(String, Value)>, Vec<String>)> {
    let activity = Activity::new(url, true)?;
    let registries = Registries::new(url, &activity)?;
    let before = snapshot_with_sessions(client).await?;
    let mut answers = Vec::new();
    let mut touched = Vec::new();
    for tool in TOOLS {
        let (_, arguments) = naming(tool, TASK);
        let answer = call(registries.serving(tool), tool, context.clone(), arguments).await;
        let asked = activity.take_asked();
        if !asked.is_empty() {
            touched.push(format!("{tool}: activity of {asked:?}"));
        }
        if snapshot_with_sessions(client).await? != before {
            touched.push(format!("{tool}: rows changed, here or in an earlier call"));
        }
        answers.push((tool.to_owned(), answer));
    }
    Ok((answers, touched))
}

/// [`seed`] with both sessions paused, so that marking either active would show.
async fn paused_seed(client: &Client) -> Result<()> {
    seed(client).await?;
    client
        .execute("UPDATE sessions SET status = 'paused'", &[])
        .await?;
    Ok(())
}

/// Each tool's existing answer to a caller that names a session but is no session bearer and
/// no operator (ruling a94fd45f, part 2).
fn preserved_answer(tool: &str) -> Value {
    const NO_SESSION: &str = "No session context available. Ensure session_id is set.";
    match tool {
        "reopen_task" | "escalate_task" | "de_escalate_task" => json!({
            "success": false,
            "status": "error",
            "error": NO_SESSION,
            "error_code": "SESSION_REQUIRED",
        }),
        "link_task_to_session" => json!({"success": false, "error": NO_SESSION}),
        "release_task_claim" | "hand_off_task_claim" => json!({
            "error": "Session context is required",
            "error_code": "session_required",
            "success": false,
        }),
        _ => json!({"raised": format!(
            "EXECUTION_ERROR: {tool} requires the verified session and project"
        )}),
    }
}

/// Row F: `caller` naming [`CALLER`] gets each tool's existing answer and changes nothing (D1).
fn keeps_each_answer(caller: Option<ToolCaller>, label: &str) -> Result<()> {
    with_database_url(async |url, client| {
        paused_seed(&client).await?;
        let context = ToolContext {
            caller,
            ..session_context(CALLER, PROJECT)
        };
        let (answers, touched) = refused_everywhere(&url, &client, &context).await?;
        assert_eq!(touched, Vec::<String>::new(), "{label}");
        assert_eq!(answers.len(), TOOLS.len());
        for (tool, answer) in &answers {
            assert_answer(answer, &preserved_answer(tool), &format!("{label}: {tool}"));
        }
        Ok(())
    })
}

#[test]
fn no_caller_naming_a_session_keeps_each_tools_answer() -> Result<()> {
    keeps_each_answer(None, "no caller")
}

#[test]
fn a_daemon_owned_caller_naming_a_session_keeps_each_tools_answer() -> Result<()> {
    let daemon = ToolCaller::DaemonOwned {
        launcher: LauncherScope::unbound(),
    };
    keeps_each_answer(Some(daemon), "daemon owned")
}

/// Row G: a session's own bearer keeps only its own session's standing. Dispatched as another
/// session, every tool refuses it and changes nothing.
#[test]
fn a_session_bearer_dispatched_as_another_session_is_refused() -> Result<()> {
    with_database_url(async |url, client| {
        paused_seed(&client).await?;
        let context = ToolContext {
            session_id: Some(OWNER.to_owned()),
            ..session_context(CALLER, PROJECT)
        };
        let (answers, touched) = refused_everywhere(&url, &client, &context).await?;
        assert_eq!(touched, Vec::<String>::new());
        let refusals: Vec<(String, Value)> = TOOLS
            .iter()
            .map(|tool| {
                let refusal = json!({"raised": format!(
                    "EXECUTION_ERROR: {tool} requires the verified session and project"
                )});
                ((*tool).to_owned(), refusal)
            })
            .collect();
        assert_eq!(answers, refusals);
        Ok(())
    })
}

/// Row H: a refused caller is answered before any lookup (ruling a94fd45f, part 1), so naming
/// an unknown task and naming a known one get the same answer, and neither changes anything.
/// Each tool's task is varied through the argument it looks a task up by ([`naming`]).
#[test]
fn a_refused_caller_gets_the_same_answer_for_an_unknown_and_a_known_task() -> Result<()> {
    with_database_url(async |url, client| {
        paused_seed(&client).await?;
        let activity = Activity::new(&url, true)?;
        let registries = Registries::new(&url, &activity)?;
        let before = snapshot_with_sessions(&client).await?;
        let named = session_context(CALLER, PROJECT);
        let refused = [
            (
                "no caller naming a session",
                ToolContext {
                    caller: None,
                    ..named.clone()
                },
            ),
            (
                "a daemon-owned caller naming a session",
                ToolContext {
                    caller: Some(ToolCaller::DaemonOwned {
                        launcher: LauncherScope::unbound(),
                    }),
                    ..named.clone()
                },
            ),
            (
                "an operator key naming an unknown session",
                ToolContext {
                    caller: Some(operator_key()),
                    session_id: Some(MISSING_SESSION.to_owned()),
                    ..named.clone()
                },
            ),
            (
                "a session bearer dispatched as another session",
                ToolContext {
                    session_id: Some(OWNER.to_owned()),
                    ..named
                },
            ),
        ];
        let mut touched = Vec::new();
        let mut differ = Vec::new();
        let mut calls = 0;
        for tool in TOOLS {
            for (label, context) in &refused {
                let mut answers = Vec::new();
                for task in [MISSING_TASK, TASK] {
                    let (argument, arguments) = naming(tool, task);
                    let registry = registries.serving(tool);
                    let answer = call(registry, tool, context.clone(), arguments).await;
                    calls += 1;
                    let case = format!("{tool}, {label}, {argument} {task}");
                    let asked = activity.take_asked();
                    if !asked.is_empty() {
                        touched.push(format!("{case}: activity of {asked:?}"));
                    }
                    if snapshot_with_sessions(&client).await? != before {
                        touched.push(format!("{case}: rows changed, here or in an earlier call"));
                    }
                    answers.push(answer);
                }
                if answers[0] != answers[1] {
                    differ.push(format!(
                        "{tool}, {label}: unknown task {} but known task {}",
                        answers[0], answers[1]
                    ));
                }
            }
        }
        assert_eq!(calls, TOOLS.len() * refused.len() * 2);
        assert_eq!(touched, Vec::<String>::new());
        assert_eq!(differ, Vec::<String>::new());
        Ok(())
    })
}
