//! How channels, their secret names and their credentials stay apart.

use anyhow::{Context, Result};
use axum::http::{Method, StatusCode};
use gobby_comms::model::ChannelConfig;
use serde_json::{Value, json};

use super::channel_fixtures::{CHANNELS, ChannelRig, PRIVATE};
use super::report;

const MASK: &str = "********";
const SHARED_ON_ADD: &str =
    "Another channel uses the same stored secret. Choose a different channel name.";
const SHARED_ON_UPDATE: &str = "Another channel uses the same stored secret. Give this channel a \
                                new name in the same request.";

fn slack(name: &str, token: &str) -> Value {
    json!({"channel_type": "slack", "name": name, "config": {}, "secrets": {"bot_token": token}})
}

/// The insert fails after the secrets are written. Python keeps them, and so overwrites a
/// secret that already has the name.
#[tokio::test]
async fn a_failed_insert_stores_no_secret_and_overwrites_none() -> Result<()> {
    let rig = ChannelRig::open().await?;
    rig.stored("taken", "sms", json!({})).await?;
    rig.set_secret("COMMS_SLACK_BOT_TOKEN_TAKEN", "older-value")
        .await?;
    let before = rig.everything().await?;
    let mut body = slack("taken", PRIVATE);
    body["secrets"]["signing_secret"] = json!(PRIVATE);
    let tool = rig.tool(rig.admin, "add_channel", body.clone()).await?;
    let route = rig.ask(Method::POST, CHANNELS, body).await?;
    assert_eq!(rig.everything().await?, before);
    assert_eq!(
        tool,
        json!({"success": false, "error": "A channel with this name already exists"})
    );
    assert_eq!(
        route,
        (
            StatusCode::BAD_REQUEST,
            json!({"detail": "Invalid channel configuration"})
        )
    );
    Ok(())
}

#[tokio::test]
async fn a_second_channel_cannot_take_the_secret_name_of_the_first() -> Result<()> {
    let rig = ChannelRig::open().await?;
    let first = rig
        .tool(rig.admin, "add_channel", slack("ops-a", "first-value"))
        .await?;
    let first = first["channel_id"].as_str().context("the first channel")?;
    let first = first.parse()?;
    let mut wrong = Vec::new();
    for renamed in [false, true] {
        if renamed {
            // The renamed channel still uses the secret of its old name.
            let path = format!("{CHANNELS}/{first}");
            let answer = rig
                .ask(Method::PUT, &path, json!({"name": "ops-renamed"}))
                .await?;
            assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
        }
        let before = rig.everything().await?;
        for name in ["ops.a", "OPS A"] {
            let tool = rig
                .tool(rig.admin, "add_channel", slack(name, PRIVATE))
                .await?;
            if tool != json!({"success": false, "error": SHARED_ON_ADD}) {
                wrong.push(format!("{name}, renamed {renamed}: {tool}"));
            }
            let (status, answer) = rig
                .ask(Method::POST, CHANNELS, slack(name, PRIVATE))
                .await?;
            if status != StatusCode::BAD_REQUEST
                || answer != json!({"detail": "Invalid channel configuration"})
            {
                wrong.push(format!("{name}, renamed {renamed}: {status} {answer}"));
            }
        }
        if rig.everything().await? != before {
            wrong.push(format!("renamed {renamed}: a refused add changed the hub"));
        }
        let row = rig.row(first).await?;
        let value = rig.resolved(&row, "bot_token").await?;
        if value.as_deref() != Some("first-value") {
            wrong.push(format!("renamed {renamed}: the first secret changed"));
        }
    }
    report(&wrong);
    Ok(())
}

/// Both adds wait for the shared lock, so they overlap for certain.
#[tokio::test]
async fn two_adds_at_once_with_one_secret_name_store_exactly_one() -> Result<()> {
    let rig = ChannelRig::open().await?;
    let holder = rig.hold_changes().await?;
    let (first, second, waited) = tokio::join!(
        rig.tool(rig.admin, "add_channel", slack("ops-a", "value of ops-a")),
        rig.tool(rig.admin, "add_channel", slack("ops.a", "value of ops.a")),
        async {
            let waited = rig.waiting(2).await;
            holder.batch_execute("COMMIT").await?;
            waited
        }
    );
    waited?;
    let answers = [first?, second?];
    let refusal = json!({"success": false, "error": SHARED_ON_ADD});
    let refused = answers.iter().filter(|answer| **answer == refusal).count();
    assert_eq!(refused, 1, "{answers:?}");
    let everything = rig.everything().await?;
    let rows = everything[0].as_array().context("the stored channel")?;
    let [row] = &rows[..] else {
        panic!("{} channels are stored", rows.len());
    };
    let name = row["name"].as_str().unwrap_or_default();
    assert_eq!(
        rig.resolved(row, "bot_token").await?,
        Some(format!("value of {name}"))
    );
    Ok(())
}

/// Python can leave two channels on one secret. They keep working, and a request that would
/// change the shared value is refused.
#[tokio::test]
async fn channels_that_already_share_a_secret_keep_working() -> Result<()> {
    let rig = ChannelRig::open().await?;
    rig.set_secret("COMMS_SLACK_BOT_TOKEN_OPS_A", "shared-value")
        .await?;
    let reference = json!({"bot_token": "$secret:COMMS_SLACK_BOT_TOKEN_OPS_A"});
    let first = rig.active("ops-a", "slack", reference.clone()).await?;
    let second = rig.active("ops.a", "slack", reference.clone()).await?;
    let (status, listed) = rig.ask(Method::GET, CHANNELS, Value::Null).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed.as_array().map(Vec::len), Some(2), "{listed}");

    let (status, answer) = rig
        .put(&first, json!({"config": {"note": "plain"}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert!(rig.runtime.is_active("ops-a"));

    let before = rig.everything().await?;
    let secret = json!({"secrets": {"bot_token": PRIVATE}});
    let answer = rig.put(&first, secret).await?;
    let refusal = json!({"detail": SHARED_ON_UPDATE});
    assert_eq!(answer, (StatusCode::CONFLICT, refusal));
    assert_eq!(rig.everything().await?, before);

    let renamed = json!({"name": "ops-new", "secrets": {"bot_token": "new-value"}});
    let (status, answer) = rig.put(&first, renamed).await?;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let row = rig.row(first.id).await?;
    assert_eq!(
        rig.resolved(&row, "bot_token").await?.as_deref(),
        Some("new-value")
    );
    let row = rig.row(second.id).await?;
    assert_eq!(
        rig.resolved(&row, "bot_token").await?.as_deref(),
        Some("shared-value")
    );

    // The other channel is now the only user of the old name.
    let secret = json!({"secrets": {"bot_token": "later-value"}});
    let (status, answer) = rig.put(&second, secret).await?;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(
        rig.resolved(&row, "bot_token").await?.as_deref(),
        Some("later-value")
    );
    Ok(())
}

/// The web page reads a channel, edits it and sends the configuration back.
#[tokio::test]
async fn a_plain_credential_is_masked_and_survives_the_round_trip() -> Result<()> {
    let rig = ChannelRig::open().await?;
    let config = json!({"bot_token": PRIVATE, "proxy_url": "$secret:FIXTURE_PROXY",
                        "allow_from": ["7"]});
    let channel = rig.stored("plain", "telegram", config.clone()).await?;
    rig.execute(&format!(
        "UPDATE comms_channels SET webhook_secret = '{PRIVATE}' WHERE id = '{}'",
        channel.id
    ))
    .await?;
    let (status, listed) = rig.ask(Method::GET, CHANNELS, Value::Null).await?;
    assert_eq!(status, StatusCode::OK);
    let masked = json!({"bot_token": MASK, "proxy_url": "$secret:FIXTURE_PROXY",
                        "allow_from": ["7"]});
    assert_eq!(listed[0]["config_json"], masked);
    assert!(listed[0].get("webhook_secret").is_none());

    let mut wrong = Vec::new();
    for (case, sent) in [
        ("the same configuration", masked.clone()),
        ("without the credentials", json!({"allow_from": ["7"]})),
    ] {
        let (status, answer) = rig.put(&channel, json!({"config": sent})).await?;
        if status != StatusCode::OK || answer["config_json"] != masked {
            wrong.push(format!("{case}: {status} {}", answer["config_json"]));
        }
        let row = rig.row(channel.id).await?;
        if row["config_json"] != config || row["webhook_secret"] != PRIVATE {
            wrong.push(format!("{case}: the stored credentials changed"));
        }
        if answer.to_string().contains(PRIVATE) {
            wrong.push(format!("{case}: the answer carries a plain credential"));
        }
    }
    report(&wrong);
    Ok(())
}

#[tokio::test]
async fn an_optional_credential_can_be_cleared() -> Result<()> {
    let rig = ChannelRig::open().await?;
    rig.set_secret("FIXTURE_PROXY", "proxy-value").await?;
    let config = json!({"bot_token": "$secret:FIXTURE_TOKEN",
                        "proxy_url": "$secret:FIXTURE_PROXY"});
    let mut wrong = Vec::new();
    for (name, blank) in [("clear-null", Value::Null), ("clear-empty", json!(""))] {
        let channel = rig.active(name, "telegram", config.clone()).await?;
        let sent = json!({"config": {"proxy_url": blank}});
        let (status, answer) = rig.put(&channel, sent).await?;
        let kept = json!({"bot_token": "$secret:FIXTURE_TOKEN"});
        let connected = rig.platform.connected(channel.id);
        let connected = connected.map(|channel| Value::Object(channel.config_json));
        if status != StatusCode::OK
            || rig.row(channel.id).await?["config_json"] != kept
            || connected != Some(kept)
        {
            wrong.push(format!("{name}: {status} {answer}"));
        }
    }
    let secret = rig.secrets.secret("FIXTURE_PROXY").await?;
    assert_eq!(secret.as_deref(), Some("proxy-value"));
    report(&wrong);
    Ok(())
}

/// Every refused credential change answers a fixed 400 and changes nothing.
#[tokio::test]
async fn a_required_or_masked_or_default_credential_change_is_refused() -> Result<()> {
    const REQUIRED: &str = "This credential is required for the channel";
    const DEFAULT: &str = "This change would start using a default credential";
    let rig = ChannelRig::open().await?;
    for name in ["DISCORD_BOT_TOKEN", "EMAIL_PASSWORD"] {
        rig.set_secret(name, PRIVATE).await?;
    }
    let reference = |keys: &[&str]| {
        let mut config = json!({"imap_host": "mail.fixture.test"});
        for key in keys {
            config[*key] = json!(format!("$secret:FIXTURE_{}", key.to_uppercase()));
        }
        config
    };
    let slack = reference(&["bot_token", "signing_secret"]);
    let teams = reference(&["app_id", "app_password"]);
    let password = reference(&["password"]);
    let oauth_keys = [
        "oauth2_client_id",
        "oauth2_client_secret",
        "oauth2_refresh_token",
    ];
    let mut oauth = reference(&oauth_keys);
    oauth["auth_method"] = json!("oauth2");
    let clear = |key: &str| json!({"config": {key: ""}});
    let clear_oauth = |key: &str| json!({"config": {"auth_method": "oauth2", key: null}});
    let mut cases: Vec<(&str, &Value, Value, &str)> = vec![
        ("slack", &slack, clear("bot_token"), REQUIRED),
        ("slack", &slack, clear("signing_secret"), REQUIRED),
        ("teams", &teams, clear("app_id"), REQUIRED),
        ("teams", &teams, clear("app_password"), REQUIRED),
        ("email", &password, clear("password"), REQUIRED),
        // Leaving OAuth without a password would send the default one to this mail server.
        (
            "email",
            &oauth,
            json!({"config": {"auth_method": "password"}}),
            DEFAULT,
        ),
        // The mask stands for a stored value, and there is none.
        (
            "email",
            &oauth,
            json!({"config": {"auth_method": "oauth2", "password": MASK}}),
            "A masked credential cannot be stored",
        ),
        (
            "slack",
            &slack,
            json!({"config": {"bot_token": ""}, "secrets": {"bot_token": PRIVATE}}),
            "A credential cannot be cleared and set in one request",
        ),
    ];
    let (sms, token) = (reference(&["auth_token"]), reference(&["bot_token"]));
    cases.push(("sms", &sms, clear("auth_token"), REQUIRED));
    cases.push(("discord", &token, clear("bot_token"), REQUIRED));
    cases.push(("telegram", &token, clear("bot_token"), REQUIRED));
    for key in oauth_keys {
        cases.push(("email", &oauth, clear_oauth(key), REQUIRED));
    }
    let mut wrong = Vec::new();
    for (index, (channel_type, config, sent, error)) in cases.into_iter().enumerate() {
        let name = format!("refused-{index}");
        let channel: ChannelConfig = rig.active(&name, channel_type, config.clone()).await?;
        let before = rig.everything().await?;
        let answer = rig.put(&channel, sent.clone()).await?;
        if answer != (StatusCode::BAD_REQUEST, json!({"detail": error})) {
            wrong.push(format!(
                "{channel_type} {sent}: expected {error}, got {answer:?}"
            ));
        }
        if rig.everything().await? != before || !rig.platform.drain().is_empty() {
            wrong.push(format!("{channel_type} {sent}: something changed"));
        }
    }
    report(&wrong);
    Ok(())
}

/// An operator may use a default secret or a reference, unlike the tool's callers.
#[tokio::test]
async fn an_operator_keeps_references_and_defaults() -> Result<()> {
    let rig = ChannelRig::open().await?;
    rig.set_secret("DISCORD_BOT_TOKEN", "default-value").await?;
    let mut wrong = Vec::new();
    for (name, config) in [
        ("default-token", json!({})),
        (
            "named-token",
            json!({"bot_token": "$secret:DISCORD_BOT_TOKEN"}),
        ),
    ] {
        let body = json!({"channel_type": "discord", "name": name, "config": config});
        let (status, answer) = rig.ask(Method::POST, CHANNELS, body).await?;
        if status != StatusCode::OK || answer["active"] != true || answer["config_json"] != config {
            wrong.push(format!("{name}: {status} {answer}"));
            continue;
        }
        // A channel that already uses the default goes on using it through another change.
        let id = answer["id"].as_str().unwrap_or_default();
        let path = format!("{CHANNELS}/{id}");
        let (status, answer) = rig
            .ask(
                Method::PUT,
                &path,
                json!({"name": format!("{name}-renamed")}),
            )
            .await?;
        if status != StatusCode::OK || answer["active"] != true {
            wrong.push(format!("{name}: rename answered {status} {answer}"));
        }
    }
    report(&wrong);
    Ok(())
}
