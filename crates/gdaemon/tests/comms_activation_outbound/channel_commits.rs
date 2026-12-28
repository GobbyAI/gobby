//! `set_channel_project` when the outcome of its COMMIT is unknown to the daemon.

use anyhow::{Context, Result};
use gobby_comms::model::ChannelConfig;
use gobby_comms::runtime::RetryPolicy;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use super::channel_fixtures::{ChannelRig, Seen};

fn contains(bytes: &[u8], text: &str) -> bool {
    let text = text.as_bytes();
    bytes.windows(text.len()).any(|window| window == text)
}

/// Relays one connection until the server has answered the COMMIT of a changed channel. That
/// answer is lost with the connection.
async fn relay(mut client: TcpStream, mut server: TcpStream) -> std::io::Result<()> {
    let (mut asked, mut answered) = (vec![0; 65536], vec![0; 65536]);
    let mut changed = false;
    loop {
        tokio::select! {
            read = client.read(&mut asked) => {
                let asked = &asked[..read?];
                if asked.is_empty() {
                    return Ok(());
                }
                server.write_all(asked).await?;
                changed |= contains(asked, "UPDATE comms_channels");
                if changed && contains(asked, "COMMIT") {
                    server.read_exact(&mut answered[..1]).await?;
                    return Ok(());
                }
            }
            read = server.read(&mut answered) => {
                let answered = &answered[..read?];
                if answered.is_empty() {
                    return Ok(());
                }
                client.write_all(answered).await?;
            }
        }
    }
}

/// A rig whose daemon never hears that a changed channel was committed.
async fn deaf_rig() -> Result<ChannelRig> {
    let database = crate::fixture_database::ready_database().context("isolated A8 hub")?;
    let config: tokio_postgres::Config = database.url().parse()?;
    let port = *config.get_ports().first().context("the hub's port")?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let through = format!(":{}/", listener.local_addr()?.port());
    let url = database.url().replacen(&format!(":{port}/"), &through, 1);
    anyhow::ensure!(url != database.url(), "the relay is not in the address");
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let Ok(server) = TcpStream::connect(("127.0.0.1", port)).await else {
                return;
            };
            tokio::spawn(relay(client, server));
        }
    });
    ChannelRig::through(database, &url, RetryPolicy::default().base).await
}

/// Asks for the project change, and answers the tool's answer and what the platform saw.
async fn set_project(rig: &ChannelRig, channel: &ChannelConfig) -> Result<(Value, Vec<Seen>)> {
    let arguments = json!({"channel": channel.name, "project": rig.project});
    let answer = rig
        .tool(rig.admin, "set_channel_project", arguments)
        .await?;
    Ok((answer, rig.platform.drain()))
}

fn failed() -> Value {
    json!({"success": false, "error": "The channel request failed"})
}

/// The change is stored but the daemon cannot know it, so it answers the failure and connects
/// what is stored.
#[tokio::test]
async fn a_project_change_with_a_lost_commit_answer_still_reaches_the_adapter() -> Result<()> {
    let rig = deaf_rig().await?;
    let channel = rig
        .active("commit-unheard", "slack", json!({"kept": 1}))
        .await?;
    let (answer, seen) = set_project(&rig, &channel).await?;
    assert_eq!(answer, failed());
    let changed = json!({"kept": 1, "responder": {"project_id": rig.project}});
    assert_eq!(rig.row(channel.id).await?["config_json"], changed);
    let [Seen::Disconnect(old), Seen::Connect(new)] = &seen[..] else {
        panic!("the adapter was not replaced once: {seen:?}");
    };
    assert_eq!((*old, new.id), (channel.id, channel.id));
    assert_eq!(Value::Object(new.config_json.clone()), changed);
    assert_eq!(rig.adapters(), [(channel.name, channel.id)]);
    Ok(())
}

/// The server refuses the COMMIT, so nothing changed for certain and the adapter stays as it is.
#[tokio::test]
async fn a_refused_project_change_leaves_the_running_adapter_alone() -> Result<()> {
    let rig = ChannelRig::open().await?;
    let channel = rig
        .active("commit-refused", "slack", json!({"kept": 1}))
        .await?;
    rig.change_schema(
        "CREATE FUNCTION synthetic_refuse() RETURNS trigger LANGUAGE plpgsql
         AS $$ BEGIN RAISE EXCEPTION 'synthetic refusal'; END $$;
         CREATE CONSTRAINT TRIGGER synthetic_refuse AFTER UPDATE ON comms_channels
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION synthetic_refuse();",
    )
    .await?;
    let (answer, seen) = set_project(&rig, &channel).await?;
    assert_eq!(answer, failed());
    assert_eq!(
        rig.row(channel.id).await?["config_json"],
        json!({"kept": 1})
    );
    assert_eq!(seen, []);
    assert_eq!(rig.adapters(), [(channel.name, channel.id)]);
    Ok(())
}

/// The server ends the connection during COMMIT and keeps nothing. The daemon cannot tell that
/// from a lost answer, and connects the unchanged row.
#[tokio::test]
async fn a_project_change_lost_during_commit_leaves_the_stored_adapter() -> Result<()> {
    let rig = ChannelRig::open().await?;
    let channel = rig
        .active("commit-undone", "slack", json!({"kept": 1}))
        .await?;
    rig.change_schema(
        "CREATE FUNCTION synthetic_lose_connection() RETURNS trigger LANGUAGE plpgsql
         SECURITY DEFINER AS $$ BEGIN
             PERFORM pg_terminate_backend(pg_backend_pid()); RETURN NULL;
         END $$;
         CREATE CONSTRAINT TRIGGER synthetic_lose_connection AFTER UPDATE ON comms_channels
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
         EXECUTE FUNCTION synthetic_lose_connection();",
    )
    .await?;
    let (answer, seen) = set_project(&rig, &channel).await?;
    assert_eq!(answer, failed());
    let kept = json!({"kept": 1});
    assert_eq!(rig.row(channel.id).await?["config_json"], kept);
    let [Seen::Disconnect(old), Seen::Connect(new)] = &seen[..] else {
        panic!("the adapter was not replaced once: {seen:?}");
    };
    assert_eq!((*old, new.id), (channel.id, channel.id));
    assert_eq!(Value::Object(new.config_json.clone()), kept);
    assert_eq!(rig.adapters(), [(channel.name, channel.id)]);
    Ok(())
}
