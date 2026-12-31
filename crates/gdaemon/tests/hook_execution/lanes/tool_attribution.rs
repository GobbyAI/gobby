//! Rows for the tool attribution lane: what the door's bound tool handlers read and settle
//! through the production door. Every row but the H18 pin has a control that needs the tool
//! handlers bound, so each fails while they answer as `UnboundHandlers`.

use std::path::Path;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, ensure};
use chrono::{DateTime, Utc};
use gobby_agents::turn::{ResumedTool, TurnEvidence, TurnTransition};
use gobby_codeindex::jobs::trigger::EditTrigger;
use gobby_core::admission::AgentClaims;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_execution::lanes::{LaneOverrides, TurnComposer};
use gobby_daemon::hook_handlers::composer::provider_recovery::WakeBinding;
use gobby_ingress::adapter_execution::AdapterExecutionError;
use gobby_terminals::composer_ledger::BlockReason;
use gobby_workflows::engine::driver::{
    DriverError, DriverInput, DriverOutcome, OutcomeSnapshot, RuleDriver,
};
use gobby_workflows::event::{TurnDisposition, WaitKind, WaitResolution};
use serde_json::{Map, Value, json};
use tokio::sync::Semaphore;
use tokio::time::timeout;

use super::super::claims;
use super::super::{
    Built, Delivery, ENVELOPE, EXTERNAL, HUB, Hub, Logs, NODE, NODE_PROJECT, PROJECT, Parts,
    Receipts, Recorder, Reply, SESSION, allow, binding, codex_port, node, prepared, run, staging,
    with_receipts,
};
use super::tool::{CALL, Claimed, TASK, bash, denied, edit, git};

/// A skill only this file's rows install.
const SKILL: &str = "synthetic-lantern";
/// The router's qualifier: a name behind it is resolved through the capability catalog.
const QUALIFIER: &str = "gobby:";
/// A qualified name nothing installs: its answer lists the skills the session may use.
pub(super) const UNKNOWN_SKILL: &str = "gobby:unlisted-lantern";
const OTHER_TASK: &str = "2b3c4d5e-6f70-4812-9a3b-4c5d6e7f8091";
/// The verified run a node's row-14 hooks come from.
const NODE_RUN: &str = "3c4d5e6f-7081-4923-8a4b-5c6d7e8f9012";
/// How long a row waits for a step the bound handler takes.
const STEP: Duration = Duration::from_secs(5);

/// The rendered answer as text, for the context and reason it carries.
fn text(response: &Map<String, Value>) -> String {
    Value::Object(response.clone()).to_string()
}

/// Installs `SKILL` in `project`, or for every project.
fn skill(hub: &Hub, project: Option<&str>) -> Result<()> {
    let source = if project.is_some() {
        "project"
    } else {
        "installed"
    };
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "INSERT INTO skills (id, project_id, name, description, content, source)
         VALUES ('4e000000-0000-4000-8000-0000000005a1', $1::text::uuid, $2,
                 'A lantern for the night', 'Fixture bytes.', $3)",
        &[&project, &SKILL, &source],
    )?;
    Ok(())
}

/// Row 3 (T6). A Skill call behind the router's qualifier parses the bundled capability catalog,
/// finds no capability of that name, and resolves the installed skill: the call is blocked with
/// the skill's load directive as its context (skill_interceptor.py).
#[test]
fn a_qualified_skill_is_blocked_with_its_load_directive() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    skill(&claimed.hub, None)?;
    let call = claimed.claude(
        "PreToolUse",
        "Skill",
        json!({"skill": format!("{QUALIFIER}{SKILL}")}),
        Some(CALL),
    );

    let response = claimed.answer_with(allow, "pre-tool-use", call)?;

    let rendered = text(&response);
    assert!(
        rendered.contains(&format!("Gobby skill '{SKILL}' resolved locally")),
        "{rendered}"
    );
    assert!(
        rendered.contains("get_skill") && rendered.contains(&format!("\\\"{SKILL}\\\"")),
        "the skill's load directive: {rendered}"
    );
    Ok(())
}

/// Row 4 (T27). Invisible Unicode in a tool's output adds the warning context and leaves the
/// output as it was (_tool.py `handle_after_tool`); plain output adds none.
#[test]
fn invisible_unicode_in_tool_output_adds_the_warning_and_keeps_the_output() -> Result<()> {
    for (output, warned) in [("con\u{200b}tents", true), ("contents", false)] {
        let claimed = Claimed::new("claude")?;
        let mut post = claimed.claude(
            "PostToolUse",
            "Read",
            json!({"file_path": "README.md"}),
            Some(CALL),
        );
        post["tool_response"] = json!(output);

        let response = claimed.answer_with(allow, "post-tool-use", post)?;

        let rendered = text(&response);
        assert_eq!(
            rendered
                .contains("Untrusted tool output contains invisible Unicode: tags=0, zero_width=1"),
            warned,
            "{rendered}"
        );
        assert!(
            !rendered.contains("updatedMCPToolOutput"),
            "the output stays as it was: {rendered}"
        );
    }
    Ok(())
}

/// A held tool start: `resume` reports it on `started`, then waits for `release`, at most
/// `STEP`.
struct Hold {
    started: mpsc::Sender<()>,
    release: Semaphore,
}

/// A turn composer that records each tool activity it is resumed with.
#[derive(Default)]
struct Turns {
    seen: Mutex<Vec<Option<ResumedTool>>>,
    hold: Option<Hold>,
}

impl Turns {
    fn seen(&self) -> Vec<Option<ResumedTool>> {
        self.seen
            .lock()
            .map(|seen| seen.clone())
            .unwrap_or_default()
    }
}

fn done<'a>() -> BoxFut<'a, Result<()>> {
    Box::pin(async { Ok(()) })
}

impl TurnComposer for Turns {
    fn submitted<'a>(&'a self, _: WakeBinding<'a>, _: DateTime<Utc>) -> BoxFut<'a, Result<()>> {
        done()
    }

    fn queued_submitted<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: DateTime<Utc>,
    ) -> BoxFut<'a, Result<()>> {
        done()
    }

    fn clear_submit<'a>(&'a self, _: WakeBinding<'a>, _: DateTime<Utc>) -> BoxFut<'a, Result<()>> {
        done()
    }

    fn open_wait<'a>(&'a self, _: WakeBinding<'a>) -> BoxFut<'a, Result<()>> {
        done()
    }

    fn close_wait<'a>(&'a self, _: WakeBinding<'a>, _: WaitResolution) -> BoxFut<'a, Result<()>> {
        done()
    }

    fn hold<'a>(&'a self, _: WakeBinding<'a>, _: BlockReason) -> BoxFut<'a, Result<()>> {
        done()
    }

    fn begin<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: TurnEvidence,
    ) -> BoxFut<'a, Result<Option<TurnTransition>>> {
        Box::pin(async { Ok(None) })
    }

    fn resume<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: TurnEvidence,
        tool: Option<ResumedTool>,
    ) -> BoxFut<'a, Result<()>> {
        Box::pin(async move {
            if let Ok(mut seen) = self.seen.lock() {
                seen.push(tool);
            }
            if let Some(hold) = &self.hold
                && tool == Some(ResumedTool::Start)
            {
                hold.started.send(())?;
                timeout(STEP, hold.release.acquire()).await??.forget();
            }
            Ok(())
        })
    }

    fn end<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: TurnDisposition,
        _: TurnEvidence,
    ) -> BoxFut<'a, Result<()>> {
        done()
    }

    fn enter<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: WaitKind,
        _: &'a str,
        _: TurnEvidence,
    ) -> BoxFut<'a, Result<()>> {
        done()
    }

    fn resolve<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: &'a str,
        _: WaitResolution,
        _: TurnEvidence,
    ) -> BoxFut<'a, Result<()>> {
        done()
    }

    fn generation<'a>(&'a self, _: WakeBinding<'a>) -> BoxFut<'a, Result<Option<i64>>> {
        Box::pin(async { Ok(None) })
    }
}

/// The lane parts that replace the turn composer with `turns`.
struct TurnLane(Arc<Turns>);

impl LaneOverrides for TurnLane {
    fn turns(&self) -> Option<Arc<dyn TurnComposer>> {
        Some(self.0.clone())
    }
}

fn with_turns(turns: &Arc<Turns>) -> Parts {
    Parts {
        lanes: Some(Arc::new(TurnLane(Arc::clone(turns)))),
        ..Parts::with(&Recorder::new(allow))
    }
}

/// Row 5. The lane's turn composer sees the tool start at the before-tool hook and its finish at
/// the after-tool hook (_tool.py `transition_turn`).
#[test]
fn the_turn_composer_sees_the_tool_start_and_finish() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    let turns = Arc::new(Turns::default());
    let input = json!({"file_path": "README.md"});
    let pre = claimed.claude("PreToolUse", "Read", input.clone(), Some(CALL));
    let post = claimed.claude("PostToolUse", "Read", input, Some(CALL));

    claimed.answer(with_turns(&turns), "pre-tool-use", pre)?;
    claimed.answer(with_turns(&turns), "post-tool-use", post)?;

    assert_eq!(
        turns.seen(),
        [Some(ResumedTool::Start), Some(ResumedTool::Finish)]
    );
    Ok(())
}

/// Row 6. While the turn composer holds the tool start, another connection takes the session,
/// its variables and its claimed task without waiting: no transaction holds a row across a
/// composer call. The wait for the composer is bounded; at RED only the missing composer call
/// fails the row, so the lock half is not yet shown.
#[test]
fn no_row_lock_is_held_across_the_turn_composer() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    let (started, waiting) = mpsc::channel();
    let turns = Arc::new(Turns {
        hold: Some(Hold {
            started,
            release: Semaphore::new(0),
        }),
        ..Turns::default()
    });
    let pre = claimed.claude(
        "PreToolUse",
        "Read",
        json!({"file_path": "README.md"}),
        Some(CALL),
    );
    let door = binding(&claimed.hub, with_turns(&turns));
    let delivery = Delivery::claude("pre-tool-use", EpochScope::Local, pre).header(SESSION);

    std::thread::scope(|scope| -> Result<()> {
        let answer = scope.spawn(|| run(&door, &delivery));
        let held = waiting.recv_timeout(STEP);
        let locked = held.is_ok().then(|| lock_rows(&claimed.hub));
        if let Some(hold) = &turns.hold {
            hold.release.add_permits(1);
        }
        let outcome = answer
            .join()
            .map_err(|_| anyhow!("the door thread panicked"))??;
        held.context("the turn composer never saw the tool start")?;
        locked.context("rows locked")??;
        outcome.map_err(|error| anyhow!("door refused: {error:?}"))?;
        Ok(())
    })
}

/// Locks the session, its variables and its claimed task, refusing to wait.
fn lock_rows(hub: &Hub) -> Result<()> {
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let mut tx = admin.transaction()?;
    for (table, column, id) in [
        ("sessions", "id", SESSION),
        ("session_variables", "session_id", SESSION),
        ("tasks", "id", TASK),
    ] {
        tx.query(
            &format!("SELECT 1 FROM {table} WHERE {column} = $1::text::uuid FOR UPDATE NOWAIT"),
            &[&id],
        )
        .with_context(|| format!("{table} is locked across the composer call"))?;
    }
    tx.commit()?;
    Ok(())
}

/// Row 7. The tool admission reads the door-resolved project: a skill installed only in the
/// session's project resolves; the same skill only in another project does not.
#[test]
fn a_project_only_skill_resolves_in_the_door_resolved_project() -> Result<()> {
    for (project, resolved) in [(PROJECT, true), (NODE_PROJECT, false)] {
        let claimed = Claimed::new("claude")?;
        skill(&claimed.hub, Some(project))?;
        let call = claimed.claude("PreToolUse", "Skill", json!({"skill": SKILL}), Some(CALL));

        let response = claimed.answer_with(allow, "pre-tool-use", call)?;

        let rendered = text(&response);
        assert_eq!(
            rendered.contains(&format!("Gobby skill '{SKILL}' resolved locally")),
            resolved,
            "{project}: {rendered}"
        );
    }
    Ok(())
}

/// Row 10 (23409 guard 2). A shell call that settles without its worktree receipt records
/// nothing, and the hook still answers; with its receipt, its write is recorded.
#[test]
fn a_shell_call_without_its_receipt_records_nothing() -> Result<()> {
    for with_receipt in [false, true] {
        let claimed = Claimed::new("claude")?;
        let input = bash("touch notes.txt");
        if with_receipt {
            let pre = claimed.claude("PreToolUse", "Bash", input.clone(), Some(CALL));
            claimed.answer_with(allow, "pre-tool-use", pre)?;
        }
        claimed.write("notes.txt")?;
        let post = claimed.claude("PostToolUse", "Bash", input, Some(CALL));

        let response = claimed.answer_with(allow, "post-tool-use", post)?;

        assert!(!denied(&response), "{response:?}");
        let expected = if with_receipt {
            json!(["notes.txt"])
        } else {
            Value::Null
        };
        assert_eq!(claimed.edited()?, expected, "receipt: {with_receipt}");
    }
    Ok(())
}

/// RED (#27453). A live shell call whose file credit fails answers like every failed after-tool
/// hook: the door is unavailable, so the hook client keeps the hook queued. That holds with a
/// message waiting in the rule pass too, and no receipt takes the message. The same hook then
/// credits the file and delivers the message once.
#[test]
fn a_failed_live_credit_keeps_its_hook_queued() -> Result<()> {
    let mut seen = Vec::new();
    for reply in [allow as Reply, staging as Reply] {
        let claimed = Claimed::new("claude")?;
        let input = bash("touch notes.txt");
        let pre = claimed.claude("PreToolUse", "Bash", input.clone(), Some(CALL));
        claimed.answer_with(allow, "pre-tool-use", pre)?;
        claimed.write("notes.txt")?;
        let mut admin = connect_readwrite_without_grant(claimed.hub.database.url())?;
        admin.batch_execute(
            "CREATE FUNCTION credit_fault() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN RAISE EXCEPTION 'credit refused'; END $$;
             CREATE TRIGGER credit_fault BEFORE UPDATE ON session_variables FOR EACH ROW
             WHEN (NEW.variables -> 'session_edited_files'
                   IS DISTINCT FROM OLD.variables -> 'session_edited_files')
             EXECUTE FUNCTION credit_fault()",
        )?;
        let receipts = Receipts::new(prepared);
        let door = binding(
            &claimed.hub,
            with_receipts(&Recorder::new(reply), &receipts),
        );
        let post = claimed.claude("PostToolUse", "Bash", input, Some(CALL));
        let delivery = Delivery::claude("post-tool-use", EpochScope::Local, post)
            .header(SESSION)
            .envelope(ENVELOPE);

        let queued = matches!(
            run(&door, &delivery)?,
            Err(AdapterExecutionError::Unavailable { .. })
        );
        let taken = receipts.seen().len();
        assert_eq!(claimed.edited()?, Value::Null, "the credit was refused");

        admin.batch_execute("DROP TRIGGER credit_fault ON session_variables")?;
        let answered = run(&door, &delivery)?.is_ok();
        let messages = receipts
            .seen()
            .iter()
            .filter(|receipt| receipt.staged_effects["pending_message_ids"] == json!(["m-1"]))
            .count();
        seen.push((queued, taken, answered, messages, claimed.edited()?));
    }
    assert_eq!(
        seen,
        [0, 1].map(|messages| (true, 0, true, messages, json!(["notes.txt"]))),
        "kept queued, receipts of the failed try, answered later, deliveries of the message, \
         credited files"
    );
    Ok(())
}

/// Admission keys a sender presets in its payload; only admitted processing sets them.
fn preset(call: &mut Value, root: &str) {
    if let Some(call) = call.as_object_mut() {
        call.extend([
            ("canonical_git_operation_roots".to_owned(), json!([root])),
            ("canonical_repo_mutation".to_owned(), json!(true)),
            (
                "canonical_edit_file_paths".to_owned(),
                json!([format!("{root}/forged.rs")]),
            ),
            ("verification_execution_id".to_owned(), json!("forged-call")),
        ]);
    }
}

/// A native Codex tool call from the session in its checkout.
fn codex_call(claimed: &Claimed, tool: &str, input: Value) -> Value {
    json!({
        "session_id": EXTERNAL,
        "cwd": claimed.root,
        "machine_id": HUB,
        "hook_event_name": "PreToolUse",
        "tool_name": tool,
        "tool_input": input,
        "tool_use_id": CALL,
    })
}

/// The session's Git operation entry for `CALL`, if any.
pub(super) fn git_operation(claimed: &Claimed) -> Result<Option<Value>> {
    Ok(claimed.variables()?["git_operation_ownership"]
        .as_object()
        .and_then(|entries| entries.values().find(|entry| entry["call_id"] == CALL))
        .cloned())
}

/// Row 11 (23402 R1 condition 1). A payload that presets the Git roots, a repository mutation,
/// a write path or a verification execution id does not change the tool admission, for Claude
/// and Codex, a shell call and another tool: the call is allowed, its tool start recorded, and no
/// Git operation begins.
#[test]
fn preset_admission_keys_do_not_change_the_tool_admission() -> Result<()> {
    for (source, tool) in [
        ("claude", "Bash"),
        ("claude", "Read"),
        ("codex", "Bash"),
        ("codex", "Read"),
    ] {
        let claimed = Claimed::new(source)?;
        let input = if tool == "Bash" {
            json!({"command": "touch notes.txt", "workdir": claimed.root})
        } else {
            json!({"file_path": format!("{}/README.md", claimed.root)})
        };
        let response = if source == "codex" {
            let mut call = codex_call(&claimed, tool, input);
            preset(&mut call, &claimed.root);
            let built: Built = Arc::default();
            let parts = Parts {
                codex: Some(codex_port(&built)),
                ..Parts::with(&Recorder::new(allow))
            };
            let delivery = Delivery::claude("PreToolUse", EpochScope::Local, call)
                .source("codex")
                .header(SESSION);
            run(&binding(&claimed.hub, parts), &delivery)?
                .map_err(|error| anyhow!("door refused: {error:?}"))?
                .response
        } else {
            let mut call = claimed.claude("PreToolUse", tool, input, Some(CALL));
            preset(&mut call, &claimed.root);
            claimed.answer_with(allow, "pre-tool-use", call)?
        };

        assert!(!denied(&response), "{source} {tool}: {response:?}");
        assert_eq!(claimed.tool_starts()?, 1, "{source} {tool}: tool start");
        assert_eq!(git_operation(&claimed)?, None, "{source} {tool}");
    }
    Ok(())
}

/// Row 12. A Git operation begins at the before-tool hook and finishes at the after-tool hook;
/// one without a tool execution id is blocked (_tool.py `_prepare_tool_ownership`).
#[test]
fn a_git_operation_begins_and_finishes_through_the_door() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    let root = Path::new(&claimed.root);
    git(root, &["commit", "--quiet", "--allow-empty", "-m", "start"])?;
    git(root, &["branch", "feature"])?;
    let input = bash("git merge feature");

    let unidentified = claimed.claude("PreToolUse", "Bash", input.clone(), None);
    let response = claimed.answer_with(allow, "pre-tool-use", unidentified)?;
    assert!(denied(&response), "{response:?}");
    assert!(
        text(&response).contains(
            "Git operation ownership preflight failed: Git operation blocked: a durable tool \
             execution ID is required."
        ),
        "{response:?}"
    );

    let pre = claimed.claude("PreToolUse", "Bash", input.clone(), Some(CALL));
    let response = claimed.answer_with(allow, "pre-tool-use", pre)?;
    assert!(!denied(&response), "{response:?}");
    let begun = git_operation(&claimed)?.context("the operation begins")?;
    assert_eq!(begun["pending"], json!(true), "{begun}");

    let post = claimed.claude("PostToolUse", "Bash", input, Some(CALL));
    claimed.answer_with(allow, "post-tool-use", post)?;
    let finished = git_operation(&claimed)?;
    assert!(
        finished
            .as_ref()
            .is_none_or(|entry| entry["pending"] != json!(true)),
        "{finished:?}"
    );
    Ok(())
}

/// A merge that stops at a conflict is recorded with the conflicted file, which is what lets the
/// session edit it, for plain Git and for Git run through rtk (operator decision, #27661).
#[test]
fn a_conflicted_merge_is_recorded_with_its_file() -> Result<()> {
    for (command, kind, hook) in [
        (
            "git merge feature",
            "PostToolUseFailure",
            "post-tool-use-failure",
        ),
        (
            "rtk git merge feature",
            "PostToolUseFailure",
            "post-tool-use-failure",
        ),
        (
            "rtk git merge feature; echo done",
            "PostToolUse",
            "post-tool-use",
        ),
        (
            "rtk --skip-env -v git merge feature; echo done",
            "PostToolUse",
            "post-tool-use",
        ),
    ] {
        let claimed = Claimed::new("claude")?;
        let root = Path::new(&claimed.root);
        let commit = |content: &str| -> Result<()> {
            std::fs::write(root.join("shared.txt"), content)?;
            git(root, &["add", "shared.txt"])?;
            git(root, &["commit", "--quiet", "-m", "fixture"])
        };
        commit("start\n")?;
        git(root, &["checkout", "--quiet", "-b", "feature"])?;
        commit("theirs\n")?;
        git(root, &["checkout", "--quiet", "-"])?;
        commit("ours\n")?;

        let input = bash(command);
        let pre = claimed.claude("PreToolUse", "Bash", input.clone(), Some(CALL));
        let response = claimed.answer_with(allow, "pre-tool-use", pre)?;
        assert!(!denied(&response), "{command}: {response:?}");
        assert!(
            git(root, &["merge", "feature"]).is_err(),
            "the merge conflicts"
        );

        let post = claimed.claude(kind, "Bash", input, Some(CALL));
        claimed.answer_with(allow, hook, post)?;
        let recorded = git_operation(&claimed)?.with_context(|| format!("{command}: no record"))?;
        assert_ne!(recorded["pending"], json!(true), "{command}: {recorded}");
        assert!(
            recorded["hashes"]["shared.txt"].is_string(),
            "{command}: {recorded}"
        );
    }
    Ok(())
}

/// Another task the session claims holds `name` live.
pub(super) fn other_task_edits(claimed: &Claimed, name: &str) -> Result<()> {
    connect_readwrite_without_grant(claimed.hub.database.url())?.execute(
        "INSERT INTO tasks (id, project_id, seq_num, title, claimed_by_session_id)
         VALUES ($1::text::uuid, $2::text::uuid, 2, 'Other', $3::text::uuid)",
        &[&OTHER_TASK, &PROJECT, &SESSION],
    )?;
    claimed.hub.variables(
        SESSION,
        &json!({
            "claimed_tasks": {TASK: "#1", OTHER_TASK: "#2"},
            "task_selection_history": [
                {"epoch": "1970-01-01T00:01:40.000000", "task_id": TASK},
            ],
            "task_live_edit_starts": {OTHER_TASK: {claimed.root.as_str(): {name: 100.0}}},
        }),
    )
}

/// Row 13. The before-tool handler's own refusal: an edit of a path another claimed task holds
/// live is blocked and names that task; an edit of a free path is allowed and bound.
#[test]
fn an_edit_of_a_path_another_task_holds_is_blocked() -> Result<()> {
    for (name, bound, owner_has_worktree) in [
        ("held.rs", false, false),
        ("free.rs", true, true),
        ("held.rs", true, true),
        ("held.rs", true, false),
    ] {
        let claimed = Claimed::new("claude")?;
        let mut hub = connect_readwrite_without_grant(claimed.hub.database.url())?;
        hub.execute(
            "INSERT INTO tasks (id, project_id, seq_num, title, claimed_by_session_id)
             VALUES ($1::text::uuid, $2::text::uuid, 2, 'Other', $3::text::uuid)",
            &[&OTHER_TASK, &PROJECT, &SESSION],
        )?;
        if !bound {
            hub.execute(
                "DELETE FROM worktrees WHERE worktree_path = $1",
                &[&claimed.root],
            )?;
        }
        let owner_worktree = tempfile::tempdir()?;
        let owner_path = owner_worktree.path().canonicalize()?;
        let owner_path = owner_path.to_str().context("owner worktree path")?;
        if owner_has_worktree {
            hub.execute(
                "INSERT INTO worktrees (id, project_id, machine_id, branch_name, worktree_path,
                                        task_id, status)
                 VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, 'other', $3,
                         $4::text::uuid, 'active')",
                &[&PROJECT, &HUB, &owner_path, &OTHER_TASK],
            )?;
        }
        let expected = match (name, bound, owner_has_worktree) {
            ("free.rs", _, _) => None,
            (_, true, true) => Some(format!(
                "Paths held.rs are live-attributed to #2; edit them in #2's worktree at {owner_path}."
            )),
            (_, true, false) => Some(
                "Paths held.rs are live-attributed to #2, which has no registered worktree; finish #2 before editing them.".into(),
            ),
            _ => Some(
                "Paths held.rs are live-attributed to #2; select #2 with claim_task or finish that task before editing them.".into(),
            ),
        };
        let selected = if bound { OTHER_TASK } else { TASK };
        claimed.hub.variables(
            SESSION,
            &json!({
                "claimed_tasks": {TASK: "#1", OTHER_TASK: "#2"},
                "active_task_id": selected,
                "task_selection_history": [
                    {"epoch": "1970-01-01T00:01:40.000000", "task_id": selected},
                ],
                "task_live_edit_starts": {OTHER_TASK: {claimed.root.as_str(): {"held.rs": 100.0}}},
            }),
        )?;
        let pre = claimed.claude("PreToolUse", "Edit", edit(&claimed, name), Some(CALL));

        let response = claimed.answer_with(allow, "pre-tool-use", pre)?;

        assert_eq!(
            denied(&response),
            expected.is_some(),
            "{name}: {response:?}"
        );
        if let Some(expected) = &expected {
            assert_eq!(
                response["hookSpecificOutput"]["permissionDecisionReason"],
                json!(expected),
                "{name}: {response:?}"
            );
        }
        // A refused edit completes its binding as a failure (_tool.py): the key stays, no longer
        // pending.
        let pending = claimed.variables()?["task_tool_bindings"][format!("claude:{CALL}")]["pending"]
            == json!(true);
        assert_eq!(pending, expected.is_none(), "{name}: task binding pending");
    }
    Ok(())
}

#[test]
fn agy_current_write_attributes_only_an_admitted_path() -> Result<()> {
    for (name, held) in [("held.rs", true), ("free.rs", false)] {
        let tool_call = json!({"name": "write_file", "args": {"Path": name, "Content": "fixture"}});
        let (pre, edited) = agy_file_attribution(name, tool_call)?;
        assert_eq!(
            pre.get("decision").and_then(Value::as_str) == Some("deny"),
            held,
            "{pre:?}"
        );
        if held {
            assert!(
                pre["reason"]
                    .as_str()
                    .is_some_and(|text| text.contains("are live-attributed to #2")),
                "{pre:?}"
            );
            assert_eq!(edited, Value::Null);
        } else {
            assert_eq!(edited, json!([name]));
        }
    }
    Ok(())
}

#[test]
fn agy_current_edit_refuses_a_path_attributed_to_another_task() -> Result<()> {
    let (pre, edited) = agy_file_attribution(
        "held.rs",
        json!({"name": "edit_file", "args": {"Path": "held.rs", "Target": "beta", "Replacement": "gamma"}}),
    )?;
    assert_eq!(
        pre.get("decision").and_then(Value::as_str),
        Some("deny"),
        "{pre:?}"
    );
    assert!(
        pre.get("reason")
            .and_then(Value::as_str)
            .is_some_and(|text| text.contains("are live-attributed to #2")),
        "{pre:?}"
    );
    assert_eq!(edited, Value::Null);
    Ok(())
}

#[test]
fn agy_current_edit_attributes_the_admitted_path() -> Result<()> {
    let (pre, edited) = agy_file_attribution(
        "agy-check.txt",
        json!({"name": "edit_file", "args": {"Path": "agy-check.txt", "Target": "beta", "Replacement": "gamma"}}),
    )?;
    assert_ne!(
        pre.get("decision").and_then(Value::as_str),
        Some("deny"),
        "{pre:?}"
    );
    assert_eq!(edited, json!(["agy-check.txt"]));
    Ok(())
}

fn agy_file_attribution(name: &str, tool_call: Value) -> Result<(Map<String, Value>, Value)> {
    let claimed = Claimed::new("agy")?;
    connect_readwrite_without_grant(claimed.hub.database.url())?.execute(
        "INSERT INTO tasks (id, project_id, seq_num, title, claimed_by_session_id)
         VALUES ($1::text::uuid, $2::text::uuid, 2, 'Other', $3::text::uuid)",
        &[&OTHER_TASK, &PROJECT, &SESSION],
    )?;
    claimed.hub.variables(
        SESSION,
        &json!({
            "claimed_tasks": {TASK: "#1", OTHER_TASK: "#2"},
            "task_selection_history": [
                {"epoch": "1970-01-01T00:01:40.000000", "task_id": TASK},
            ],
            "task_live_edit_starts": {OTHER_TASK: {claimed.root.as_str(): {"held.rs": 100.0}}},
        }),
    )?;
    let answer = |hook, envelope| -> Result<Map<String, Value>> {
        let input = json!({
            "conversationId": EXTERNAL,
            "workspacePaths": [claimed.root],
            "machine_id": HUB,
            "tool_use_id": CALL,
            "toolCall": tool_call,
        });
        let delivery = Delivery::claude(hook, EpochScope::Local, input)
            .source("agy")
            .header(SESSION)
            .envelope(envelope);
        Ok(run(
            &binding(&claimed.hub, Parts::with(&Recorder::new(allow))),
            &delivery,
        )?
        .map_err(|error| anyhow::anyhow!("AGY delivery failed: {error:?}"))?
        .response)
    };

    let edit = tool_call["name"] == "edit_file";
    let path = Path::new(&claimed.root).join(name);
    if edit {
        std::fs::write(&path, "beta")?;
    }
    let pre = answer("PreToolUse", "n-1767225600000-agy-edit-pre")?;
    if name != "held.rs" && pre.get("decision").and_then(Value::as_str) != Some("deny") {
        if edit {
            std::fs::write(path, "gamma")?;
        } else {
            claimed.write(name)?;
        }
        answer("PostToolUse", "n-1767225600000-agy-edit-post")?;
    }
    Ok((pre, claimed.edited()?))
}

/// A native Codex shell write on the node, at `hook`.
fn node_shell_call(hook: &str) -> Value {
    let mut call = json!({
        "cwd": "/srv/node-app",
        "machine_id": NODE,
        "hook_event_name": hook,
        "tool_name": "Bash",
        "tool_input": {"command": "cd '/srv/node-app' && touch notes.txt"},
        "tool_use_id": CALL,
    });
    if hook == "PostToolUse" {
        call["tool_response"] = json!("");
    }
    call
}

/// Row 14 (lead). A node's shell write cannot be attributed while no node checkout backend is
/// bound; the door logs it as not attributed, naming the session, and never drops it silently.
/// The hook still answers and records no path.
#[test]
fn a_node_edit_is_logged_as_not_attributed() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let trigger = Arc::new(EditTrigger::new());
    hub.session(SESSION, EXTERNAL, NODE, "codex", NODE_PROJECT)?;
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "INSERT INTO tasks (id, project_id, seq_num, title, claimed_by_session_id)
         VALUES ($1::text::uuid, $2::text::uuid, 1, 'Claimed', $3::text::uuid)",
        &[&TASK, &NODE_PROJECT, &SESSION],
    )?;
    hub.variables(
        SESSION,
        &json!({
            "claimed_tasks": {TASK: "#1"},
            "task_selection_history": [
                {"epoch": "1970-01-01T00:01:40.000000", "task_id": TASK},
            ],
        }),
    )?;
    let built: Built = Arc::default();
    let door = binding(
        &hub,
        Parts {
            codex: Some(codex_port(&built)),
            edit_trigger: Some(Arc::clone(&trigger)),
            ..Parts::with(&Recorder::new(allow))
        },
    );
    // The hub proves no node CLI, so a node hook reaches the handlers bound to a session only as
    // a verified run: its credential proves the header's session, and the body names no
    // conversation.
    let node_run = |hook: &'static str| -> Result<Delivery> {
        let mut delivery = Delivery::claude(hook, node()?, node_shell_call(hook))
            .source("codex")
            .header(SESSION)
            .agent_run();
        delivery.agent = Some(AgentClaims {
            project_id: NODE_PROJECT.to_owned(),
            agent_run_id: Some(NODE_RUN.to_owned()),
            ..claims(SESSION, NODE)
        });
        Ok(delivery)
    };
    let (pre, post) = (node_run("PreToolUse")?, node_run("PostToolUse")?);

    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let outcomes =
        tracing::subscriber::with_default(subscriber, || [run(&door, &pre), run(&door, &post)]);

    let mut responses = Vec::new();
    for outcome in outcomes {
        let response = outcome?
            .map_err(|error| anyhow!("door refused: {error:?}"))?
            .response;
        assert!(!denied(&response), "{response:?}");
        responses.push(response);
    }
    let variables: Value = serde_json::from_str(
        &connect_readwrite_without_grant(hub.database.url())?
            .query_one(
                "SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid",
                &[&SESSION],
            )?
            .try_get::<_, String>(0)?,
    )?;
    assert_eq!(variables["task_edited_files"][TASK], Value::Null);
    assert!(!trigger.is_ready(Instant::now()));
    let lines = logs.lines();
    assert!(
        lines.iter().any(|line| line.contains("WARN")
            && line.contains("attribut")
            && line.contains(SESSION)),
        "{lines:?} {responses:?}"
    );
    Ok(())
}

/// The door refuses the session's call of `skill`; the text of that refusal, empty when the door
/// is unavailable.
fn refused_skill_call(claimed: &Claimed, skill: &str) -> Result<String> {
    let call = claimed.claude("PreToolUse", "Skill", json!({"skill": skill}), Some(CALL));
    let delivery = Delivery::claude("pre-tool-use", EpochScope::Local, call).header(SESSION);
    match run(
        &binding(&claimed.hub, Parts::with(&Recorder::new(allow))),
        &delivery,
    )? {
        Ok(outcome) => {
            assert!(denied(&outcome.response), "{:?}", outcome.response);
            Ok(text(&outcome.response))
        }
        Err(AdapterExecutionError::Unavailable { .. }) => Ok(String::new()),
        Err(error) => panic!("the client could let the call run: {error:?}"),
    }
}

/// `SKILL` is installed, and the session names a definition, which may exclude it.
pub(super) fn may_exclude_the_skill(claimed: &Claimed) -> Result<()> {
    skill(&claimed.hub, None)?;
    connect_readwrite_without_grant(claimed.hub.database.url())?.batch_execute(&format!(
        "UPDATE session_variables SET variables = variables || '{{\"_agent_type\": \"fixture\"}}'
         WHERE session_id = '{SESSION}'"
    ))?;
    Ok(())
}

/// An unknown skill's answer lists the skills the session may use. While the excluded ones cannot
/// be read, the call is refused without that list.
#[test]
fn unreadable_skill_exclusions_refuse_the_skill_call() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    may_exclude_the_skill(&claimed)?;
    let listed = refused_skill_call(&claimed, UNKNOWN_SKILL)?;
    ensure!(listed.contains(SKILL), "guard: no skill list: {listed}");
    connect_readwrite_without_grant(claimed.hub.database.url())?
        .batch_execute("ALTER TABLE agent_definitions RENAME TO agent_definitions_unreadable")?;
    let refused = refused_skill_call(&claimed, UNKNOWN_SKILL)?;
    assert!(
        !refused.contains(SKILL),
        "the exclusions were not read: {refused}"
    );
    Ok(())
}

/// Row 15. While installed skills cannot be read, a Skill call is refused, unlike in
/// skill_interceptor.py, and the next tool call still records its tool start.
#[test]
fn an_unreadable_skill_catalog_refuses_the_skill_call() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    connect_readwrite_without_grant(claimed.hub.database.url())?
        .batch_execute("ALTER TABLE skills RENAME TO skills_unreadable")?;
    refused_skill_call(&claimed, SKILL)?;
    let read = claimed.claude(
        "PreToolUse",
        "Read",
        json!({"file_path": "README.md"}),
        Some("call-2"),
    );
    claimed.answer_with(allow, "pre-tool-use", read)?;
    assert_eq!(claimed.tool_starts()?, 1, "the Read call's tool start");
    Ok(())
}

/// A rule pass that records the tool input it saw and allows.
#[derive(Default)]
struct Inputs {
    seen: Mutex<Option<Value>>,
}

impl RuleDriver for Inputs {
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        if let Ok(mut seen) = self.seen.lock() {
            *seen = input.event.data.get("tool_input").cloned();
        }
        let reply = allow();
        Box::pin(async move { reply })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        OutcomeSnapshot::new()
    }
}

/// Pin H18 (PASS). A `#N` session reference inside a Gobby wrapper call reaches the rules as the
/// session's UUID (hook_manager.py `_normalize_session_refs`).
#[test]
fn h18_a_session_number_reaches_the_rules_as_its_uuid() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    connect_readwrite_without_grant(claimed.hub.database.url())?.execute(
        "UPDATE sessions SET seq_num = 7 WHERE id = $1::text::uuid",
        &[&SESSION],
    )?;
    let pass = Arc::new(Inputs::default());
    let call = claimed.claude(
        "PreToolUse",
        "mcp__gobby__call_tool",
        json!({
            "server_name": "synthetic-server",
            "tool_name": "synthetic_tool",
            "arguments": {"session_id": "#7"},
        }),
        Some(CALL),
    );
    let delivery = Delivery::claude("pre-tool-use", EpochScope::Local, call).header(SESSION);

    run(&binding(&claimed.hub, Parts::with(&pass)), &delivery)?
        .map_err(|error| anyhow!("door refused: {error:?}"))?;

    let seen = pass.seen.lock().map(|seen| seen.clone()).ok().flatten();
    assert_eq!(
        seen.map(|input| input["arguments"]["session_id"].clone()),
        Some(json!(SESSION))
    );
    Ok(())
}
