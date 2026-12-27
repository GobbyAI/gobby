//! Rows for the tool lane: the door's before-tool and after-tool handlers, through the production
//! door. Each row's control needs the handlers bound, so every row fails while they answer as
//! `UnboundHandlers`.
//!
//! A tool call leaves three records: its tool start (a `loop_progress` row, `record_tool_start`
//! in _tool.py), its task binding, which an edit's attribution hangs on (`task_tool_bindings`),
//! and its shell receipt (`worktree_shell_calls`). A settled edit lands in `task_edited_files`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, ensure};
use gobby_codeindex::jobs::trigger::{Batch, EditTrigger};
use gobby_core::git_child::{GitExit, run_git};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::process_identity::process_birth_identity;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_execution::lanes::{HookBroadcast, LaneOverrides, WebhookPorts};
use gobby_ingress::adapter_execution::AdapterExecution;
use gobby_ingress::pipeline::DispatchError;
use gobby_ingress::pipeline::ordering::Webhooks;
use gobby_ingress::sessions::lookup::BoundSession;
use gobby_sessions::model::SessionRow;
use gobby_workflows::engine::driver::{DriverError, DriverOutcome};
use gobby_workflows::engine::receipt_effects::StagedEffects;
use gobby_workflows::event::{HookDecision, HookEvent, HookResponse};
use serde_json::{Map, Value, json};

use super::super::{
    Built, Delivery, ENVELOPE, EXTERNAL, HUB, Hub, PROJECT, Parts, Receipts, Recorder, SESSION,
    allow, binding, codex_port, deny, prepared, run, staged, staging, with_receipts,
};

pub(super) const TASK: &str = "9a8b7c6d-5e4f-4a3b-8c2d-1e0f9a8b7c6d";
pub(super) const CALL: &str = "call-1";
const TERMINAL: &str = "4d5e6f70-8192-4a3b-9c4d-5e6f70819203";
const WEBHOOK_REASON: &str = "a webhook said no";

pub(super) type Reply = fn() -> Result<DriverOutcome, DriverError>;
pub(super) type WebhookReply = fn() -> Result<Option<HookResponse>, DispatchError>;

/// Runs Git in `repo`.
pub(super) fn git(repo: &Path, args: &[&str]) -> Result<()> {
    let args: Vec<OsString> = [
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "-c",
        "commit.gpgsign=false",
    ]
    .iter()
    .chain(args)
    .map(OsString::from)
    .collect();
    let output = run_git(repo, &args, None, Duration::from_secs(10))
        .map_err(|error| anyhow!("fixture Git: {error:?}"))?;
    ensure!(output.status == GitExit::Code(0), "fixture Git {args:?}");
    Ok(())
}

/// A hub whose project folder is a Git checkout registered on the hub as `TASK`'s active
/// worktree, and a `source` session that has claimed and selected `TASK` there. A shell receipt
/// begins only in a task's worktree or clone (`checkout_tasks`, checkout_task_attribution.py).
pub(super) struct Claimed {
    pub(super) hub: Hub,
    pub(super) root: String,
}

impl Claimed {
    pub(super) fn new(source: &str) -> Result<Self> {
        let hub = Hub::new(Some(HUB))?;
        hub.session(SESSION, EXTERNAL, HUB, source, PROJECT)?;
        let project = Path::new(&hub.project_dir);
        git(project, &["init", "--quiet", "--initial-branch=main"])?;
        let root = project.canonicalize()?.to_string_lossy().into_owned();
        let mut admin = connect_readwrite_without_grant(hub.database.url())?;
        admin.execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path)
             VALUES ($1::text::uuid, $2::text::uuid, $3)",
            &[&HUB, &PROJECT, &root],
        )?;
        admin.execute(
            "INSERT INTO tasks (id, project_id, seq_num, title, claimed_by_session_id)
             VALUES ($1::text::uuid, $2::text::uuid, 1, 'Claimed', $3::text::uuid)",
            &[&TASK, &PROJECT, &SESSION],
        )?;
        admin.execute(
            "INSERT INTO worktrees (id, project_id, machine_id, branch_name, worktree_path,
                                    task_id, status)
             VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, 'main', $3,
                     $4::text::uuid, 'active')",
            &[&PROJECT, &HUB, &root, &TASK],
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
        Ok(Self { hub, root })
    }

    /// A Claude tool hook from the session, in the checkout. A hook after the tool carries a
    /// successful response.
    pub(super) fn claude(&self, hook: &str, tool: &str, input: Value, call: Option<&str>) -> Value {
        let mut body = Map::from_iter([
            ("session_id".to_owned(), json!(EXTERNAL)),
            ("cwd".to_owned(), json!(self.root)),
            ("machine_id".to_owned(), json!(HUB)),
            ("hook_event_name".to_owned(), json!(hook)),
            ("tool_name".to_owned(), json!(tool)),
            ("tool_input".to_owned(), input),
        ]);
        if let Some(call) = call {
            body.insert("tool_use_id".to_owned(), json!(call));
        }
        if hook != "PreToolUse" {
            body.insert("tool_response".to_owned(), json!({"success": true}));
        }
        Value::Object(body)
    }

    pub(super) fn write(&self, name: &str) -> Result<()> {
        std::fs::write(Path::new(&self.root).join(name), "written by the tool")?;
        Ok(())
    }

    pub(super) fn variables(&self) -> Result<Value> {
        let row = connect_readwrite_without_grant(self.hub.database.url())?.query_one(
            "SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid",
            &[&SESSION],
        )?;
        Ok(serde_json::from_str(&row.try_get::<_, String>(0)?)?)
    }

    pub(super) fn tool_starts(&self) -> Result<i64> {
        Ok(connect_readwrite_without_grant(self.hub.database.url())?
            .query_one(
                "SELECT COUNT(*) FROM loop_progress WHERE session_id = $1::text::uuid",
                &[&SESSION],
            )?
            .try_get(0)?)
    }

    /// The three records of a before-tool call `call` from `source`.
    pub(super) fn effects(&self, source: &str, call: &str) -> Result<Effects> {
        let variables = self.variables()?;
        Ok(Effects {
            tool_start: self.tool_starts()? > 0,
            binding: !variables["task_tool_bindings"][format!("{source}:{call}")].is_null(),
            receipt: !variables["worktree_shell_calls"][call].is_null(),
        })
    }

    pub(super) fn edited(&self) -> Result<Value> {
        Ok(self.variables()?["task_edited_files"][TASK].clone())
    }

    /// The door's answer to one Claude hook of `hook_type` over the session, with `parts`.
    pub(super) fn answer(
        &self,
        parts: Parts,
        hook_type: &'static str,
        input: Value,
    ) -> Result<Map<String, Value>> {
        let delivery = Delivery::claude(hook_type, EpochScope::Local, input).header(SESSION);
        Ok(run(&binding(&self.hub, parts), &delivery)?
            .map_err(|error| anyhow!("door refused: {error:?}"))?
            .response)
    }

    /// [`Self::answer`] with a rule pass that answers `reply`.
    pub(super) fn answer_with(
        &self,
        reply: Reply,
        hook_type: &'static str,
        input: Value,
    ) -> Result<Map<String, Value>> {
        self.answer(Parts::with(&Recorder::new(reply)), hook_type, input)
    }
}

#[derive(Debug, PartialEq)]
pub(super) struct Effects {
    tool_start: bool,
    binding: bool,
    receipt: bool,
}

const NONE: Effects = Effects {
    tool_start: false,
    binding: false,
    receipt: false,
};

const ALL: Effects = Effects {
    tool_start: true,
    binding: true,
    receipt: true,
};

pub(super) fn denied(response: &Map<String, Value>) -> bool {
    response
        .get("hookSpecificOutput")
        .and_then(|output| output.get("permissionDecision"))
        .and_then(Value::as_str)
        == Some("deny")
}

pub(super) fn bash(command: &str) -> Value {
    json!({"command": command})
}

pub(super) fn edit(claimed: &Claimed, name: &str) -> Value {
    json!({
        "file_path": format!("{}/{name}", claimed.root),
        "old_string": "",
        "new_string": "written by the tool",
    })
}

/// Row 1. An allowed edit's after-tool records its path under the claimed task (_tool.py
/// `handle_after_tool`, edit_attribution.py).
#[test]
fn an_allowed_edit_is_recorded_under_the_claimed_task() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    let input = edit(&claimed, "notes.rs");
    let pre = claimed.claude("PreToolUse", "Edit", input.clone(), Some(CALL));
    let post = claimed.claude("PostToolUse", "Edit", input, Some(CALL));

    claimed.answer_with(allow, "pre-tool-use", pre)?;
    claimed.write("notes.rs")?;
    claimed.answer_with(allow, "post-tool-use", post)?;

    assert_eq!(claimed.edited()?, json!(["notes.rs"]));
    Ok(())
}

fn take_index_batches(trigger: &EditTrigger) -> Vec<Batch> {
    let mut batches = Vec::new();
    trigger.tick_at(Instant::now(), true, |batch| batches.push(batch));
    batches
}

#[test]
fn a_local_edit_notifies_the_index_worker_only_on_first_delivery() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    let trigger = Arc::new(EditTrigger::new());
    let input = edit(&claimed, "notes.rs");
    let pre = claimed.claude("PreToolUse", "Edit", input.clone(), Some(CALL));
    let post = claimed.claude("PostToolUse", "Edit", input, Some(CALL));
    let post = Delivery::claude("post-tool-use", EpochScope::Local, post)
        .header(SESSION)
        .envelope(ENVELOPE);

    claimed.answer_with(allow, "pre-tool-use", pre)?;
    claimed.write("notes.rs")?;
    let door = binding(
        &claimed.hub,
        Parts {
            edit_trigger: Some(Arc::clone(&trigger)),
            ..Parts::with(&Recorder::new(allow))
        },
    );
    let outcome = run(&door, &post)?.map_err(|error| anyhow!("door refused: {error:?}"))?;
    assert!(!denied(&outcome.response));
    assert_eq!(claimed.edited()?, json!(["notes.rs"]));
    let batches = take_index_batches(&trigger);
    assert_eq!(
        batches,
        [Batch {
            root: PathBuf::from(&claimed.root),
            files: vec![PathBuf::from("notes.rs")],
        }],
        "the worker queue must receive the admitted edit"
    );
    for batch in batches {
        trigger.finish_at(Instant::now(), batch, Ok(Vec::new()));
    }

    let mut duplicate = post.admitted();
    duplicate.replayed = true;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let outcome = runtime
        .block_on(door.execute(duplicate))
        .map_err(|error| anyhow!("duplicate door delivery refused: {error:?}"))?;
    drop(runtime);
    assert!(!denied(&outcome.response));
    assert!(take_index_batches(&trigger).is_empty());
    Ok(())
}

#[test]
fn a_failed_local_edit_leaves_the_index_worker_queue_empty() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    let trigger = Arc::new(EditTrigger::new());
    let input = edit(&claimed, "notes.rs");
    let pre = claimed.claude("PreToolUse", "Edit", input.clone(), Some(CALL));
    let failed = claimed.claude("PostToolUseFailure", "Edit", input, Some(CALL));
    claimed.answer_with(allow, "pre-tool-use", pre)?;
    claimed.write("notes.rs")?;
    let response = claimed.answer(
        Parts {
            edit_trigger: Some(Arc::clone(&trigger)),
            ..Parts::with(&Recorder::new(allow))
        },
        "post-tool-use-failure",
        failed,
    )?;
    assert!(!denied(&response));
    assert_eq!(claimed.edited()?, Value::Null);
    assert!(take_index_batches(&trigger).is_empty());
    Ok(())
}

#[test]
fn a_rolled_back_local_edit_leaves_the_index_worker_queue_empty() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    let trigger = Arc::new(EditTrigger::new());
    let input = edit(&claimed, "notes.rs");
    let pre = claimed.claude("PreToolUse", "Edit", input.clone(), Some(CALL));
    let post = claimed.claude("PostToolUse", "Edit", input, Some(CALL));
    claimed.answer_with(allow, "pre-tool-use", pre)?;
    claimed.write("notes.rs")?;
    // Fail at commit, after the edit ledger has accepted the update.
    connect_readwrite_without_grant(claimed.hub.database.url())?.batch_execute(
        "CREATE FUNCTION refuse_edit() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'fixture refused edit commit'; END $$;
         CREATE CONSTRAINT TRIGGER refuse_edit AFTER UPDATE ON session_variables
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
         WHEN (NEW.variables->'task_edited_files' IS NOT NULL)
         EXECUTE FUNCTION refuse_edit();",
    )?;
    let door = binding(
        &claimed.hub,
        Parts {
            edit_trigger: Some(Arc::clone(&trigger)),
            ..Parts::with(&Recorder::new(allow))
        },
    );
    let post = Delivery::claude("post-tool-use", EpochScope::Local, post).header(SESSION);
    let _ = run(&door, &post)?;
    assert_eq!(claimed.edited()?, Value::Null);
    assert!(take_index_batches(&trigger).is_empty());
    Ok(())
}

#[test]
fn local_edit_response_does_not_wait_for_an_in_flight_index_batch() -> Result<()> {
    let mut absent = None;
    for busy in [false, true] {
        let claimed = Claimed::new("claude")?;
        let trigger = Arc::new(EditTrigger::new());
        let in_flight = if busy {
            claimed.write("other.rs")?;
            trigger.notify_file_changed(Path::new(&claimed.root), Path::new("other.rs"));
            let mut batches = take_index_batches(&trigger);
            assert_eq!(batches.len(), 1);
            batches.pop()
        } else {
            None
        };
        let input = edit(&claimed, "notes.rs");
        let pre = claimed.claude("PreToolUse", "Edit", input.clone(), Some(CALL));
        let post = claimed.claude("PostToolUse", "Edit", input, Some(CALL));
        claimed.answer_with(allow, "pre-tool-use", pre)?;
        claimed.write("notes.rs")?;
        let door = binding(
            &claimed.hub,
            Parts {
                // Supplying an override makes the fixture hand the door prebuilt lanes.
                lanes: Some(Arc::new(Blocking(no_webhook_answer))),
                edit_trigger: busy.then(|| Arc::clone(&trigger)),
                ..Parts::with(&Recorder::new(allow))
            },
        );
        let post = Delivery::claude("post-tool-use", EpochScope::Local, post).header(SESSION);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let outcome = runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), door.execute(post.admitted())).await
        })?;
        let response = outcome
            .map_err(|error| anyhow!("door refused: {error:?}"))?
            .response;
        assert_eq!(claimed.edited()?, json!(["notes.rs"]));
        drop(runtime);
        if let Some(batch) = in_flight {
            assert_eq!(absent.as_ref(), Some(&response));
            trigger.finish_at(Instant::now(), batch, Ok(Vec::new()));
            assert_eq!(
                take_index_batches(&trigger),
                [Batch {
                    root: PathBuf::from(&claimed.root),
                    files: vec![PathBuf::from("notes.rs")],
                }],
                "the edit must remain queued behind the in-flight batch"
            );
        } else {
            assert!(!denied(&response));
            absent = Some(response);
        }
    }
    Ok(())
}

/// Row 2. A shell call's writes are attributed to the claimed task through its receipt.
#[test]
fn a_shell_write_is_attributed_to_the_claimed_task() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    let input = bash("touch notes.txt");
    let pre = claimed.claude("PreToolUse", "Bash", input.clone(), Some(CALL));
    let post = claimed.claude("PostToolUse", "Bash", input, Some(CALL));

    claimed.answer_with(allow, "pre-tool-use", pre)?;
    assert_eq!(
        claimed.effects("claude", CALL)?,
        ALL,
        "the call begins its receipt"
    );
    claimed.write("notes.txt")?;
    claimed.answer_with(allow, "post-tool-use", post)?;

    assert_eq!(claimed.edited()?, json!(["notes.txt"]));
    assert_eq!(
        claimed.variables()?["session_edited_files"],
        json!(["notes.txt"])
    );
    Ok(())
}

/// Row 8. A rule's refusal of an edit records nothing; the same edit, allowed, records its start
/// and, once it settles, its path.
#[test]
fn a_rule_refused_edit_records_nothing() -> Result<()> {
    for (reply, refused) in [(deny as Reply, true), (allow as Reply, false)] {
        let claimed = Claimed::new("claude")?;
        let input = edit(&claimed, "notes.rs");
        let pre = claimed.claude("PreToolUse", "Edit", input.clone(), Some(CALL));

        let response = claimed.answer_with(reply, "pre-tool-use", pre)?;

        assert_eq!(denied(&response), refused, "{response:?}");
        let Effects {
            tool_start,
            binding,
            ..
        } = claimed.effects("claude", CALL)?;
        assert_eq!(
            (tool_start, binding),
            (!refused, !refused),
            "refused: {refused}"
        );
        if !refused {
            claimed.write("notes.rs")?;
            let post = claimed.claude("PostToolUse", "Edit", input, Some(CALL));
            claimed.answer_with(allow, "post-tool-use", post)?;
        }
        let expected = if refused {
            Value::Null
        } else {
            json!(["notes.rs"])
        };
        assert_eq!(claimed.edited()?, expected, "refused: {refused}");
    }
    Ok(())
}

/// Row 9 (23409 guard 1). A failed edit records no path; the same edit, successful, does.
#[test]
fn a_failed_edit_records_nothing() -> Result<()> {
    for (hook, hook_type, expected) in [
        ("PostToolUseFailure", "post-tool-use-failure", Value::Null),
        ("PostToolUse", "post-tool-use", json!(["notes.rs"])),
    ] {
        let claimed = Claimed::new("claude")?;
        let input = edit(&claimed, "notes.rs");
        let pre = claimed.claude("PreToolUse", "Edit", input.clone(), Some(CALL));
        claimed.answer_with(allow, "pre-tool-use", pre)?;
        claimed.write("notes.rs")?;

        claimed.answer_with(
            allow,
            hook_type,
            claimed.claude(hook, "Edit", input, Some(CALL)),
        )?;

        assert_eq!(claimed.edited()?, expected, "{hook}");
    }
    Ok(())
}

/// A webhook lane whose blocking webhook answers its reply.
#[derive(Clone)]
pub(super) struct Blocking(pub(super) WebhookReply);

impl Webhooks for Blocking {
    fn blocking<'a>(
        &'a self,
        _event: &'a HookEvent,
        _deadline: std::time::Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        let reply = (self.0)();
        Box::pin(async move { reply })
    }

    fn dispatch<'a>(
        &'a self,
        _event: &'a HookEvent,
        _response: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _timeout: Duration) -> BoxFut<'_, Result<(), DispatchError>> {
        Box::pin(async { Ok(()) })
    }
}

impl HookBroadcast for Blocking {
    fn broadcast<'a>(
        &'a self,
        _scope: &'a EpochScope,
        _admission: Option<(&'a BoundSession, &'a SessionRow)>,
        _event: &'a HookEvent,
        _exported: &'a HookResponse,
    ) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }
}

impl LaneOverrides for Blocking {
    fn webhooks(&self) -> Option<WebhookPorts> {
        Some(WebhookPorts {
            broadcast: Arc::new(self.clone()),
            webhooks: Arc::new(self.clone()),
        })
    }
}

pub(super) fn webhook_block() -> Result<Option<HookResponse>, DispatchError> {
    Ok(Some(HookResponse {
        decision: HookDecision::Deny,
        reason: Some(WEBHOOK_REASON.to_owned()),
        ..HookResponse::default()
    }))
}

fn no_webhook_answer() -> Result<Option<HookResponse>, DispatchError> {
    Ok(None)
}

/// W1 (23401 condition 3). The tool handler runs after the blocking webhooks
/// (hook_manager.py:630-644, then _tool.py): a blocked shell call leaves no tool start, no task
/// binding and no receipt; the same call, not blocked, leaves all three.
#[test]
fn a_webhook_blocked_tool_call_records_nothing() -> Result<()> {
    for (reply, blocked) in [
        (webhook_block as WebhookReply, true),
        (no_webhook_answer as WebhookReply, false),
    ] {
        let claimed = Claimed::new("claude")?;
        let parts = Parts {
            lanes: Some(Arc::new(Blocking(reply))),
            ..Parts::with(&Recorder::new(allow))
        };
        let pre = claimed.claude("PreToolUse", "Bash", bash("touch notes.txt"), Some(CALL));

        let response = claimed.answer(parts, "pre-tool-use", pre)?;

        assert_eq!(denied(&response), blocked, "{response:?}");
        let expected = if blocked { NONE } else { ALL };
        assert_eq!(
            claimed.effects("claude", CALL)?,
            expected,
            "blocked: {blocked}"
        );
    }
    Ok(())
}

/// A native Codex shell call from the session; `workdir` proves its directory.
fn codex_bash(claimed: &Claimed, workdir: Option<&str>) -> Value {
    let mut input = Map::from_iter([("command".to_owned(), json!("touch notes.txt"))]);
    if let Some(workdir) = workdir {
        input.insert("workdir".to_owned(), json!(workdir));
    }
    json!({
        "session_id": EXTERNAL,
        "cwd": claimed.root,
        "machine_id": HUB,
        "hook_event_name": "PreToolUse",
        "tool_name": "Bash",
        "tool_input": input,
        "tool_use_id": CALL,
    })
}

/// V1a (23402). With the tool handler bound, the door's refusal of an unproven directory still
/// answers first and leaves no tool start, no task binding and no receipt (_tool.py:64-85 returns
/// before `record_tool_start`). The same call with its directory proven leaves all three.
#[test]
fn an_unproven_directory_refusal_records_nothing() -> Result<()> {
    for proven in [false, true] {
        let claimed = Claimed::new("codex")?;
        let built: Built = Arc::default();
        let parts = Parts {
            codex: Some(codex_port(&built)),
            ..Parts::with(&Recorder::new(allow))
        };
        let workdir = proven.then_some(claimed.root.as_str());
        let call = codex_bash(&claimed, workdir);
        let delivery = Delivery::claude("PreToolUse", EpochScope::Local, call)
            .source("codex")
            .header(SESSION);

        let response = run(&binding(&claimed.hub, parts), &delivery)?
            .map_err(|error| anyhow!("door refused: {error:?}"))?
            .response;

        assert_eq!(denied(&response), !proven, "{response:?}");
        let expected = if proven { ALL } else { NONE };
        assert_eq!(
            claimed.effects("codex", CALL)?,
            expected,
            "proven: {proven}"
        );
    }
    Ok(())
}

/// V1b (23402). With the tool handler bound, a rule's block leaves no tool start, no task binding
/// and no receipt; the same call, allowed, leaves all three.
#[test]
fn a_rule_blocked_tool_call_records_nothing() -> Result<()> {
    for (reply, blocked) in [(deny as Reply, true), (allow as Reply, false)] {
        let claimed = Claimed::new("claude")?;
        let pre = claimed.claude("PreToolUse", "Bash", bash("touch notes.txt"), Some(CALL));

        let response = claimed.answer_with(reply, "pre-tool-use", pre)?;

        assert_eq!(denied(&response), blocked, "{response:?}");
        let expected = if blocked { NONE } else { ALL };
        assert_eq!(
            claimed.effects("claude", CALL)?,
            expected,
            "blocked: {blocked}"
        );
    }
    Ok(())
}

/// V2 (23402). A tool handler's failure goes through the door's failure path: a handler that
/// fails after the rules staged effects fails the pass, so the tool call is blocked for safety
/// (rule_evaluator.py:185-203), its receipt carries none of the staged effects, and the call
/// leaves no tool start. The control's tool call succeeds, so its receipt carries them and its
/// start is recorded. A Skill call whose skill name is not a string fails the before-tool
/// handler. (An input that is not an object never reaches it: normalization drops it, as
/// Python's does.)
#[test]
fn a_failed_tool_handler_leaves_no_partial_receipt() -> Result<()> {
    for (tool, input, failed, expected) in [
        ("Skill", json!({"skill": 7}), true, StagedEffects::default()),
        ("Read", json!({"file_path": "README.md"}), false, staged()),
    ] {
        let claimed = Claimed::new("claude")?;
        let receipts = Receipts::new(prepared);
        let parts = with_receipts(&Recorder::new(staging), &receipts);
        let call = claimed.claude("PreToolUse", tool, input, Some(CALL));
        let delivery = Delivery::claude("pre-tool-use", EpochScope::Local, call)
            .header(SESSION)
            .envelope(ENVELOPE);

        let response = run(&binding(&claimed.hub, parts), &delivery)?
            .map_err(|error| anyhow!("door refused: {error:?}"))?
            .response;

        let carried: Vec<_> = receipts
            .seen()
            .into_iter()
            .map(|request| request.staged_effects)
            .collect();
        assert_eq!(
            (denied(&response), carried, claimed.tool_starts()?),
            (
                failed,
                vec![serde_json::to_value(&expected)?],
                i64::from(!failed)
            ),
            "{tool}: blocked, receipt effects, tool starts; {response:?}"
        );
    }
    Ok(())
}

/// The session's inherited-TTY counters (inherited_tty_subagent.py).
fn subagent_counters(claimed: &Claimed) -> Result<(Value, Value)> {
    let variables = claimed.variables()?;
    Ok((
        variables["subagent_count"].clone(),
        variables["is_subagent"].clone(),
    ))
}

/// G1 and G2. A Grok tool call the door binds as the session's native child (its live native
/// terminal names this process as its parent) counts one inherited-TTY subagent and marks the
/// session a subagent (_tool.py `_bind_grok_subagent`). Without the live terminal the call binds
/// to no session, and nothing is counted.
#[test]
fn a_native_grok_child_tool_call_counts_its_subagent() -> Result<()> {
    for live in [true, false] {
        let claimed = Claimed::new("grok")?;
        let birth = process_birth_identity(std::process::id()).context("this process's birth")?;
        let context = json!({
            "gobby_terminal_id": TERMINAL,
            "parent_pid": std::process::id(),
            "parent_create_time": birth.created_at,
        });
        let mut admin = connect_readwrite_without_grant(claimed.hub.database.url())?;
        admin.execute(
            "UPDATE sessions SET terminal_context = $2::text::jsonb, session_type = 'terminal',
                 status = 'active'
             WHERE id = $1::text::uuid",
            &[&SESSION, &context.to_string()],
        )?;
        if live {
            admin.execute(
                "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                     locator, locator_key, host_epoch, rows, cols, project_id, session_id)
                 VALUES ($1::text::uuid, 'native', 'gobby', 'live', 'tool-terminal',
                     $2::text::uuid, '{\"host_terminal_id\":\"tool-terminal\"}', 'tool-terminal',
                     'tool-epoch', 24, 80, $3::text::uuid, $4::text::uuid)",
                &[&TERMINAL, &HUB, &PROJECT, &SESSION],
            )?;
        }
        let call = json!({
            "sessionId": "grok-child",
            "cwd": claimed.root,
            "machine_id": HUB,
            "hook_event_name": "PreToolUse",
            "toolName": "Read",
            "tool_input": {"file_path": "README.md"},
            "terminal_context": context,
        });
        let delivery = Delivery::claude("pre_tool_use", EpochScope::Local, call).source("grok");

        let response = run(
            &binding(&claimed.hub, Parts::with(&Recorder::new(allow))),
            &delivery,
        )?
        .map_err(|error| anyhow!("door refused: {error:?}"))?
        .response;

        let expected = if live {
            (json!(1), json!(true))
        } else {
            (Value::Null, Value::Null)
        };
        assert_eq!(
            subagent_counters(&claimed)?,
            expected,
            "live: {live}: {response:?}"
        );
    }
    Ok(())
}
