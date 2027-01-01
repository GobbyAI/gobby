//! A run's tool hook that ends with no session runs no tool (#27779).
//!
//! The rules read a session's own limits from its row, so a run whose hook finds no row is
//! refused before them. A seat that no run owns keeps its rules without a session.

use super::*;

const REFUSAL: &str = "blocking tool call for safety";

/// The hooks that decide whether a tool runs.
const DECISIONS: [Named; 7] = [
    ("pre-tool-use", "PreToolUse", "claude"),
    ("PreToolUse", "PreToolUse", "codex"),
    ("pre_tool_use", "PreToolUse", "grok"),
    ("PreToolUse", "PreToolUse", "droid"),
    ("PreToolUse", "PreToolUse", "agy"),
    ("permission-request", "PermissionRequest", "claude"),
    ("PermissionRequest", "PermissionRequest", "codex"),
];

/// What a hook met: whether the rules ran, the session they ran for, and whether the answer is
/// the shared refusal.
type Met = (bool, Option<Uuid>, bool);

const REFUSED: Met = (false, None, true);

fn met(hub: &Hub, delivery: &Delivery) -> Result<Met> {
    let pass = Recorder::new(allow);
    let parts = Parts {
        codex: Some(session_codex_observations(Some(hub.home.as_path()))),
        ..Parts::with(&pass)
    };
    let outcome = run(&binding(hub, parts), delivery)?
        .map_err(|error| anyhow!("the door refused the delivery: {error:?}"))?;
    let refused = Value::Object(outcome.response)
        .to_string()
        .contains(REFUSAL);
    let seen = pass.seen();
    Ok((
        seen.is_some(),
        seen.and_then(|seen| seen.session_id),
        refused,
    ))
}

/// Every decision hook of `delivery` over `hub` that did not meet `want`.
fn unmet(
    hub: fn(&str) -> Result<Hub>,
    want: Met,
    delivery: impl Fn(&Hub, Named) -> Delivery,
) -> Result<Vec<String>> {
    let mut wrong = Vec::new();
    for named in DECISIONS {
        let hub = hub(named.2)?;
        let found = met(&hub, &delivery(&hub, named))?;
        if found != want {
            wrong.push(format!("{} {}: {found:?}", named.2, named.1));
        }
    }
    Ok(wrong)
}

/// Admission takes `#N` for the token's own session. The door binds a row by its id alone.
#[test]
fn a_verified_run_whose_header_binds_no_row_runs_no_tool() -> Result<()> {
    let wrong = unmet(hub, REFUSED, |hub, named| {
        from_run(named, hook(hub, named, OWN_CONVERSATION)).header("#1")
    })?;
    assert_eq!(wrong, Vec::<String>::new());
    Ok(())
}

/// The dispatcher picks no session here, so nothing is left to settle.
#[test]
fn a_claimed_run_of_an_unknown_conversation_runs_no_tool() -> Result<()> {
    let wrong = unmet(hub, REFUSED, |hub, named| {
        sent(named, hook(hub, named, NEW))
            .header(OWN)
            .hub_key()
            .agent_run()
    })?;
    assert_eq!(wrong, Vec::<String>::new());
    Ok(())
}

/// The control: a launched run has its session at its first hook, also when that is a tool hook.
#[test]
fn a_spawned_runs_first_tool_hook_has_its_session() -> Result<()> {
    let own = (true, Some(Uuid::parse_str(OWN)?), false);
    assert_eq!(unmet(spawned, own, first_hook)?, Vec::<String>::new());
    Ok(())
}

/// A hub whose one session belongs to no run.
fn unowned(cli: &str) -> Result<Hub> {
    let hub = Hub::new(Some(HUB))?;
    stores(&hub, cli, (SEAT, SEAT_CONVERSATION), PROJECT, "active")?;
    Ok(hub)
}

/// The control: a seat with no run and no session keeps its rules. Its header names a session of
/// another conversation, so neither the door nor the dispatcher binds one.
#[test]
fn an_unspawned_seat_without_a_session_keeps_its_rules() -> Result<()> {
    let wrong = unmet(unowned, (true, None, false), |hub, named| {
        sent(named, hook(hub, named, NEW)).header(SEAT)
    })?;
    assert_eq!(wrong, Vec::<String>::new());
    Ok(())
}
