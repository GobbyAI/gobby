//! Scoped terminal enrichment and process checks for the session owner.

use gobby_core::{
    hook_ledger::EpochScope,
    process_identity::{
        ProcessInfo, is_single_session_cli, stable_cli_pid_with,
        table::{ProcessFacts, process_facts},
    },
};
use gobby_workflows::event::{HookEvent, SessionSource};
use serde_json::{Map, Value};
use tokio::runtime::Handle;

use super::{cli_claim::create_time_matches, lookup::BoundSession};

#[cfg(test)]
mod tests;

const CLEAR_ORIGIN: &str = "gobby_codex_clear_origin";
const PROCESS_IDENTITY_KEYS: &[&str] = &[
    "parent_pid",
    "parent_create_time",
    "parent_name",
    "tty",
    "term_program",
    "gobby_session_id",
    "gobby_parent_session_id",
    "gobby_agent_run_id",
    "gobby_project_id",
    "gobby_workflow_name",
    "gobby_acp_child",
    "gobby_terminal_id",
    "gobby_pane_ref",
];

pub(super) async fn enrich_admitted_context(event: &mut HookEvent, scope: EpochScope) {
    enrich_seated_context(event, scope, None).await;
}

/// [`enrich_admitted_context`], keeping a proven seat only while its process has the proven
/// birth.
pub(super) async fn enrich_seated_context(
    event: &mut HookEvent,
    scope: EpochScope,
    proven_birth: Option<f64>,
) {
    let context = event
        .data
        .get("terminal_context")
        .and_then(Value::as_object);
    let cwd = event
        .cwd
        .as_deref()
        .or_else(|| event.data.get("cwd").and_then(Value::as_str));
    let nominated_local_parent = matches!(scope, EpochScope::Local)
        && context
            .and_then(|context| context.get("parent_pid"))
            .and_then(positive_pid)
            .is_some();
    let mut enriched = None;
    if nominated_local_parent && let Ok(runtime) = Handle::try_current() {
        let context = context.cloned();
        let cwd = cwd.map(str::to_owned);
        enriched = runtime
            .spawn_blocking(move || {
                let cwd = cwd.as_deref();
                let scope = Some(scope);
                enrich_owned_terminal_context(context, cwd, scope, proven_birth, process_facts)
            })
            .await
            .ok()
            .flatten();
    }
    // Without a live probe, sanitize the input and record no local process identity.
    if let Some(mut enriched) =
        enriched.or_else(|| enrich_terminal_context(context, cwd, Some(scope), |_| None))
    {
        if nominated_local_parent
            && event.source == SessionSource::Codex
            && !enriched.contains_key("parent_pid")
        {
            clear_process_identity(&mut enriched);
        }
        event
            .data
            .insert("terminal_context".into(), Value::Object(enriched));
    }
}

fn enrich_terminal_context(
    context: Option<&Map<String, Value>>,
    cwd: Option<&str>,
    scope: Option<EpochScope>,
    inspect: impl FnMut(u32) -> Option<ProcessFacts>,
) -> Option<Map<String, Value>> {
    enrich_owned_terminal_context(context.cloned(), cwd, scope, None, inspect)
}

/// `proven_birth` is the birth of the seat the daemon proved for `parent_pid`, if it proved one.
fn enrich_owned_terminal_context(
    context: Option<Map<String, Value>>,
    cwd: Option<&str>,
    scope: Option<EpochScope>,
    proven_birth: Option<f64>,
    mut inspect: impl FnMut(u32) -> Option<ProcessFacts>,
) -> Option<Map<String, Value>> {
    let cwd = cwd.map(str::trim).filter(|cwd| !cwd.is_empty());
    if context.is_none() && cwd.is_none() {
        return None;
    }
    let mut enriched = context.unwrap_or_default();
    enriched.remove(CLEAR_ORIGIN);
    if let Some(cwd) = cwd
        && enriched
            .get("cwd")
            .and_then(Value::as_str)
            .is_none_or(|text| text.trim().is_empty())
    {
        enriched.insert("cwd".into(), Value::String(cwd.into()));
    }
    enriched.remove("parent_create_time");
    enriched.remove("parent_name");
    if !matches!(scope, Some(EpochScope::Remote(_))) {
        record_local_parent(&mut enriched, proven_birth, &mut inspect);
    }
    Some(enriched)
}

fn record_local_parent(
    context: &mut Map<String, Value>,
    proven_birth: Option<f64>,
    inspect: &mut impl FnMut(u32) -> Option<ProcessFacts>,
) {
    let Some(pid) = context.get("parent_pid").and_then(positive_pid) else {
        return;
    };
    let facts = inspect(pid);
    if let Some(proven) = proven_birth
        && !facts
            .as_ref()
            .is_some_and(|facts| create_time_matches(facts.birth.created_at, proven))
    {
        clear_process_identity(context);
        return;
    }
    let Some(facts) = facts else {
        context.remove("parent_pid");
        return;
    };
    let mut birth = facts.birth.created_at;
    let sender = ProcessInfo {
        name: facts.birth.name,
        argv: Some(facts.argv),
        parent: (facts.parent_pid != 0).then_some(facts.parent_pid),
    };
    if !is_single_session_cli(&sender) {
        clear_process_identity(context);
        return;
    }
    let mut name = None;
    if sender.name == "droid"
        && let Some(parent_pid) = sender.parent.filter(|parent| *parent != pid)
        && let Some(parent_facts) = inspect(parent_pid)
        && parent_facts.birth.created_at <= birth
    {
        let parent = ProcessInfo {
            name: parent_facts.birth.name,
            argv: Some(parent_facts.argv),
            parent: (parent_facts.parent_pid != 0).then_some(parent_facts.parent_pid),
        };
        if stable_cli_pid_with(pid, |candidate| {
            Some(if candidate == pid {
                sender.clone()
            } else {
                parent.clone()
            })
        }) == Some(parent_pid)
        {
            context.insert("parent_pid".into(), Value::from(parent_pid));
            birth = parent_facts.birth.created_at;
            name = Some(parent.name);
        }
    }
    context.insert("parent_create_time".into(), Value::from(birth));
    context.insert(
        "parent_name".into(),
        Value::String(name.unwrap_or(sender.name)),
    );
}

/// Removes every fact that names the process or pane a hook came from.
pub fn clear_process_identity(context: &mut Map<String, Value>) {
    for key in PROCESS_IDENTITY_KEYS {
        context.remove(*key);
    }
}

fn positive_pid(value: &Value) -> Option<u32> {
    value
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok())
        .or_else(|| value.as_str()?.trim().parse::<u32>().ok())
        .filter(|pid| *pid != 0)
}

/// Revalidate the recorded process on an admitted local session row.
pub async fn recorded_local_process(
    scope: EpochScope,
    hub_machine: &str,
    session: &BoundSession,
) -> Option<(u32, ProcessFacts)> {
    let row = session.row();
    if !matches!(scope, EpochScope::Local)
        || hub_machine.is_empty()
        || row.machine_id.as_deref() != Some(hub_machine)
    {
        return None;
    }
    let context = row.terminal_context.as_ref()?.as_object()?;
    let pid = positive_pid(context.get("parent_pid")?)?;
    let birth = context.get("parent_create_time")?;
    let recorded_birth = birth
        .as_f64()
        .or_else(|| birth.as_str()?.trim().parse().ok())?;
    if !recorded_birth.is_finite() {
        return None;
    }
    let facts = Handle::try_current()
        .ok()?
        .spawn_blocking(move || matching_process_facts(pid, recorded_birth, process_facts))
        .await
        .ok()??;
    Some((pid, facts))
}

fn matching_process_facts(
    pid: u32,
    recorded_birth: f64,
    mut inspect: impl FnMut(u32) -> Option<ProcessFacts>,
) -> Option<ProcessFacts> {
    inspect(pid).filter(|facts| (facts.birth.created_at - recorded_birth).abs() < 1.0)
}
