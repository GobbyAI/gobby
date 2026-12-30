//! `list_channels`, `add_channel`, `remove_channel` and `set_channel_project`. The successful
//! answers are the recorded ones of `tests/contracts/v3/comms_mcp_list_channels.json` and
//! `comms_ext_mcp_*_ok.json`, without the `success` that the tool layer adds.

use anyhow::Result;
use axum::http::Method;
use gobby_comms::adapter::AdapterError;
use gobby_core::mcp::ToolContext;
use gobby_daemon::comms_activation::providers::{EMPTY, UNRESOLVED};
use serde_json::{Value, json};
use uuid::Uuid;

use super::channel_fixtures::{
    ChannelRig, FAILURE_SECRET, PRIVATE, RAW_FAILURE, REDACTED_FAILURE, Seen, answered, path,
    same_channel, secret_names,
};
use super::fixtures::{supersede, take_lease};
use super::report;
use super::send_tools::{call, daemon};

const REFERENCE_REFUSED: &str =
    "Give channel credentials through secrets, not as secret references";
const OWN_CREDENTIAL_REQUIRED: &str = "This channel type needs its own credentials in secrets";

fn refused(error: &str) -> Value {
    json!({"success": false, "error": error})
}

#[tokio::test]
async fn list_channels_answers_every_stored_channel_with_its_status() -> Result<()> {
    let rig = ChannelRig::open().await?;
    let responder = json!({"operator_project_id": rig.project,
                           "responder": {"project_id": rig.project}});
    let active = rig.active("tool-list-active", "slack", responder).await?;
    let odd = json!({"responder": "not an object"});
    let inert = rig.stored("tool-list-inert", "gobby_chat", odd).await?;
    // Reading needs no grant, as in Python.
    let caller = rig.caller(None).await?;
    let mut answer = rig.tool(caller, "list_channels", json!({})).await?;
    if let Some(channels) = answer["channels"].as_array_mut() {
        channels.sort_by_key(|channel| channel["name"].to_string());
    }
    let retry = json!({"retry_pending": false, "retry_attempts": 0, "next_retry_at": null});
    let status = |mut status: Value| {
        for (key, value) in retry.as_object().into_iter().flatten() {
            status[key] = value.clone();
        }
        status
    };
    let expected = json!({"channels": [
        {"id": active.id, "name": active.name, "type": "slack", "enabled": true,
         "operator_project_id": rig.project, "project_id": rig.project,
         "status": status(json!({
            "name": active.name, "channel_type": "slack", "status": "active", "active": true,
            "enabled": true, "supports_webhooks": true, "supports_polling": false,
            "is_polling": false, "init_error": null}))},
        {"id": inert.id, "name": inert.name, "type": "gobby_chat", "enabled": true,
         "operator_project_id": null, "project_id": null,
         "status": status(json!({
            "name": inert.name, "channel_type": "gobby_chat", "status": "inactive",
            "active": false, "enabled": true, "init_error": null}))},
    ]});
    assert_eq!(answer, expected);
    Ok(())
}

#[tokio::test]
async fn add_channel_stores_its_secrets_and_connects() -> Result<()> {
    let rig = ChannelRig::open().await?;
    let answer = rig
        .tool(
            rig.admin,
            "add_channel",
            json!({
                "channel_type": "slack", "name": "tool-added",
                "config": {"default_destination": "C0FIXTURE"},
                "secrets": {"bot_token": "bot-value", "signing_secret": "signing-value",
                            "webhook_secret": "hook-value", "app_token": ""},
            }),
        )
        .await?;
    let row = rig.named("tool-added").await?;
    assert_eq!(
        row["config_json"],
        json!({
            "default_destination": "C0FIXTURE",
            "bot_token": "$secret:COMMS_SLACK_BOT_TOKEN_TOOL_ADDED",
            "signing_secret": "$secret:COMMS_SLACK_SIGNING_SECRET_TOOL_ADDED",
        }),
    );
    for (key, value) in [
        ("bot_token", "bot-value"),
        ("signing_secret", "signing-value"),
        ("webhook_secret", "hook-value"),
    ] {
        assert_eq!(
            rig.resolved(&row, key).await?.as_deref(),
            Some(value),
            "{key}"
        );
    }
    same_channel(&answer["channel"], &answered(&row, true, Value::Null))?;
    assert_eq!(answer["channel_id"], row["id"]);
    assert_eq!(answer["active"], true);
    assert_eq!(answer["init_error"], Value::Null);
    assert_eq!(answer.as_object().map(|answer| answer.len()), Some(4));
    assert!(rig.runtime.is_active("tool-added"));
    Ok(())
}

/// The failure's own text, with every secret in it redacted, as in Python.
#[tokio::test]
async fn a_failed_connect_stores_the_channel_and_answers_the_redacted_reason() -> Result<()> {
    let rig = ChannelRig::open().await?;
    let mut wrong = Vec::new();
    for (name, error, reason) in [
        (
            "tool-config",
            AdapterError::Config(RAW_FAILURE.into()),
            REDACTED_FAILURE,
        ),
        (
            "tool-platform",
            AdapterError::Platform(RAW_FAILURE.into()),
            REDACTED_FAILURE,
        ),
        (
            "tool-transient",
            AdapterError::Transient(RAW_FAILURE.into()),
            REDACTED_FAILURE,
        ),
        (
            "tool-unresolved",
            AdapterError::Config(UNRESOLVED.into()),
            UNRESOLVED,
        ),
        ("tool-empty", AdapterError::Config(EMPTY.into()), EMPTY),
    ] {
        rig.platform.fail(name, error);
        let arguments = json!({"channel_type": "slack", "name": name, "config": {},
                               "secrets": {"bot_token": PRIVATE}});
        let added = rig.tool(rig.admin, "add_channel", arguments).await?;
        let listed = rig.tool(rig.admin, "list_channels", json!({})).await?;
        let stored = rig.named(name).await?;
        let listed = listed["channels"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|channel| channel["name"] == name)
            .cloned()
            .unwrap_or_default();
        for (from, answer) in [
            ("add", &added["init_error"]),
            ("added channel", &added["channel"]["init_error"]),
            ("list", &listed["status"]["init_error"]),
        ] {
            if answer != reason {
                wrong.push(format!(
                    "{name}: expected {reason} from {from}, got {answer}"
                ));
            }
        }
        if added["success"] != false
            || added["active"] != false
            || added["channel_id"] != stored["id"]
        {
            wrong.push(format!("{name}: {added}"));
        }
        let answers = format!("{added}{listed}");
        if answers.contains(PRIVATE) || answers.contains(FAILURE_SECRET) {
            wrong.push(format!("{name}: an answer carries a secret"));
        }
    }
    report(&wrong);
    Ok(())
}

/// A caller without the grant changes nothing and reaches no adapter.
#[tokio::test]
async fn channel_changes_need_the_installed_grant() -> Result<()> {
    let rig = ChannelRig::open().await?;
    let channel = rig.active("tool-guarded", "slack", json!({})).await?;
    let before = rig.everything().await?;
    let unnamed = rig.caller(None).await?;
    let ungranted = rig
        .caller(Some((true, json!({"operator_messaging": true}))))
        .await?;
    let disabled = rig
        .caller(Some((false, json!({"communications_admin": true}))))
        .await?;
    let no_caller = "Operator messaging requires a registered caller";
    let no_definition = "Caller is not permitted to message the operator";
    let no_grant = "Caller is not permitted to administer communication channels";
    let mut wrong = Vec::new();
    for (tool, arguments) in [
        (
            "add_channel",
            json!({"channel_type": "slack", "name": "tool-refused", "config": {},
                   "secrets": {"bot_token": "bot-value"}}),
        ),
        ("remove_channel", json!({"name": channel.name})),
        (
            "set_channel_project",
            json!({"channel": channel.name, "project": rig.project}),
        ),
    ] {
        for (caller, error) in [
            (None, no_caller),
            (Some(Uuid::new_v4()), no_caller),
            (Some(unnamed), no_definition),
            (Some(disabled), no_definition),
            (Some(ungranted), no_grant),
        ] {
            let answer = match caller {
                Some(session) => rig.tool(session, tool, arguments.clone()).await?,
                None => call(&rig.tools, tool, ToolContext::default(), arguments.clone()).await?,
            };
            if answer != refused(error) {
                wrong.push(format!("{tool}: expected {error}, got {answer}"));
            }
        }
    }
    assert_eq!(rig.everything().await?, before);
    assert_eq!(rig.platform.drain(), []);
    assert!(rig.runtime.is_active(&channel.name));
    report(&wrong);
    Ok(())
}

/// A step that the daemon runs has the rights of its own session and no others.
#[tokio::test]
async fn a_daemon_run_step_needs_the_grant_of_its_session() -> Result<()> {
    let rig = ChannelRig::open().await?;
    let channel = rig.active("tool-step", "slack", json!({})).await?;
    let ungranted = rig
        .caller(Some((true, json!({"operator_messaging": true}))))
        .await?;
    let changes = [
        (
            "add_channel",
            json!({"channel_type": "slack", "name": "tool-step-added", "config": {},
                   "secrets": {"bot_token": "bot-value"}}),
        ),
        (
            "set_channel_project",
            json!({"channel": channel.name, "project": rig.project}),
        ),
        ("remove_channel", json!({"name": channel.name})),
    ];
    let before = rig.everything().await?;
    let mut wrong = Vec::new();
    for (tool, arguments) in &changes {
        for (session, error) in [
            (
                ungranted,
                "Caller is not permitted to administer communication channels",
            ),
            (
                Uuid::new_v4(),
                "Operator messaging requires a registered caller",
            ),
        ] {
            let answer = call(&rig.tools, tool, daemon(session), arguments.clone()).await?;
            if answer != refused(error) {
                wrong.push(format!("{tool}: expected {error}, got {answer}"));
            }
        }
        // Naming a granted session in the arguments gives no rights. The answer may be the
        // refusal above or one for the unknown argument.
        let mut named = arguments.clone();
        named["session_id"] = json!(rig.admin);
        if let Ok(answer) = call(&rig.tools, tool, daemon(ungranted), named).await
            && answer["success"] != false
        {
            wrong.push(format!("{tool}: a named session was accepted: {answer}"));
        }
    }
    assert_eq!(rig.everything().await?, before);
    assert_eq!(rig.platform.drain(), []);
    assert!(rig.runtime.is_active(&channel.name));

    for (tool, arguments) in changes {
        let answer = call(&rig.tools, tool, daemon(rig.admin), arguments).await?;
        if answer["success"] == false {
            wrong.push(format!("{tool}: the granted step got {answer}"));
        }
        if tool == "set_channel_project" {
            let row = rig.row(channel.id).await?;
            assert_eq!(
                row["config_json"]["responder"]["project_id"],
                json!(rig.project)
            );
        }
    }
    report(&wrong);
    let added = rig.named("tool-step-added").await?;
    assert!(rig.runtime.is_active("tool-step-added"), "{added}");
    assert!(rig.named(&channel.name).await.is_err());
    assert!(!rig.runtime.is_active(&channel.name));
    Ok(())
}

/// A daemon that lost its lease leaves channels, secrets and adapters to the new one.
#[tokio::test]
async fn a_lost_lease_changes_no_channel_and_connects_nothing() -> Result<()> {
    let rig = ChannelRig::open().await?;
    let channel = rig.active("lease-kept", "slack", json!({})).await?;
    let add = |name: &str| {
        json!({"channel_type": "slack", "name": name, "config": {},
               "secrets": {"bot_token": "bot-value"}})
    };
    take_lease(&rig.pool, 1).await?;
    let held = rig
        .tool(rig.admin, "add_channel", add("lease-held"))
        .await?;
    assert_eq!(held["active"], true, "{held}");
    rig.platform.drain();
    let before = rig.everything().await?;

    supersede(&rig.pool, 2).await?;
    let mut wrong = Vec::new();
    for (tool, arguments) in [
        ("add_channel", add("lease-lost")),
        (
            "set_channel_project",
            json!({"channel": channel.name, "project": rig.project}),
        ),
        ("remove_channel", json!({"name": channel.name})),
    ] {
        let answer = rig.tool(rig.admin, tool, arguments).await?;
        if answer["success"] != false {
            wrong.push(format!("{tool}: answered {answer}"));
        }
    }
    let secret = json!({"secrets": {"bot_token": "new-value"}});
    let updated = rig.put(&channel, secret).await?;
    let deleted = rig
        .ask(Method::DELETE, &path(&channel), Value::Null)
        .await?;
    for (request, answer) in [("PUT", updated), ("DELETE", deleted)] {
        if answer.0.is_success() {
            wrong.push(format!("{request}: answered {answer:?}"));
        }
    }
    assert_eq!(rig.everything().await?, before);
    assert_eq!(rig.platform.drain(), []);
    assert!(rig.runtime.is_active(&channel.name));
    report(&wrong);
    Ok(())
}

/// An agent must not be able to send another service's secret to a server of its choice.
#[tokio::test]
async fn add_channel_refuses_references_and_default_secrets() -> Result<()> {
    let rig = ChannelRig::open().await?;
    for name in ["OTHER_SERVICE", "DISCORD_BOT_TOKEN", "EMAIL_PASSWORD"] {
        rig.set_secret(name, PRIVATE).await?;
    }
    let before = rig.everything().await?;
    let mail = json!({"imap_host": "mail.fixture.test", "smtp_host": "mail.fixture.test"});
    let mut wrong = Vec::new();
    for (case, channel_type, config, secrets, error) in [
        (
            "top level",
            "slack",
            json!({"bot_token": "$secret:OTHER_SERVICE"}),
            json!({}),
            REFERENCE_REFUSED,
        ),
        (
            "nested",
            "slack",
            json!({"extra": {"list": ["x $secret:OTHER_SERVICE"]}}),
            json!({"bot_token": "bot-value"}),
            REFERENCE_REFUSED,
        ),
        (
            "webhook secret",
            "slack",
            json!({}),
            json!({"bot_token": "bot-value", "webhook_secret": "$secret:OTHER_SERVICE"}),
            REFERENCE_REFUSED,
        ),
        (
            "discord default",
            "discord",
            json!({}),
            json!({}),
            OWN_CREDENTIAL_REQUIRED,
        ),
        (
            "email default",
            "email",
            mail.clone(),
            json!({}),
            OWN_CREDENTIAL_REQUIRED,
        ),
        (
            "blank email password",
            "email",
            mail,
            json!({"password": ""}),
            OWN_CREDENTIAL_REQUIRED,
        ),
    ] {
        let arguments = json!({"channel_type": channel_type, "name": "tool-reference",
                               "config": config, "secrets": secrets});
        let answer = rig.tool(rig.admin, "add_channel", arguments).await?;
        if answer != refused(error) {
            wrong.push(format!("{case}: expected {error}, got {answer}"));
        }
    }
    assert_eq!(rig.everything().await?, before);
    assert_eq!(rig.platform.drain(), []);
    report(&wrong);
    Ok(())
}

#[tokio::test]
async fn add_channel_refuses_a_mask_an_inert_type_and_a_taken_name() -> Result<()> {
    let rig = ChannelRig::open().await?;
    rig.active("tool-taken", "sms", json!({})).await?;
    let before = rig.everything().await?;
    let mut wrong = Vec::new();
    for (channel_type, name, config, error) in [
        (
            "slack",
            "tool-masked",
            json!({"bot_token": "********"}),
            "A masked credential cannot be stored",
        ),
        (
            "gobby_chat",
            "tool-chat",
            json!({}),
            "Unsupported channel type",
        ),
        (
            "slack",
            "tool-taken",
            json!({}),
            "A channel with this name already exists",
        ),
    ] {
        let arguments = json!({"channel_type": channel_type, "name": name, "config": config,
                               "secrets": {"signing_secret": PRIVATE}});
        let answer = rig.tool(rig.admin, "add_channel", arguments).await?;
        if answer != refused(error) {
            wrong.push(format!("{name}: expected {error}, got {answer}"));
        }
    }
    assert_eq!(rig.everything().await?, before);
    assert_eq!(rig.platform.drain(), []);
    report(&wrong);
    Ok(())
}

#[tokio::test]
async fn remove_channel_deletes_only_its_own_rows_and_keeps_the_secrets() -> Result<()> {
    let rig = ChannelRig::open().await?;
    let mut channels = Vec::new();
    for name in ["tool-removed", "tool-kept"] {
        rig.set_secret(&format!("OWN_{}", name.replace('-', "_")), "own-value")
            .await?;
        let channel = rig.active(name, "slack", json!({})).await?;
        let [identity, message] = [Uuid::new_v4(), Uuid::new_v4()];
        rig.execute(&format!(
            "INSERT INTO comms_identities (id, channel_id, external_user_id) \
             VALUES ('{identity}', '{0}', 'user'); \
             INSERT INTO comms_messages (id, channel_id, identity_id, direction, content) \
             VALUES ('{message}', '{0}', '{identity}', 'inbound', 'text'); \
             INSERT INTO comms_attachments (id, machine_id, message_id, filename) \
             VALUES ('{1}', '{2}', '{message}', 'note.txt')",
            channel.id,
            Uuid::new_v4(),
            rig.machine
        ))
        .await?;
        channels.push(channel);
    }
    let [removed, kept] = &channels[..] else {
        unreachable!("two channels")
    };
    let secrets = secret_names(&rig.everything().await?);
    let answer = rig
        .tool(rig.admin, "remove_channel", json!({"name": removed.name}))
        .await?;
    assert_eq!(answer, json!({}));
    let client = rig.pool.get().await?;
    for (table, column) in [
        ("comms_channels", "id"),
        ("comms_identities", "channel_id"),
        ("comms_messages", "channel_id"),
    ] {
        let rows = client
            .query(&format!("SELECT {column} FROM {table}"), &[])
            .await?;
        let owners: Vec<Uuid> = rows.iter().map(|row| row.get(0)).collect();
        assert_eq!(owners, [kept.id], "{table}");
    }
    let files = client
        .query(
            "SELECT m.channel_id FROM comms_attachments a \
             LEFT JOIN comms_messages m ON m.id = a.message_id",
            &[],
        )
        .await?;
    let owners: Vec<Option<Uuid>> = files.iter().map(|row| row.get(0)).collect();
    assert_eq!(owners, [Some(kept.id)], "comms_attachments");
    assert_eq!(secret_names(&rig.everything().await?), secrets);
    assert_eq!(rig.platform.drain(), [Seen::Disconnect(removed.id)]);
    assert_eq!(rig.adapters(), [(kept.name.clone(), kept.id)]);

    let again = rig
        .tool(rig.admin, "remove_channel", json!({"name": removed.name}))
        .await?;
    assert_eq!(again, refused("Channel 'tool-removed' not found"));
    Ok(())
}

#[tokio::test]
async fn set_channel_project_takes_an_id_or_a_name_and_changes_one_key() -> Result<()> {
    let rig = ChannelRig::open().await?;
    let config = json!({"default_destination": "C0FIXTURE",
                        "responder": {"mode": "reply", "project_id": "old"}});
    let channel = rig.active("tool-project", "slack", config.clone()).await?;
    let odd = json!({"responder": "text"});
    let odd = rig.active("tool-project-odd", "slack", odd).await?;
    let name = format!("channels-{}", rig.project);
    let root = format!("/fixture/{}", rig.project);
    let answer = |channel: &str, path: Value| {
        json!({"channel": channel, "project_id": rig.project, "project_name": name,
               "project_path": path})
    };

    let by_name = json!({"channel": channel.name, "project": name});
    let changed = rig.tool(rig.admin, "set_channel_project", by_name).await?;
    assert_eq!(changed, answer(&channel.name, Value::Null));
    let mut expected = config;
    expected["responder"]["project_id"] = json!(rig.project);
    assert_eq!(rig.row(channel.id).await?["config_json"], expected);
    let reconnected = rig.platform.connected(channel.id);
    assert_eq!(
        reconnected.map(|channel| Value::Object(channel.config_json)),
        Some(expected),
        "the adapter runs with the new project"
    );

    rig.execute(&format!(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path) \
         VALUES ('{}', '{}', '{root}')",
        rig.machine, rig.project
    ))
    .await?;
    let by_id = json!({"channel": odd.name, "project": rig.project});
    let changed = rig.tool(rig.admin, "set_channel_project", by_id).await?;
    assert_eq!(changed, answer(&odd.name, json!(root)));
    assert_eq!(
        rig.row(odd.id).await?["config_json"],
        json!({"responder": {"project_id": rig.project}})
    );

    let before = rig.everything().await?;
    let mut wrong = Vec::new();
    for (channel, project, error) in [
        ("tool-none", name.as_str(), "Channel 'tool-none' not found"),
        (&channel.name, "tool-none", "Project 'tool-none' not found"),
        (
            &channel.name,
            r#"{"bot_token": "$secret:OTHER"}"#,
            r#"Project '{"bot_token": "$secret:OTHER"}' not found"#,
        ),
    ] {
        let arguments = json!({"channel": channel, "project": project});
        let answer = rig
            .tool(rig.admin, "set_channel_project", arguments)
            .await?;
        if answer != refused(error) {
            wrong.push(format!("expected {error}, got {answer}"));
        }
    }
    assert_eq!(rig.everything().await?, before);
    report(&wrong);
    Ok(())
}

/// Python writes the whole configuration back, and so loses a change made in between.
#[tokio::test]
async fn set_channel_project_keeps_a_change_made_in_between() -> Result<()> {
    let rig = ChannelRig::open().await?;
    let channel = rig
        .active("tool-between", "slack", json!({"kept": 1}))
        .await?;
    let other = rig.pool.get().await?;
    other
        .batch_execute(&format!(
            "BEGIN; UPDATE comms_channels SET config_json = config_json || '{{\"between\": 2}}' \
             WHERE id = '{}'",
            channel.id
        ))
        .await?;
    let arguments = json!({"channel": channel.name, "project": rig.project});
    let (answer, waited) = tokio::join!(
        rig.tool(rig.admin, "set_channel_project", arguments),
        async {
            let waited = rig.waiting(1).await;
            other.batch_execute("COMMIT").await?;
            waited
        }
    );
    waited?;
    assert_eq!(answer?["project_id"], json!(rig.project));
    assert_eq!(
        rig.row(channel.id).await?["config_json"],
        json!({"kept": 1, "between": 2, "responder": {"project_id": rig.project}})
    );
    Ok(())
}
