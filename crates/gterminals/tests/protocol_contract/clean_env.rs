use anyhow::Result;
use serde_json::json;
use tokio::io::duplex;

use super::{ControlClient, hello_reply, json_fixture, reply, scripted_host, spawn_request};

#[tokio::test]
async fn clean_env_spawn_is_never_sent_to_an_older_host() -> Result<()> {
    let (client, server) = duplex(4096);
    let host = scripted_host(
        server,
        vec![
            reply(hello_reply(1)),
            reply(json_fixture("control_spawn_prepared.json")?),
        ],
    );
    let mut client = ControlClient::new(client);
    client.hello("fixture-token").await?;
    let mut request = spawn_request();
    request.clear_env = true;
    let result = client.spawn(&request).await;
    drop(client);
    let requests = host.await??;

    assert_eq!(requests.len(), 1, "legacy host received a spawn request");
    assert_eq!(requests[0]["method"], "hello");
    assert_eq!(
        result
            .expect_err("legacy host must refuse the opt-in")
            .to_string(),
        "host does not support clean spawn environments"
    );
    Ok(())
}

#[tokio::test]
async fn clean_env_spawn_requires_the_capability_again_after_reconnect() -> Result<()> {
    let mut request = spawn_request();
    request.clear_env = true;
    let (client, server) = duplex(4096);
    let mut capable = hello_reply(1);
    capable["capabilities"] = json!(["spawn_clear_env_v1"]);
    let new_host = scripted_host(
        server,
        vec![
            reply(capable),
            reply(json_fixture("control_spawn_prepared.json")?),
        ],
    );
    let mut client = ControlClient::new(client);
    let first_hello = client.hello("fixture-token").await?;
    let first = client.spawn(&request).await?;
    drop(client);
    let first_requests = new_host.await??;
    assert_eq!(first.host_terminal_id, "ht-1");
    assert_eq!(first_requests.len(), 2);
    assert_eq!(first_requests[1]["method"], "spawn");
    assert_eq!(first_requests[1]["clear_env"], true);

    let (client, server) = duplex(4096);
    let old_host = scripted_host(
        server,
        vec![
            reply(hello_reply(1)),
            reply(json_fixture("control_spawn_prepared.json")?),
        ],
    );
    let mut client = ControlClient::new(client);
    let later_hello = client.hello("fixture-token").await?;
    assert_eq!(later_hello.host_epoch, first_hello.host_epoch);
    let later = client.spawn(&request).await;
    drop(client);
    let later_requests = old_host.await??;

    assert_eq!(
        later_requests.len(),
        1,
        "reconnected host received a spawn request"
    );
    assert_eq!(later_requests[0]["method"], "hello");
    assert_eq!(
        later
            .expect_err("capability must be negotiated again")
            .to_string(),
        "host does not support clean spawn environments"
    );
    Ok(())
}
