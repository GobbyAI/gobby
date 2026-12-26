use super::*;
use gobby_templates::agent_model::{AgentDefinitionBody, InputMode};

const ALLOW_WAKE: &str = "notify_fixture_recipient";
const NO_LIVE_TERMINAL: &str = "send_keys_no_live_terminal";

fn install_seat(
    db: &mut postgres::Client,
    session: &str,
    role: &str,
    mut body: Value,
) -> Result<()> {
    body["name"] = json!(role);
    body["prompts"] = json!({"agent": "Wake admission fixture."});
    body["workflows"] = json!({"rule_selectors": {"include": []}});
    AgentDefinitionBody::validate(body.clone(), InputMode::RejectExtras)
        .map_err(|issues| anyhow!("invalid wake fixture definition {role}: {issues:?}"))?;
    db.execute(
        "INSERT INTO agent_definitions (id, project_id, name, enabled, definition_json, source)
         VALUES ($1, $2::text::uuid, $3, true, $4, 'custom')",
        &[&Uuid::new_v4(), &PROJECT, &role, &body],
    )?;
    db.execute(
        "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, $2)",
        &[&session, &json!({"_agent_type": role})],
    )?;
    Ok(())
}

fn workerless_wake(
    sender_capabilities: Option<&[&str]>,
    change_fixture: impl FnOnce(&mut postgres::Client) -> Result<()>,
    change_caller: impl FnOnce(&mut ToolContext),
    target: &str,
) -> Result<Option<Value>> {
    let key = api_key_format::generate();
    let Some(run) = database(&key, State::Sessions)? else {
        return Ok(None);
    };
    let mut db = connect_readwrite_without_grant(run.url())?;
    let recipient = "synthetic-wake-recipient";
    install_seat(
        &mut db,
        TARGET,
        recipient,
        json!({"message_sender_capabilities": [ALLOW_WAKE]}),
    )?;
    if let Some(capabilities) = sender_capabilities {
        let sender = "synthetic-wake-sender";
        install_seat(
            &mut db,
            CALLER,
            sender,
            json!({"capabilities": capabilities}),
        )?;
    }
    db.execute(
        "INSERT INTO inter_session_messages (id, from_session, to_session, content, sent_at)
         VALUES ($1, $2::text::uuid, $3::text::uuid, 'Pending fixture message', now())",
        &[&Uuid::new_v4(), &CALLER, &TARGET],
    )?;
    change_fixture(&mut db)?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let response = runtime.block_on(async {
        let pool = pool_for(&run)?;
        let mut context = verified_context(Arc::clone(&pool), &key).await?;
        change_caller(&mut context);
        let ops: WorkerOps = WorkerOps::new(watch::channel(None).1);
        let registry = ToolRegistry::new(vec![family_with(
            pool,
            ops,
            Arc::new(|| None),
            WORKER_REPLY_BUDGET,
        )])?;
        let response = registry
            .call(
                "gobby-sessions",
                "send_wake",
                context,
                json!({"session_id": target}),
            )
            .await?;
        Ok::<_, anyhow::Error>(response)
    })?;

    let pending: i64 = db
        .query_one(
            "SELECT count(*) FROM inter_session_messages
             WHERE to_session = $1::text::uuid AND delivered_at IS NULL",
            &[&TARGET],
        )?
        .get(0);
    assert_eq!(pending, 1, "send_wake must leave the message queued");
    Ok(Some(response))
}

#[test]
fn send_wake_admits_a_recipient_without_a_worker() -> Result<()> {
    // The operator's own terminal gets through policy to terminal lookup.
    let Some(response) = workerless_wake(None, |_| Ok(()), |_| {}, TARGET)? else {
        return Ok(());
    };
    assert_eq!(response["error_code"], NO_LIVE_TERMINAL, "{response}");
    Ok(())
}

#[test]
fn send_wake_admits_a_sender_with_the_required_capability() -> Result<()> {
    let Some(response) = workerless_wake(Some(&[ALLOW_WAKE]), |_| Ok(()), |_| {}, TARGET)? else {
        return Ok(());
    };
    assert_eq!(response["error_code"], NO_LIVE_TERMINAL, "{response}");
    Ok(())
}

#[test]
fn send_wake_refuses_a_sender_without_the_required_capability() -> Result<()> {
    let Some(response) = workerless_wake(
        Some(&[]),
        |db| {
            // A terminal lookup would fail differently, even with no worker.
            db.batch_execute("ALTER TABLE terminals RENAME TO unavailable_terminals")?;
            Ok(())
        },
        |_| {},
        TARGET,
    )?
    else {
        return Ok(());
    };
    assert_eq!(
        response["error_code"], "message_recipient_not_allowed",
        "{response}"
    );
    assert_eq!(
        response["error"],
        "The recipient definition does not admit this sender's capabilities. \
         Report to the report_to session named in your launch prompt, or through your report \
         route. Use gobby-agents:send_message(target='session', target_id=<report route>)."
    );
    Ok(())
}

#[test]
fn send_wake_admits_daemon_owned_execution() -> Result<()> {
    let Some(response) = workerless_wake(
        Some(&[]),
        |_| Ok(()),
        |context| {
            context.caller = Some(ToolCaller::DaemonOwned {
                launcher: LauncherScope::unbound(),
            });
        },
        TARGET,
    )?
    else {
        return Ok(());
    };
    assert_eq!(response["error_code"], NO_LIVE_TERMINAL, "{response}");
    Ok(())
}

#[test]
fn send_wake_refuses_an_unknown_recipient() -> Result<()> {
    let Some(response) = workerless_wake(
        Some(&[ALLOW_WAKE]),
        |_| Ok(()),
        |_| {},
        &Uuid::new_v4().to_string(),
    )?
    else {
        return Ok(());
    };
    assert_eq!(
        response["error_code"], "send_keys_target_not_found",
        "{response}"
    );
    Ok(())
}

#[test]
fn send_wake_leaves_the_message_queued_when_the_definition_read_fails() -> Result<()> {
    let Some(response) = workerless_wake(
        Some(&[ALLOW_WAKE]),
        |db| {
            db.batch_execute(
                "ALTER TABLE agent_definitions RENAME TO unavailable_agent_definitions",
            )?;
            Ok(())
        },
        |_| {},
        TARGET,
    )?
    else {
        return Ok(());
    };
    assert_eq!(
        response["error_code"], "send_keys_target_unconfirmed",
        "{response}"
    );
    Ok(())
}

#[test]
fn send_wake_admits_the_operator_when_definitions_are_unavailable() -> Result<()> {
    let Some(response) = workerless_wake(
        None,
        |db| {
            db.batch_execute(
                "ALTER TABLE agent_definitions RENAME TO unavailable_agent_definitions",
            )?;
            Ok(())
        },
        |_| {},
        TARGET,
    )?
    else {
        return Ok(());
    };
    assert_eq!(response["error_code"], NO_LIVE_TERMINAL, "{response}");
    Ok(())
}

#[test]
fn send_wake_refuses_a_bearer_with_another_dispatch_session() -> Result<()> {
    let mut codes = Vec::new();
    for caller in [
        ToolCaller::Session {
            session_id: TARGET.into(),
            user_id: Some(USER.into()),
            project_id: PROJECT.into(),
        },
        ToolCaller::Agent {
            session_id: TARGET.into(),
            user_id: Some(USER.into()),
            project_id: PROJECT.into(),
            agent_run_id: None,
        },
    ] {
        let Some(response) = workerless_wake(
            None,
            |_| Ok(()),
            |context| context.caller = Some(caller),
            TARGET,
        )?
        else {
            return Ok(());
        };
        codes.push(response["error_code"].clone());
    }
    assert_eq!(
        codes,
        [
            json!("send_keys_caller_mismatch"),
            json!("send_keys_caller_mismatch")
        ]
    );
    Ok(())
}
