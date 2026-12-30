//! A tool call whose shell input Gobby cannot read is denied before it runs, on every provider,
//! with a fixed text. The rule pass never sees it, and neither the answer nor the log repeats
//! the input.

use anyhow::{Context, Result};
use gobby_core::hook_ledger::EpochScope;
use gobby_ingress::adapter_execution::AdapterOutcome;
use gobby_ingress::encodes_denial;
use gobby_sessions::register::{Registration, register_local_session_in};
use gobby_workflows::engine::driver::{DriverError, DriverOutcome};
use gobby_workflows::event::{HookDecision, HookResponse};
use serde_json::{Value, json};

use super::{
    Built, Delivery, EXTERNAL, HUB, Hub, Logs, PROJECT, Parts, Recorder, Reply, SESSION, allow,
    binding, codex_port, connect_readwrite_without_grant, decided, run,
};

const PROVIDERS: [&str; 5] = ["claude", "codex", "droid", "grok", "agy"];
const ORDINARY: &str = "touch notes.txt";
/// `bash -n` refuses it too, so no parser repair makes it readable.
const UNPARSABLE: &str = "cat <(( )";
/// `bash -n` accepts it.
const CONTINUED: &str = "f() ( echo a$$'..\\..'\\\n ); f > out";

const PARSE_REASON: &str = "Gobby cannot read this shell command, so the call was blocked. \
     Use a simpler form or split it into separate commands.";
#[cfg(unix)]
const READ_REASON: &str = "Gobby could not read the checkout of this shell command, so the call \
     was blocked. Trying again may help.";

fn denies(reason: &str) -> Result<DriverOutcome, DriverError> {
    Ok(decided(HookResponse {
        decision: HookDecision::Deny,
        reason: Some(reason.to_owned()),
        ..HookResponse::default()
    }))
}

fn parse_denial() -> Result<DriverOutcome, DriverError> {
    denies(PARSE_REASON)
}

#[cfg(unix)]
fn read_denial() -> Result<DriverOutcome, DriverError> {
    denies(READ_REASON)
}

/// The bound session's before-tool hook for `command`, in `provider`'s own payload.
fn before_tool(hub: &Hub, provider: &'static str, command: &str) -> Delivery {
    let (hook_type, tool, input) = match provider {
        "claude" => ("pre-tool-use", "Bash", json!({"command": command})),
        // Without a directory of its own a Codex shell call is refused as unproven.
        "codex" => (
            "PreToolUse",
            "Bash",
            json!({"command": command, "workdir": hub.project_dir}),
        ),
        "droid" => ("PreToolUse", "Execute", json!({"command": command})),
        "grok" => (
            "pre_tool_use",
            "run_terminal_command",
            json!({"command": command}),
        ),
        _ => (
            "PreToolUse",
            "run_command",
            json!({"CommandLine": command, "Cwd": hub.project_dir}),
        ),
    };
    let payload = if provider == "agy" {
        json!({
            "conversationId": EXTERNAL,
            "workspacePaths": [hub.project_dir],
            "machine_id": HUB,
            "toolCall": {"name": tool, "args": input},
        })
    } else {
        json!({
            "session_id": EXTERNAL,
            "cwd": hub.project_dir,
            "machine_id": HUB,
            "hook_event_name": hook_type,
            "tool_name": tool,
            "tool_input": input,
            "tool_use_id": "call-1",
        })
    };
    Delivery::claude(hook_type, EpochScope::Local, payload)
        .source(provider)
        .header(SESSION)
}

/// The permission request `provider` sends for the same call.
fn permission_request(hub: &Hub, provider: &'static str, command: &str) -> Delivery {
    let mut delivery = before_tool(hub, provider, command);
    delivery.hook_type = if provider == "claude" {
        "permission-request"
    } else {
        "PermissionRequest"
    };
    delivery.input["hook_event_name"] = json!("PermissionRequest");
    delivery
}

fn hub_of(provider: &str) -> Result<Hub> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, provider, PROJECT)?;
    Ok(hub)
}

/// The door's answer to `command`, whether the rule pass saw the call, and what was logged.
struct Answer {
    outcome: AdapterOutcome,
    ruled: bool,
    log: Vec<String>,
}

/// Builds the hook a row sends for a command.
type Hook = fn(&Hub, &'static str, &str) -> Delivery;

fn answer(
    hub: &Hub,
    hook: Hook,
    provider: &'static str,
    command: &str,
    reply: Reply,
) -> Result<Answer> {
    let pass = Recorder::new(reply);
    let parts = Parts {
        codex: Some(codex_port(&Built::default())),
        ..Parts::with(&pass)
    };
    let door = binding(hub, parts);
    let delivery = hook(hub, provider, command);
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let outcome = tracing::subscriber::with_default(subscriber, || run(&door, &delivery))?
        .map_err(|error| anyhow::anyhow!("{error}"))
        .with_context(|| format!("{provider}: the door answers"))?;
    Ok(Answer {
        outcome,
        ruled: pass.seen().is_some(),
        log: logs.lines(),
    })
}

/// `command` gets the answer a rule's denial with the same text gets, without a rule pass, and
/// one warning names the failure's `class`. No `private` text leaves the door.
fn assert_denied(
    hub: &Hub,
    hook: Hook,
    provider: &'static str,
    command: &str,
    (denial, class): (Reply, &str),
    private: &[&str],
) -> Result<()> {
    let ruled = answer(hub, hook, provider, ORDINARY, denial)?;
    assert!(
        ruled.ruled,
        "{provider}: an ordinary call reaches the rules"
    );

    let denied = answer(hub, hook, provider, command, allow)?;
    assert_eq!(
        denied.outcome.response, ruled.outcome.response,
        "{provider}"
    );
    assert!(!denied.ruled, "{provider}: a denied call reaches no rule");

    let warned: Vec<&String> = denied
        .log
        .iter()
        .filter(|line| line.contains("WARN") && line.contains("unreadable tool input denied"))
        .collect();
    assert_eq!(warned.len(), 1, "{provider}: {:?}", denied.log);
    assert!(
        warned[0].contains(&format!("class=\"{class}\"")),
        "{provider}: {warned:?}"
    );
    let answered = Value::Object(denied.outcome.response).to_string();
    for text in private {
        assert!(!answered.contains(text), "{provider}: {text} in {answered}");
        assert!(
            !denied.log.iter().any(|line| line.contains(text)),
            "{provider}: {text} in {:?}",
            denied.log
        );
    }
    Ok(())
}

#[test]
fn an_unparsable_command_is_denied_on_every_provider() -> Result<()> {
    for provider in PROVIDERS {
        let hub = hub_of(provider)?;
        assert_denied(
            &hub,
            before_tool,
            provider,
            UNPARSABLE,
            (parse_denial, "parse"),
            &["cat <", "<(("],
        )?;
    }
    Ok(())
}

#[test]
fn an_unreadable_input_denial_is_audited_once_on_redelivery() -> Result<()> {
    const DELIVERY_ID: &str = "n-1767225600000-input-audit-fixture";
    let hub = Hub::new(Some(HUB))?;
    let registration = Registration {
        external_id: EXTERNAL,
        source: "claude",
        machine_id: HUB.parse()?,
        project_id: PROJECT.parse()?,
        transcript_path: None,
        git_branch: None,
        parent_session_id: None,
        agent_run_id: None,
        agent_depth: 0,
        sandbox_enabled: None,
        sandbox_policy_hash: None,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let session = runtime
        .block_on(hub.pool.transaction(None, async |tx| -> Result<_> {
            Ok(register_local_session_in(tx, &registration).await?)
        }))?
        .context("register the audit fixture's session")?;
    let recorder = Recorder::new(allow);
    let door = binding(&hub, Parts::with(&recorder));
    for _ in 0..2 {
        let delivery = before_tool(&hub, "claude", UNPARSABLE)
            .header(&session.id.to_string())
            .envelope(DELIVERY_ID);
        let outcome = run(&door, &delivery)?
            .map_err(|_| anyhow::anyhow!("the fixture must render a denial response"))?;
        assert!(encodes_denial(&outcome.response));
        assert!(
            !Value::Object(outcome.response)
                .to_string()
                .contains(UNPARSABLE)
        );
    }
    assert!(recorder.seen().is_none(), "denial precedes rule evaluation");

    let mut reader = connect_readwrite_without_grant(hub.database.url())?;
    let rows = reader.query(
        "SELECT result, tool_name, reason, context::text FROM workflow_audit_log
         WHERE session_id = $1 AND event_type = 'unreadable_tool_input'",
        &[&session.id],
    )?;
    assert_eq!(rows.len(), 1, "one audit row for the redelivered denial");
    let row = &rows[0];
    assert!(row.get::<_, &str>(0) == "block", "fixed audit result");
    assert!(row.get::<_, &str>(1) == "shell", "fixed audit tool label");
    assert!(
        row.get::<_, &str>(2) == "parse",
        "fixed audit failure class"
    );
    let context: Value = serde_json::from_str(row.get(3))?;
    assert!(
        context == json!({"delivery_id": DELIVERY_ID}),
        "audit context contains only the deduplication identity"
    );
    Ok(())
}

/// Claude and Codex also ask through a permission request, which must not allow the call.
#[test]
fn an_unparsable_command_is_denied_its_permission() -> Result<()> {
    for provider in ["claude", "codex"] {
        let hub = hub_of(provider)?;
        assert_denied(
            &hub,
            permission_request,
            provider,
            UNPARSABLE,
            (parse_denial, "parse"),
            &["cat <", "<(("],
        )?;
    }
    Ok(())
}

/// Control: a command Gobby can read reaches the rules, and their answer stands.
#[test]
fn a_readable_command_is_left_to_the_rules_on_every_provider() -> Result<()> {
    for provider in PROVIDERS {
        let hub = hub_of(provider)?;
        let answered = answer(&hub, before_tool, provider, ORDINARY, allow)?;
        assert!(answered.ruled, "{provider}: {:?}", answered.outcome);
        assert!(
            !encodes_denial(&answered.outcome.response),
            "{provider}: {:?}",
            answered.outcome
        );
        assert!(
            !answered
                .log
                .iter()
                .any(|line| line.contains("unreadable tool input denied")),
            "{provider}: {:?}",
            answered.log
        );
    }
    Ok(())
}

/// The denial must not hide a parser gap: a command that bash reads reaches the rules.
#[test]
fn a_continued_command_reaches_the_rules_on_every_provider() -> Result<()> {
    for provider in PROVIDERS {
        let hub = hub_of(provider)?;
        let answered = answer(&hub, before_tool, provider, CONTINUED, allow)?;
        assert!(answered.ruled, "{provider}: {:?}", answered.outcome);
        let ordinary = answer(&hub, before_tool, provider, ORDINARY, allow)?;
        assert_eq!(
            answered.outcome.response, ordinary.outcome.response,
            "{provider}"
        );
    }
    Ok(())
}

/// The directory is a link to itself, so its checkout cannot be read; then the link is repaired.
#[cfg(unix)]
#[test]
fn a_command_whose_checkout_read_fails_is_denied_until_it_reads() -> Result<()> {
    for provider in PROVIDERS {
        let hub = hub_of(provider)?;
        let link = hub.home.join("looping");
        std::os::unix::fs::symlink(&link, &link)?;
        let command = format!("git -C {} merge x", link.display());
        assert_denied(
            &hub,
            before_tool,
            provider,
            &command,
            (read_denial, "read"),
            &["looping", "merge x"],
        )?;

        std::fs::remove_file(&link)?;
        std::os::unix::fs::symlink(&hub.project_dir, &link)?;
        let answered = answer(&hub, before_tool, provider, &command, allow)?;
        assert!(
            answered.ruled,
            "{provider}: the same command reaches the rules once its checkout reads"
        );
    }
    Ok(())
}
