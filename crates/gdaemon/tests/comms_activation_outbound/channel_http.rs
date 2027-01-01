//! The channel routes. The successful answers are the recorded ones of
//! `tests/contracts/v3/comms_channel_*.json` and `comms_channels_list.json`.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::http::{Method, StatusCode};
use gobby_comms::adapter::AdapterError;
use gobby_comms::attachments::TranscriptPoint;
use gobby_comms::runtime::ActiveChannels;
use gobby_comms::store;
use gobby_core::admission::{Admission, AgentClaims, Caller, Confinement};
use serde_json::{Value, json};
use uuid::Uuid;

use super::channel_fixtures::{
    CHANNELS, ChannelRig, FAILURE_SECRET, PRIVATE, RAW_FAILURE, REDACTED_FAILURE, Seen, answered,
    ask, path, same_channel,
};
use super::fixtures::{WAIT, take_lease};
use super::report;

const NOT_FOUND: &str = "Channel not found";

#[tokio::test]
async fn an_operator_creates_reads_renames_and_deletes_a_channel() -> Result<()> {
    let rig = ChannelRig::open().await?;
    let config = json!({"bot_token": "$secret:FIXTURE_TOKEN"});
    let body = json!({"channel_type": "slack", "name": "http-created", "config": config,
                      "secrets": {"signing_secret": "signing-value"}});
    let (status, created) = rig.ask(Method::POST, CHANNELS, body).await?;
    assert_eq!(status, StatusCode::OK, "{created}");
    let row = rig.named("http-created").await?;
    assert_eq!(
        row["config_json"],
        json!({"bot_token": "$secret:FIXTURE_TOKEN",
               "signing_secret": "$secret:COMMS_SLACK_SIGNING_SECRET_HTTP_CREATED"})
    );
    same_channel(&created, &answered(&row, true, Value::Null))?;
    let id: Uuid = row["id"].as_str().context("the stored id")?.parse()?;
    let path = format!("{CHANNELS}/{id}");

    let (status, listed) = rig.ask(Method::GET, CHANNELS, Value::Null).await?;
    assert_eq!(
        (status, listed.as_array().map(Vec::len)),
        (StatusCode::OK, Some(1))
    );
    same_channel(&listed[0], &created)?;

    let renamed = json!({"name": "  http-renamed "});
    let (status, renamed) = rig.ask(Method::PUT, &path, renamed).await?;
    assert_eq!(status, StatusCode::OK, "{renamed}");
    let row = rig.row(id).await?;
    assert_eq!(row["name"], "http-renamed");
    same_channel(&renamed, &answered(&row, true, Value::Null))?;
    assert_eq!(rig.adapters(), [("http-renamed".to_owned(), id)]);

    let (status, health) = rig
        .ask(Method::GET, &format!("{path}/status"), Value::Null)
        .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        health,
        json!({"name": "http-renamed", "channel_type": "slack", "status": "active",
               "active": true, "enabled": true, "supports_webhooks": true,
               "supports_polling": false, "is_polling": false, "init_error": null,
               "retry_pending": false, "retry_attempts": 0, "next_retry_at": null})
    );

    let deleted = rig.ask(Method::DELETE, &path, Value::Null).await?;
    assert_eq!(
        deleted,
        (StatusCode::OK, json!({"status": "ok", "deleted": id}))
    );
    assert_eq!(rig.row(id).await?, Value::Null);
    assert_eq!(rig.adapters(), []);
    Ok(())
}

#[tokio::test]
async fn unknown_channels_and_invalid_input_change_nothing() -> Result<()> {
    let rig = ChannelRig::open().await?;
    let channel = rig.active("http-input", "slack", json!({})).await?;
    let taken = rig.active("http-taken", "slack", json!({})).await?;
    let before = rig.everything().await?;
    let own = path(&channel);
    let detail = |text: &str| json!({"detail": text});
    let invalid = "Invalid channel configuration";
    let create = |channel_type: &str, name: &str, config: Value| {
        json!({"channel_type": channel_type, "name": name, "config": config,
               "secrets": {"signing_secret": PRIVATE}})
    };
    let mut cases = vec![
        (
            Method::PUT,
            own.clone(),
            json!({"name": "  "}),
            StatusCode::BAD_REQUEST,
            detail("Channel name is required"),
        ),
        (
            Method::PUT,
            own,
            json!({"name": taken.name, "secrets": {"signing_secret": PRIVATE}}),
            StatusCode::CONFLICT,
            detail("A channel with this name already exists"),
        ),
    ];
    for (channel_type, name, config) in [
        ("slack", "http-taken", json!({})),
        ("slack", "http-masked", json!({"bot_token": "********"})),
        ("gobby_chat", "http-chat", json!({})),
    ] {
        cases.push((
            Method::POST,
            CHANNELS.to_owned(),
            create(channel_type, name, config),
            StatusCode::BAD_REQUEST,
            detail(invalid),
        ));
    }
    for id in [Uuid::new_v4().to_string(), "not-a-uuid".to_owned()] {
        let unknown = format!("{CHANNELS}/{id}");
        for (method, path, body) in [
            (Method::PUT, unknown.clone(), json!({"name": "x"})),
            (Method::DELETE, unknown.clone(), Value::Null),
            (Method::GET, format!("{unknown}/status"), Value::Null),
        ] {
            cases.push((method, path, body, StatusCode::NOT_FOUND, detail(NOT_FOUND)));
        }
    }
    let mut wrong = Vec::new();
    for (method, path, body, status, expected) in cases {
        let answer = rig.ask(method.clone(), &path, body.clone()).await?;
        if answer != (status, expected.clone()) {
            wrong.push(format!(
                "{method} {path} {body}: expected {status} {expected}, got {answer:?}"
            ));
        }
    }
    let (status, answer) = rig
        .ask(Method::POST, CHANNELS, json!({"name": "no type"}))
        .await?;
    if status != StatusCode::UNPROCESSABLE_ENTITY {
        wrong.push(format!("a body without a type: {status} {answer}"));
    }
    assert_eq!(rig.everything().await?, before);
    assert_eq!(rig.platform.drain(), []);
    report(&wrong);
    Ok(())
}

/// Only the list admits an agent's bearer. A refused caller changes nothing.
#[tokio::test]
async fn each_route_admits_only_its_callers() -> Result<()> {
    const USER: &str = "21000000-0000-4000-8000-000000000001";
    let rig = ChannelRig::open().await?;
    let config = json!({"bot_token": PRIVATE});
    let channel = rig.active("http-admission", "slack", config).await?;
    rig.execute(&format!(
        "UPDATE comms_channels SET webhook_secret = '{PRIVATE}' WHERE id = '{}'",
        channel.id
    ))
    .await?;
    let own = path(&channel);
    let claims = AgentClaims {
        kind: "session".into(),
        session_id: rig.admin.to_string(),
        project_id: rig.project.to_string(),
        machine_id: rig.machine.to_string(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    };
    let confined = Confinement {
        user_id: USER.into(),
        project_id: rig.project.to_string(),
        session_id: None,
        run_id: None,
        expires_at: i64::MAX,
    };
    let browser = Caller::Browser {
        user_id: USER.into(),
    };
    let agent = || Admission::Admitted(Caller::Agent(claims.clone()));
    let admitted = [
        ("break glass", Admission::Admitted(Caller::BreakGlass)),
        ("browser", Admission::Admitted(browser)),
    ];
    let refused = [
        (
            "nobody",
            Admission::Unauthenticated,
            StatusCode::UNAUTHORIZED,
            Some("missing_auth"),
        ),
        (
            "renewal",
            Admission::Admitted(Caller::AgentRenewal(claims.clone())),
            StatusCode::UNAUTHORIZED,
            Some("route_not_permitted"),
        ),
        (
            "confined browser",
            Admission::Admitted(Caller::BrowserConfined(confined)),
            StatusCode::FORBIDDEN,
            None,
        ),
        (
            "agent",
            agent(),
            StatusCode::UNAUTHORIZED,
            Some("route_not_permitted"),
        ),
    ];
    let before = rig.everything().await?;
    let mut wrong = Vec::new();
    for (method, path, body) in [
        (Method::GET, CHANNELS.to_owned(), Value::Null),
        (
            Method::POST,
            CHANNELS.to_owned(),
            json!({"channel_type": "slack", "name": "http-refused"}),
        ),
        (Method::PUT, own.clone(), json!({"enabled": false})),
        (Method::DELETE, own.clone(), Value::Null),
        (Method::GET, format!("{own}/status"), Value::Null),
    ] {
        for (who, admission, status, code) in &refused {
            let listed = *who == "agent" && method == Method::GET && path == CHANNELS;
            let expected = if listed { StatusCode::OK } else { *status };
            let answer = ask(
                &rig.router,
                admission.clone(),
                method.clone(),
                &path,
                body.clone(),
            )
            .await?;
            let answered_code = answer.1.get("code").and_then(Value::as_str);
            if answer.0 != expected || (!listed && answered_code != *code) {
                wrong.push(format!("{who}: {method} {path} answered {answer:?}"));
            }
            let first = &answer.1[0];
            if listed
                && (first["config_json"] != json!({"bot_token": "********"})
                    || first.get("webhook_secret").is_some())
            {
                wrong.push(format!("{who}: the list shows credentials: {first}"));
            }
        }
    }
    assert_eq!(rig.everything().await?, before);
    assert_eq!(rig.platform.drain(), []);
    for (who, admission) in admitted {
        for path in [CHANNELS.to_owned(), format!("{own}/status")] {
            let answer = ask(
                &rig.router,
                admission.clone(),
                Method::GET,
                &path,
                Value::Null,
            )
            .await?;
            if answer.0 != StatusCode::OK {
                wrong.push(format!("{who}: GET {path} answered {answer:?}"));
            }
        }
    }
    report(&wrong);
    Ok(())
}

/// #27264 S7, row 21: an update keeps the stored start of a target it leaves alone, drops the
/// start of one it changes, and takes no start from the request.
#[tokio::test]
async fn an_update_keeps_only_the_start_of_an_unchanged_target() -> Result<()> {
    const TARGETS: &str = "telegram_agent_targets";
    const STARTS: &str = "telegram_agent_target_starts";
    let rig = ChannelRig::open().await?;
    take_lease(&rig.pool, 1).await?;
    let token = json!({"bot_token": "$secret:FIXTURE_TOKEN"});
    let channel = rig.active("http-starts", "telegram", token).await?;
    let [kept, moved, successor] = std::array::from_fn(|_| Uuid::new_v4());
    for (conversation, session, offset) in [("dm:1", kept, 500), ("dm:2", moved, 700)] {
        let start = TranscriptPoint {
            device: 1,
            inode: 2,
            offset,
        };
        store::set_telegram_agent_target(
            &rig.pool,
            channel.id,
            conversation,
            Some(session),
            Some(start),
            &[],
        )
        .await?;
    }
    let before = rig.row(channel.id).await?["config_json"].clone();
    let start = before[STARTS]["dm:1"].clone();
    assert_eq!(start["offset"], 500, "the start stored with its target");

    let (status, answer) = rig.put(&channel, json!({"name": "http-renamed"})).await?;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(rig.row(channel.id).await?["config_json"], before);

    let forged = json!({"session": successor, "device": 1, "inode": 2, "offset": 0,
                        "attached_at": start["attached_at"]});
    let targets = json!({"dm:1": kept, "dm:2": successor});
    let sent = json!({TARGETS: targets, "note": "new",
                      STARTS: {"dm:1": forged, "dm:2": forged, "dm:3": forged}});
    let (status, answer) = rig.put(&channel, json!({"config": sent})).await?;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(
        rig.row(channel.id).await?["config_json"],
        json!({"bot_token": "$secret:FIXTURE_TOKEN", "note": "new",
               TARGETS: targets, STARTS: {"dm:1": start}})
    );

    let without = json!({"config": {"note": "last"}});
    let (status, answer) = rig.put(&channel, without).await?;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let after = rig.row(channel.id).await?["config_json"].clone();
    assert_eq!(after[TARGETS], Value::Null);
    assert_eq!(after[STARTS]["dm:1"], Value::Null, "no target, no start");
    Ok(())
}

/// #27264 S7, row 26: a new channel takes no start from the request either.
#[tokio::test]
async fn a_new_channel_takes_no_start_from_the_request() -> Result<()> {
    let rig = ChannelRig::open().await?;
    let forged = json!({"dm:1": {"session": Uuid::new_v4(), "device": 1, "inode": 2,
                                 "offset": 0, "attached_at": "2026-01-02T03:04:05Z"}});
    let config = json!({"bot_token": "$secret:FIXTURE_TOKEN", "note": "kept",
                        "telegram_agent_target_starts": forged});
    let body = json!({"channel_type": "telegram", "name": "http-forged", "config": config});
    let (status, answer) = rig.ask(Method::POST, CHANNELS, body).await?;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(
        rig.named("http-forged").await?["config_json"],
        json!({"bot_token": "$secret:FIXTURE_TOKEN", "note": "kept"})
    );
    Ok(())
}

#[tokio::test]
async fn a_disabled_channel_loses_its_adapter_and_an_enabled_one_gets_it_back() -> Result<()> {
    let rig = ChannelRig::open().await?;
    let channel = rig.active("http-enabled", "slack", json!({})).await?;
    for (enabled, seen) in [(false, "disconnect"), (true, "connect")] {
        let (status, answer) = rig.put(&channel, json!({"enabled": enabled})).await?;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["enabled"], enabled);
        assert_eq!(answer["active"], enabled);
        assert_eq!(rig.runtime.is_active(&channel.name), enabled);
        let events = rig.platform.drain();
        let expected = match (&events[..], enabled) {
            ([Seen::Disconnect(id)], false) => *id == channel.id,
            ([Seen::Connect(connected)], true) => connected.id == channel.id,
            _ => false,
        };
        assert!(expected, "expected one {seen}, got {events:?}");
    }
    Ok(())
}

/// The first update connects only after the second one is stored, so they overlap for certain.
#[tokio::test]
async fn two_updates_at_once_end_with_one_adapter_and_the_later_configuration() -> Result<()> {
    let rig = ChannelRig::open().await?;
    let later = json!({"note": "second"});
    let channel = rig.active("http-twice", "slack", json!({})).await?;
    let (entered, resume) = rig.platform.hold(&channel.name);
    let first = rig.put(&channel, json!({"config": {"note": "first"}}));
    let second = async {
        tokio::time::timeout(WAIT, entered.notified())
            .await
            .context("the first update never connected")?;
        let (second, stored) = tokio::join!(
            rig.put(&channel, json!({"config": {"note": "second"}})),
            async {
                let stored = tokio::time::timeout(WAIT, async {
                    while rig.row(channel.id).await?["config_json"] != later {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    anyhow::Ok(())
                })
                .await;
                resume.notify_one();
                stored.context("the second update was not stored during the first connect")?
            }
        );
        stored?;
        second
    };
    let (first, second) = tokio::join!(first, second);
    let (first, second) = (first?, second?);
    assert_eq!((first.0, second.0), (StatusCode::OK, StatusCode::OK));
    assert_eq!(rig.row(channel.id).await?["config_json"], later);
    let active = rig.runtime.active_channels();
    let [active] = &active[..] else {
        panic!("{} adapters are active", active.len());
    };
    assert_eq!(Value::Object(active.config.config_json.clone()), later);
    let (mut connects, mut disconnects) = (0, 0);
    for seen in rig.platform.drain() {
        match seen {
            Seen::Connect(_) => connects += 1,
            Seen::Disconnect(_) => disconnects += 1,
        }
    }
    // The adapter from before the updates was connected outside this count.
    assert_eq!(connects, disconnects, "one connected adapter is left");
    Ok(())
}

/// The old name is free as soon as the rename is stored, while the renamed channel is still
/// connecting. The new channel under that name must stay untouched.
#[tokio::test]
async fn a_new_channel_can_take_a_name_while_its_old_owner_still_connects() -> Result<()> {
    let rig = ChannelRig::open().await?;
    let old = rig.active("http-reused", "slack", json!({})).await?;
    let (entered, resume) = rig.platform.hold("http-moved");
    let rename = rig.put(&old, json!({"name": "http-moved"}));
    let add = async {
        tokio::time::timeout(WAIT, entered.notified())
            .await
            .context("the renamed channel never connected")?;
        let body = json!({"channel_type": "slack", "name": "http-reused", "config": {}});
        let added = tokio::time::timeout(WAIT, rig.ask(Method::POST, CHANNELS, body)).await;
        resume.notify_one();
        added.context("a slow platform blocked another channel")?
    };
    let (renamed, added) = tokio::join!(rename, add);
    let (renamed, added) = (renamed?, added?);
    assert_eq!((renamed.0, added.0), (StatusCode::OK, StatusCode::OK));
    let new: Uuid = added.1["id"].as_str().context("the new id")?.parse()?;
    assert_eq!(
        rig.adapters(),
        [
            ("http-moved".to_owned(), old.id),
            ("http-reused".to_owned(), new)
        ]
    );
    Ok(())
}

/// An update of the first channel has read its row and still waits for a connecting retry to
/// end. Then the channel gives up its name by `parting`, and a second channel takes it and
/// connects. The late update must not start the first channel under that name.
async fn a_late_update_meets_a_reused_name(name: &str, parting: Method, body: Value) -> Result<()> {
    let rig = ChannelRig::retrying(Duration::from_millis(200)).await?;
    let old = rig.stored(name, "slack", json!({})).await?;
    let down = AdapterError::Transient(PRIVATE.into());
    rig.platform.fail(name, down);
    assert!(!rig.runtime.activate_or_retry(&old).await);
    let (entered, resume) = rig.platform.hold(name);
    tokio::time::timeout(WAIT, entered.notified())
        .await
        .context("the retry never connected")?;
    let late = rig.put(&old, json!({"config": {"note": "late"}}));
    let reuse = async {
        tokio::time::timeout(WAIT, async {
            while rig.runtime.retry_status(name)["retry_pending"] == true {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("the update never ended the retry")?;
        let old_path = path(&old);
        let part = rig.ask(parting, &old_path, body.clone());
        let add = async {
            tokio::time::timeout(WAIT, async {
                while rig.row(old.id).await?["name"] == json!(name) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                anyhow::Ok(())
            })
            .await
            .context("the first channel kept its name")??;
            let body = json!({"channel_type": "slack", "name": name, "config": {}});
            let added = rig.ask(Method::POST, CHANNELS, body).await?;
            let connected = rig.adapters();
            resume.notify_one();
            anyhow::Ok((added, connected))
        };
        tokio::try_join!(part, add)
    };
    let all = async { tokio::try_join!(late, reuse) };
    let (late, (parted, (added, connected))) = tokio::time::timeout(3 * WAIT, all)
        .await
        .context("the changes never ended")??;
    assert!(
        late.0.is_success() && parted.0.is_success(),
        "{late:?} {parted:?}"
    );
    assert_eq!(added.0, StatusCode::OK, "{added:?}");
    let new: Uuid = added.1["id"].as_str().context("the new id")?.parse()?;
    let mut expected = vec![(name.to_owned(), new)];
    assert_eq!(connected, expected, "the second channel connected first");
    if let Some(moved) = body["name"].as_str() {
        expected.push((moved.to_owned(), old.id));
    }
    expected.sort();
    assert_eq!(rig.adapters(), expected);
    Ok(())
}

#[tokio::test]
async fn a_late_update_leaves_a_name_that_was_reused_after_a_rename() -> Result<()> {
    let moved = json!({"name": "http-late-moved"});
    a_late_update_meets_a_reused_name("http-late", Method::PUT, moved).await
}

#[tokio::test]
async fn a_late_update_leaves_a_name_that_was_reused_after_a_delete() -> Result<()> {
    a_late_update_meets_a_reused_name("http-late-gone", Method::DELETE, Value::Null).await
}

/// Python answers the raw database error, after it has disconnected the channel.
#[tokio::test]
async fn a_failed_delete_keeps_the_adapter_and_a_successful_one_retires_only_it() -> Result<()> {
    let rig = ChannelRig::open().await?;
    let channel = rig.active("http-undeleted", "slack", json!({})).await?;
    let other = rig.active("http-other", "slack", json!({})).await?;
    let adapter = |name: &str| {
        let active = rig.runtime.active_channel(name);
        active.map(|active| active.adapter).context("no adapter")
    };
    let (own, others) = (adapter(&channel.name)?, adapter(&other.name)?);
    rig.change_schema(
        "CREATE FUNCTION refuse_channel_delete() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'synthetic-private-marker'; END $$; \
         CREATE TRIGGER refuse_channel_delete BEFORE DELETE ON comms_channels \
         FOR EACH ROW EXECUTE FUNCTION refuse_channel_delete()",
    )
    .await?;
    let before = rig.everything().await?;
    let (status, answer) = rig
        .ask(Method::DELETE, &path(&channel), Value::Null)
        .await?;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(answer.is_object(), "{answer}");
    assert!(!answer.to_string().contains(PRIVATE), "{answer}");
    assert_eq!(rig.everything().await?, before);
    assert!(
        Arc::ptr_eq(&adapter(&channel.name)?, &own),
        "a channel that is still stored keeps its adapter"
    );
    assert_eq!(rig.platform.drain(), []);

    rig.change_schema("DROP TRIGGER refuse_channel_delete ON comms_channels")
        .await?;
    let (status, answer) = rig
        .ask(Method::DELETE, &path(&channel), Value::Null)
        .await?;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(rig.platform.drain(), [Seen::Disconnect(channel.id)]);
    assert_eq!(rig.adapters(), [(other.name.clone(), other.id)]);
    assert!(Arc::ptr_eq(&adapter(&other.name)?, &others));
    Ok(())
}

/// The same redacted reason as in the tools' answers.
#[tokio::test]
async fn a_failed_connect_answers_the_redacted_reason_on_every_route() -> Result<()> {
    let rig = ChannelRig::open().await?;
    let name = "http-unconnected";
    rig.platform
        .fail(name, AdapterError::Config(RAW_FAILURE.into()));
    let body = json!({"channel_type": "slack", "name": name, "config": {}});
    let (status, created) = rig.ask(Method::POST, CHANNELS, body).await?;
    assert_eq!(status, StatusCode::OK, "{created}");
    let row = rig.named(name).await?;
    same_channel(&created, &answered(&row, false, json!(REDACTED_FAILURE)))?;
    let (_, listed) = rig.ask(Method::GET, CHANNELS, Value::Null).await?;
    let id = row["id"].as_str().context("the stored id")?;
    let status_path = format!("{CHANNELS}/{id}/status");
    let (_, health) = rig.ask(Method::GET, &status_path, Value::Null).await?;
    assert_eq!(listed[0]["init_error"], REDACTED_FAILURE);
    assert_eq!(health["init_error"], REDACTED_FAILURE);
    assert_eq!(health["status"], "inactive");
    assert!(!format!("{created}{listed}{health}").contains(FAILURE_SECRET));
    Ok(())
}

/// Rows of the dropped type stay visible and removable, and never connect.
#[tokio::test]
async fn an_inert_chat_channel_is_listed_and_can_be_removed() -> Result<()> {
    let rig = ChannelRig::open().await?;
    let chat = rig.stored("gobby_chat", "gobby_chat", json!({})).await?;
    let row = rig.row(chat.id).await?;
    let (status, listed) = rig.ask(Method::GET, CHANNELS, Value::Null).await?;
    assert_eq!(status, StatusCode::OK);
    same_channel(&listed[0], &answered(&row, false, Value::Null))?;
    let (status, answer) = rig.ask(Method::DELETE, &path(&chat), Value::Null).await?;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(rig.row(chat.id).await?, Value::Null);
    assert_eq!(rig.platform.drain(), []);
    Ok(())
}
