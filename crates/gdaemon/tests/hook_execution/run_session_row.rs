//! Which session row an agent run's hook may use (#27277).
//!
//! A hook of an agent run uses the row of its own run's session and no other. A first hook fills
//! in the row the daemon stored for the run. Only a run with no recorded child creates one.

use anyhow::{Context as _, Result, anyhow};
use gobby_core::admission::AgentClaims;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::write_fence::WriteFence;
use gobby_ingress::adapter_execution::AdapterExecutionError;
use serde_json::{Value, json};

use super::{
    Delivery, HUB, Hub, NODE, NODE_PROJECT, PROJECT, Parts, Recorder, allow, binding, run,
    session_codex_observations,
};

const RUN: &str = "27277000-0000-4000-8000-0000000000a1";
/// The run's own session, which its token names.
const OWN: &str = "27277000-0000-4000-8000-000000000001";
const OWN_CONVERSATION: &str = "conversation-own";
/// The session the run is bound to after a `/clear`.
const SUCCESSOR: &str = "27277000-0000-4000-8000-000000000002";
const SUCCESSOR_CONVERSATION: &str = "conversation-successor";
/// A session of no run.
const SEAT: &str = "27277000-0000-4000-8000-000000000003";
const SEAT_CONVERSATION: &str = "conversation-seat";
/// Conversations no session has.
const NEW: &str = "conversation-new";
const SECOND: &str = "conversation-second";
const DEPLOYMENT: &str = "runsessionrow0001";

/// A hook as its CLI names it, its event, and the CLI.
type Named = (&'static str, &'static str, &'static str);

const CLIS: [&str; 5] = ["claude", "codex", "grok", "droid", "agy"];

/// A start, a PreCompact and an ordinary hook of each CLI. AGY has no PreCompact.
const HOOKS: [Named; 14] = [
    ("session-start", "SessionStart", "claude"),
    ("pre-compact", "PreCompact", "claude"),
    ("pre-tool-use", "PreToolUse", "claude"),
    ("SessionStart", "SessionStart", "codex"),
    ("PreCompact", "PreCompact", "codex"),
    ("PreToolUse", "PreToolUse", "codex"),
    ("session_start", "SessionStart", "grok"),
    ("pre_compact", "PreCompact", "grok"),
    ("pre_tool_use", "PreToolUse", "grok"),
    ("SessionStart", "SessionStart", "droid"),
    ("PreCompact", "PreCompact", "droid"),
    ("PreToolUse", "PreToolUse", "droid"),
    ("SessionStart", "SessionStart", "agy"),
    ("PreToolUse", "PreToolUse", "agy"),
];

/// The hooks of the CLIs that choose their own conversation.
fn choosers() -> impl Iterator<Item = Named> {
    HOOKS.into_iter().filter(|named| named.2 != "claude")
}

/// The conversation a freshly spawned seat of `cli` reports. Only Claude is started with the id
/// of its stored row (command_builder.py:90, nodes/agents/provider_command.rs:50). The builders
/// give the others an id for a resume only (command_builder.py:127, :139, :180 and :196).
fn first_conversation(cli: &str) -> &'static str {
    if cli == "claude" { OWN } else { NEW }
}

/// A session row with its variables.
type Row = Option<(String, Option<String>)>;

fn sql(hub: &Hub, statement: &str) -> Result<()> {
    connect_readwrite_without_grant(hub.database.url())?.batch_execute(statement)?;
    Ok(())
}

/// Stores a session of `cli` as a live seat leaves it, with nothing for a hook to fill in.
fn stores(
    hub: &Hub,
    cli: &str,
    (id, conversation): (&str, &str),
    project: &str,
    status: &str,
) -> Result<()> {
    hub.session(id, conversation, HUB, cli, project)?;
    sql(
        hub,
        &format!(
            "UPDATE sessions SET status = '{status}', transcript_path = '/synthetic/{id}.jsonl',
                    workspace_path = '/synthetic/{id}', terminal_context = '{{\"marker\": \"{id}\"}}'
              WHERE id = '{id}'"
        ),
    )
}

/// A hub with the running run of `cli` and its own session.
fn hub(cli: &str) -> Result<Hub> {
    let hub = Hub::new(Some(HUB))?;
    stores(&hub, cli, (OWN, OWN_CONVERSATION), PROJECT, "interrupted")?;
    sql(
        &hub,
        &format!(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider,
                    status, prompt)
             VALUES ('{RUN}', '{HUB}', '{OWN}', '{OWN}', '{cli}', 'running', 'fixture');
             UPDATE sessions SET agent_run_id = '{RUN}', agent_depth = 1 WHERE id = '{OWN}'"
        ),
    )?;
    Ok(hub)
}

fn row(hub: &Hub, id: &str) -> Result<Row> {
    Ok(connect_readwrite_without_grant(hub.database.url())?
        .query_opt(
            "SELECT row_to_json(s)::text, v.variables::text FROM sessions s
               LEFT JOIN session_variables v ON v.session_id = s.id
              WHERE s.id = $1::text::uuid",
            &[&id],
        )?
        .map(|row| (row.get(0), row.get(1))))
}

fn status(hub: &Hub, id: &str) -> Result<String> {
    let (row, _) = row(hub, id)?.context("the session's row")?;
    let row: Value = serde_json::from_str(&row)?;
    Ok(row["status"].as_str().unwrap_or_default().to_owned())
}

/// The sessions stored for `conversation`.
fn stored(hub: &Hub, conversation: &str) -> Result<i64> {
    Ok(connect_readwrite_without_grant(hub.database.url())?
        .query_one(
            "SELECT count(*) FROM sessions WHERE external_id = $1",
            &[&conversation],
        )?
        .get(0))
}

/// A hook that names `conversation`, with a terminal, transcript and folder of its own.
fn hook(hub: &Hub, (_, event, _): Named, conversation: &str) -> Value {
    let mut input = json!({
        "session_id": conversation,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": event,
        "transcript_path": "/synthetic/caller.jsonl",
        "terminal_context": {"marker": "caller"},
    });
    match event {
        // A startup of a new conversation waits for its first prompt; a resume creates its row.
        "SessionStart" if [NEW, SECOND].contains(&conversation) => {
            input["source"] = json!("resume");
        }
        "SessionStart" => input["source"] = json!("startup"),
        "PreCompact" => input["trigger"] = json!("manual"),
        _ => {
            input["tool_name"] = json!("Read");
            input["tool_input"] = json!({"file_path": "README.md"});
            input["tool_use_id"] = json!("synthetic-tool");
        }
    }
    input
}

/// `input` as the hook `named`, from a caller that names no run and no session.
fn sent((hook, _, cli): Named, input: Value) -> Delivery {
    Delivery::claude(hook, EpochScope::Local, input).source(cli)
}

/// `input` from the run, with the token and session header the daemon gave it.
fn from_run(named: Named, input: Value) -> Delivery {
    let mut delivery = sent(named, input).header(OWN).agent_run();
    delivery.agent = Some(AgentClaims {
        kind: "session".to_owned(),
        session_id: OWN.to_owned(),
        project_id: PROJECT.to_owned(),
        machine_id: HUB.to_owned(),
        agent_run_id: Some(RUN.to_owned()),
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    });
    delivery
}

/// Runs `delivery` through the composed door. Whether the door answers or refuses it is the
/// caller's to judge.
fn deliver(hub: &Hub, delivery: &Delivery) -> Result<Result<(), String>> {
    // Serve binds the Codex observations over the user's home; a Codex hook is refused without.
    let parts = Parts {
        codex: Some(session_codex_observations(Some(hub.home.as_path()))),
        ..Parts::with(&Recorder::new(allow))
    };
    Ok(run(&binding(hub, parts), delivery)?
        .map(drop)
        .map_err(|error| format!("{error:?}")))
}

fn accepted(hub: &Hub, delivery: &Delivery) -> Result<()> {
    deliver(hub, delivery)?.map_err(|error| anyhow!("refused: {error}"))
}

/// Every hook whose delivery changed the seat's row or the run's own, by hook and seat status.
fn changed(seat_project: &str, delivery: impl Fn(&Hub, Named) -> Delivery) -> Result<Vec<String>> {
    let mut changed = Vec::new();
    for named in HOOKS {
        for seat_status in ["interrupted", "expired"] {
            let hub = hub(named.2)?;
            let seat = (SEAT, SEAT_CONVERSATION);
            stores(&hub, named.2, seat, seat_project, seat_status)?;
            let before = (row(&hub, SEAT)?, row(&hub, OWN)?);
            // A refusal and an answer both satisfy the rule; only the rows decide.
            let _ = deliver(&hub, &delivery(&hub, named))?;
            let after = (row(&hub, SEAT)?, row(&hub, OWN)?);
            for (name, before, after) in
                [("seat", &before.0, &after.0), ("own", &before.1, &after.1)]
            {
                if before != after {
                    changed.push(format!(
                        "{} {} {seat_status} {name}: {}",
                        named.2,
                        named.1,
                        difference(before, after)?
                    ));
                }
            }
        }
    }
    Ok(changed)
}

/// The columns that differ, and the status the row has now.
fn difference(before: &Row, after: &Row) -> Result<String> {
    let (Some((before, had)), Some((after, has))) = (before, after) else {
        return Ok("the row".to_owned());
    };
    let before: Value = serde_json::from_str(before)?;
    let after: Value = serde_json::from_str(after)?;
    let mut columns: Vec<&str> = after
        .as_object()
        .context("a row")?
        .iter()
        .filter(|(column, value)| before.get(column.as_str()) != Some(value))
        .map(|(column, _)| column.as_str())
        .collect();
    if had != has {
        columns.push("variables");
    }
    Ok(format!("{} (now {})", columns.join(","), after["status"]))
}

/// The run's hook names a conversation whose session is in another project, and its own project.
/// RED: that session's row changes.
#[test]
fn a_runs_hook_changes_no_row_of_a_session_in_another_project() -> Result<()> {
    let changed = changed(NODE_PROJECT, |hub, named| {
        let mut input = hook(hub, named, SEAT_CONVERSATION);
        input["project_id"] = json!(PROJECT);
        from_run(named, input)
    })?;
    assert_eq!(changed, Vec::<String>::new());
    Ok(())
}

/// The run's hook names that session's project, which is not the token's. RED: that session's
/// row changes.
#[test]
fn a_runs_hook_names_no_project_but_its_tokens() -> Result<()> {
    let changed = changed(NODE_PROJECT, |hub, named| {
        let mut input = hook(hub, named, SEAT_CONVERSATION);
        input["project_id"] = json!(NODE_PROJECT);
        from_run(named, input)
    })?;
    assert_eq!(changed, Vec::<String>::new());
    Ok(())
}

/// The session is in the run's own project. RED: its row changes.
#[test]
fn a_runs_hook_changes_no_row_of_another_session_in_its_project() -> Result<()> {
    let changed = changed(PROJECT, |hub, named| {
        from_run(named, hook(hub, named, SEAT_CONVERSATION))
    })?;
    assert_eq!(changed, Vec::<String>::new());
    Ok(())
}

/// The hook claims a run that nobody verified, and names no session in its header. RED: the
/// session its conversation names changes.
#[test]
fn an_unverified_runs_hook_changes_no_existing_row() -> Result<()> {
    let changed = changed(PROJECT, |hub, named| {
        let input = hook(hub, named, SEAT_CONVERSATION);
        sent(named, input).hub_key().agent_run()
    })?;
    assert_eq!(changed, Vec::<String>::new());
    Ok(())
}

/// The run's hook names a new conversation and a project that is not the token's, so only the
/// project rule can stop it. RED: a row is created in that project.
#[test]
fn a_runs_hook_creates_no_row_in_another_project() -> Result<()> {
    let mut created = Vec::new();
    for named in HOOKS {
        let hub = hub(named.2)?;
        // A refusal and an answer both satisfy the rule; only the rows decide.
        let _ = deliver(&hub, &in_another_project(&hub, named))?;
        if stored(&hub, NEW)? != 0 {
            created.push(format!("{} {}", named.2, named.1));
        }
    }
    assert_eq!(created, Vec::<String>::new());
    Ok(())
}

/// The run's hook of a new conversation, naming a project that is not the token's.
fn in_another_project(hub: &Hub, named: Named) -> Delivery {
    let mut input = hook(hub, named, NEW);
    input["project_id"] = json!(NODE_PROJECT);
    from_run(named, input)
}

/// Every row a hook of a run could write before its refusal.
fn everything(hub: &Hub) -> Result<Vec<String>> {
    let mut client = connect_readwrite_without_grant(hub.database.url())?;
    let mut rows = Vec::new();
    for table in [
        "sessions",
        "session_variables",
        "agent_runs",
        "session_startup_marks",
    ] {
        for row in client.query(
            &format!("SELECT row_to_json(t)::text FROM {table} t ORDER BY 1"),
            &[],
        )? {
            rows.push(format!("{table} {}", row.get::<_, String>(0)));
        }
    }
    Ok(rows)
}

/// Both rules refuse with the claim check's answer for a session the caller does not own
/// (session_claim.rs `forbidden`), so the caller cannot tell them apart, and write nothing.
/// Ingress records that code as final, so the hook is not queued for replay
/// (hook_inbox_drain_claimant.rs). RED: the door answers both hooks.
#[test]
fn both_refusals_give_the_claim_checks_answer() -> Result<()> {
    let mut wrong = Vec::new();
    for named in HOOKS {
        let hub = hub(named.2)?;
        let seat = (SEAT, SEAT_CONVERSATION);
        stores(&hub, named.2, seat, PROJECT, "interrupted")?;
        let session = from_run(named, hook(&hub, named, SEAT_CONVERSATION));
        wrong.extend(unrefused(&hub, named, "session", &session)?);
        let project = in_another_project(&hub, named);
        wrong.extend(unrefused(&hub, named, "project", &project)?);
    }
    assert_eq!(wrong, Vec::<String>::new());
    Ok(())
}

/// What is wrong when `delivery` does not get the claim check's answer, or writes a row.
fn unrefused(hub: &Hub, named: Named, case: &str, delivery: &Delivery) -> Result<Option<String>> {
    let refused = Err(format!(
        "{:?}",
        AdapterExecutionError::Forbidden {
            code: "session_claimant_mismatch"
        }
    ));
    let before = everything(hub)?;
    let answer = deliver(hub, delivery)?;
    let wrote = everything(hub)? != before;
    Ok((answer != refused || wrote)
        .then(|| format!("{} {} {case}: {answer:?}, wrote: {wrote}", named.2, named.1)))
}

/// A hub whose run has the row the spawn writer stores before its CLI starts: its conversation
/// is its own id (src/gobby/agents/session.py:208).
fn spawned(cli: &str) -> Result<Hub> {
    let hub = hub(cli)?;
    sql(
        &hub,
        &format!(
            "UPDATE sessions SET external_id = id::text, status = 'active',
                    transcript_path = NULL, terminal_context = NULL
              WHERE id = '{OWN}'"
        ),
    )?;
    Ok(hub)
}

/// The hook a spawned CLI sends first: a startup, or any other hook when that one is lost.
fn first_hook(hub: &Hub, named: Named) -> Delivery {
    let mut input = hook(hub, named, first_conversation(named.2));
    if named.1 == "SessionStart" {
        input["source"] = json!("startup");
    }
    from_run(named, input)
}

/// The conversation of the run's own row, and its status.
fn own(hub: &Hub) -> Result<(String, String)> {
    let (own, _) = row(hub, OWN)?.context("the run's row")?;
    let own: Value = serde_json::from_str(&own)?;
    let text = |column: &str| own[column].as_str().unwrap_or_default().to_owned();
    Ok((text("external_id"), text("status")))
}

/// A spawned seat's first hook fills in the row the daemon stored before its CLI started, and
/// creates no second one. Control for Claude. RED for the CLIs that choose their own
/// conversation: the stored row keeps its own id.
#[test]
fn a_spawned_seats_first_hook_fills_in_its_stored_row() -> Result<()> {
    let mut wrong = Vec::new();
    for named in HOOKS {
        let hub = spawned(named.2)?;
        let conversation = first_conversation(named.2);
        let answer = deliver(&hub, &first_hook(&hub, named))?;
        let (own, _) = row(&hub, OWN)?.context("the run's row")?;
        let own: Value = serde_json::from_str(&own)?;
        let found = (
            answer,
            stored(&hub, conversation)?,
            own["external_id"].as_str() == Some(conversation),
            own["terminal_context"].is_object(),
        );
        if found != (Ok(()), 1, true, true) {
            wrong.push(format!("{} {}: {found:?}", named.2, named.1));
        }
    }
    assert_eq!(wrong, Vec::<String>::new());
    Ok(())
}

/// After its first hook a spawned seat's conversation is known, for Claude from its launch. A
/// second conversation with the run's token is refused and writes nothing, and the seat's own
/// next hook still uses its row. RED: the second conversation is answered.
#[test]
fn a_second_conversation_of_a_run_is_refused() -> Result<()> {
    let mut wrong = Vec::new();
    for cli in CLIS {
        let hub = spawned(cli)?;
        let conversation = first_conversation(cli);
        let hooks = || HOOKS.into_iter().filter(|named| named.2 == cli);
        let start = hooks().next().context("the CLI's start")?;
        accepted(&hub, &first_hook(&hub, start))?;
        for named in hooks() {
            let second = from_run(named, hook(&hub, named, SECOND));
            wrong.extend(unrefused(&hub, named, "second", &second)?);
            let next = deliver(&hub, &from_run(named, hook(&hub, named, conversation)))?;
            let found = (next, own(&hub)?.0, stored(&hub, conversation)?);
            if found != (Ok(()), conversation.to_owned(), 1) {
                wrong.push(format!("{cli} {} own next: {found:?}", named.1));
            }
        }
    }
    assert_eq!(wrong, Vec::<String>::new());
    Ok(())
}

/// A spawned seat's first hook names a conversation that another row of its CLI holds, in any
/// project and any status, or the id of another session. Both are refused, and nothing is
/// written. RED: the hooks are answered.
#[test]
fn a_runs_first_hook_takes_no_conversation_of_another_session() -> Result<()> {
    let taken = [
        (SEAT, "taken-live", PROJECT, "active"),
        (SUCCESSOR, "taken-expired", PROJECT, "expired"),
        (
            "27277000-0000-4000-8000-000000000004",
            "taken-elsewhere",
            NODE_PROJECT,
            "active",
        ),
        (
            "27277000-0000-4000-8000-000000000005",
            "taken-deleted",
            NODE_PROJECT,
            "deleted",
        ),
    ];
    let mut wrong = Vec::new();
    for named in HOOKS {
        let hub = spawned(named.2)?;
        for (id, conversation, project, status) in taken {
            stores(&hub, named.2, (id, conversation), project, status)?;
        }
        for conversation in taken.map(|seat| seat.1).into_iter().chain([SEAT]) {
            let delivery = from_run(named, hook(&hub, named, conversation));
            wrong.extend(unrefused(&hub, named, conversation, &delivery)?);
        }
    }
    assert_eq!(wrong, Vec::<String>::new());
    Ok(())
}

/// Control, passes on RED: the stored row is filled in only for the live run that it and the run
/// record name, on one machine, for the run's CLI, and only while the row is live.
#[test]
fn a_first_hook_fills_in_no_row_that_is_not_its_live_runs() -> Result<()> {
    let run = |change: &str| format!("UPDATE agent_runs SET {change} WHERE id = '{RUN}'");
    let session = |change: &str| format!("UPDATE sessions SET {change} WHERE id = '{OWN}'");
    let cases = [
        ("run ended", run("status = 'success'")),
        (
            "run names another child",
            run(&format!("child_session_id = '{SEAT}'")),
        ),
        ("row names no run", session("agent_run_id = NULL")),
        (
            "run of another machine",
            run(&format!("machine_id = '{NODE}'")),
        ),
        (
            "row of another machine",
            session(&format!("machine_id = '{NODE}'")),
        ),
        ("row of another CLI", session("source = 'claude'")),
        ("row expired", session("status = 'expired'")),
        ("row deleted", session("status = 'deleted'")),
    ];
    let mut wrong = Vec::new();
    for cli in CLIS.into_iter().filter(|cli| *cli != "claude") {
        for (case, change) in &cases {
            let hub = spawned(cli)?;
            stores(&hub, cli, (SEAT, SEAT_CONVERSATION), PROJECT, "active")?;
            sql(&hub, change)?;
            let before = own(&hub)?;
            for named in choosers().filter(|named| named.2 == cli) {
                // A refusal and an answer both satisfy the rule; only the row decides.
                let _ = deliver(&hub, &first_hook(&hub, named))?;
                let after = own(&hub)?;
                if after != before {
                    wrong.push(format!("{cli} {} {case}: {after:?}", named.1));
                }
            }
        }
    }
    assert_eq!(wrong, Vec::<String>::new());
    Ok(())
}

/// Control, passes on RED: a daemon that lost its lease writes nothing for a first hook, whether
/// another daemon superseded it or its own fence was revoked.
#[test]
fn a_first_hook_after_a_lost_lease_writes_nothing() -> Result<()> {
    for cli in CLIS {
        for revoked in [false, true] {
            let hub = spawned(cli)?;
            sql(
                &hub,
                &format!(
                    "INSERT INTO deployment_runtime (deployment_token, fencing_epoch,
                            grant_signing_secret)
                     VALUES ('{DEPLOYMENT}', {}, 'fixture')",
                    if revoked { 1 } else { 2 }
                ),
            )?;
            hub.pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
            if revoked {
                hub.pool.revoke_fence();
            }
            let before = everything(&hub)?;
            for named in HOOKS.into_iter().filter(|named| named.2 == cli) {
                // A refusal and an answer both satisfy the rule; only the rows decide.
                let _ = deliver(&hub, &first_hook(&hub, named))?;
                assert!(
                    everything(&hub)? == before,
                    "{cli} {}, revoked: {revoked}",
                    named.1
                );
            }
        }
    }
    Ok(())
}

/// Control, passes on RED: the launch id, in the header and the terminal context, fills in
/// nothing without a verified token, whether or not the hook also names a run.
#[test]
fn a_launch_id_without_a_token_fills_in_nothing() -> Result<()> {
    let mut wrong = Vec::new();
    for named in choosers() {
        for names_run in [false, true] {
            let hub = spawned(named.2)?;
            let before = own(&hub)?;
            let mut delivery = first_hook(&hub, named);
            delivery.agent = None;
            delivery.agent_run = names_run;
            delivery.input["terminal_context"]["gobby_session_id"] = json!(OWN);
            // A refusal and an answer both satisfy the rule; only the row decides.
            let _ = deliver(&hub, &delivery)?;
            let after = own(&hub)?;
            if after != before {
                wrong.push(format!(
                    "{} {}, names a run: {names_run}: {after:?}",
                    named.2, named.1
                ));
            }
        }
    }
    assert_eq!(wrong, Vec::<String>::new());
    Ok(())
}

/// Control, passes on RED: the first hook of a run with no recorded child creates its row.
#[test]
fn a_first_hook_of_a_run_with_no_child_creates_a_row() -> Result<()> {
    for named in HOOKS {
        let hub = hub(named.2)?;
        sql(
            &hub,
            &format!(
                "UPDATE agent_runs SET child_session_id = NULL WHERE id = '{RUN}';
                 UPDATE sessions SET agent_run_id = NULL WHERE id = '{OWN}'"
            ),
        )?;
        accepted(&hub, &from_run(named, hook(&hub, named, NEW)))?;
        assert_eq!(stored(&hub, NEW)?, 1, "{}", named.1);
    }
    Ok(())
}

/// Control, passes on RED: a run's later hooks use its own row. The manual compact marks it.
#[test]
fn a_runs_later_hooks_use_its_own_row() -> Result<()> {
    for named in HOOKS {
        let hub = hub(named.2)?;
        let before = row(&hub, OWN)?;
        accepted(&hub, &from_run(named, hook(&hub, named, OWN_CONVERSATION)))?;
        assert!(row(&hub, OWN)? != before, "{} {}", named.2, named.1);
        assert_eq!(stored(&hub, OWN_CONVERSATION)?, 1, "{}", named.1);
        if named.1 == "PreCompact" {
            assert_eq!(status(&hub, OWN)?, "awaiting_handoff");
        }
    }
    Ok(())
}

/// Control, passes on RED: after a `/clear` the run is bound to the successor, while its token
/// still names the first session. Its hooks use the successor's row.
#[test]
fn a_runs_hooks_after_a_clear_use_the_successors_row() -> Result<()> {
    for named in HOOKS {
        let hub = hub(named.2)?;
        stores(
            &hub,
            named.2,
            (SUCCESSOR, SUCCESSOR_CONVERSATION),
            PROJECT,
            "interrupted",
        )?;
        sql(
            &hub,
            &format!(
                "UPDATE sessions SET agent_run_id = NULL WHERE id = '{OWN}';
                 UPDATE sessions SET agent_run_id = '{RUN}', agent_depth = 1
                  WHERE id = '{SUCCESSOR}';
                 UPDATE agent_runs SET child_session_id = '{SUCCESSOR}' WHERE id = '{RUN}'"
            ),
        )?;
        let before = (row(&hub, OWN)?, row(&hub, SUCCESSOR)?);
        accepted(
            &hub,
            &from_run(named, hook(&hub, named, SUCCESSOR_CONVERSATION)),
        )?;
        assert!(row(&hub, OWN)? == before.0, "{} {}", named.2, named.1);
        assert!(row(&hub, SUCCESSOR)? != before.1, "{} {}", named.2, named.1);
        if named.1 == "PreCompact" {
            assert_eq!(status(&hub, SUCCESSOR)?, "awaiting_handoff");
        }
    }
    Ok(())
}

/// Control, passes on RED: an ACP child shares its conversation with the web chat session that
/// started it, and its hooks use that row and create none. Its start is skipped
/// (session_start/admission.rs `acp_child`). It carries no run header: its launcher sets none and
/// turns the installed hooks off (gcore acp/launch.rs `force_child_markers`).
#[test]
fn an_acp_childs_hook_uses_its_web_chat_parent() -> Result<()> {
    for named in HOOKS.into_iter().filter(|named| named.1 != "SessionStart") {
        let hub = hub(named.2)?;
        let seat = (SEAT, SEAT_CONVERSATION);
        stores(&hub, named.2, seat, PROJECT, "interrupted")?;
        sql(
            &hub,
            &format!("UPDATE sessions SET session_type = 'web_chat' WHERE id = '{SEAT}'"),
        )?;
        let before = row(&hub, SEAT)?;
        let mut input = hook(&hub, named, SEAT_CONVERSATION);
        input["terminal_context"] = json!({"gobby_acp_child": "1"});
        accepted(&hub, &sent(named, input))?;
        assert!(row(&hub, SEAT)? != before, "{} {}", named.2, named.1);
        assert_eq!(stored(&hub, SEAT_CONVERSATION)?, 1, "{}", named.1);
    }
    Ok(())
}

/// Control, passes on RED: a seat marked for a handoff that nobody asked for is active again
/// after its own next ordinary hook.
#[test]
fn a_falsely_marked_seat_is_active_after_its_own_next_hook() -> Result<()> {
    for named in HOOKS.into_iter().filter(|named| named.1 == "PreToolUse") {
        let hub = hub(named.2)?;
        let seat = (SEAT, SEAT_CONVERSATION);
        stores(&hub, named.2, seat, PROJECT, "awaiting_handoff")?;
        let input = hook(&hub, named, SEAT_CONVERSATION);
        accepted(&hub, &sent(named, input).header(SEAT))?;
        assert_eq!(status(&hub, SEAT)?, "active", "{}", named.2);
    }
    Ok(())
}
