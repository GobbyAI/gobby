use std::sync::Arc;

use gobby_agents::effects::{CheckoutQuery, CheckoutRead, CheckoutReadReply, MachineEffects};
use gobby_daemon::agent_effects::AgentEffects;

use super::*;

const ROOT: &str = "/srv/fixture";
const FILE: &str = "/srv/fixture/src/lib.rs";

fn sender(hub: &ChannelHub) -> AgentEffects {
    AgentEffects::new(
        hub._home.path().to_owned(),
        Some(Arc::clone(&hub.nodes)),
        Arc::clone(&hub.nodes.db),
    )
}

async fn checkout_exchange(
    db: &ChannelDb,
    effects: &AgentEffects,
    peer: &mut ChannelPeer,
    query: CheckoutQuery,
    expected_query: Value,
    result: Value,
) -> Result<CheckoutReadReply> {
    let read = effects.checkout_read(
        db.machine,
        CheckoutRead {
            cwd: ROOT.into(),
            query,
        },
    );
    tokio::pin!(read);
    let frame = tokio::select! {
        result = &mut read => anyhow::bail!("checkout.read completed before sending: {result:?}"),
        frame = command_frame(peer) => frame,
    };
    assert_eq!(frame["type"], "command");
    assert_eq!(frame["v"], CONTRACT_VERSION);
    assert_eq!(frame["command"], "checkout.read");
    assert_eq!(
        frame["payload"],
        json!({"cwd": ROOT, "query": expected_query})
    );
    let answer = json!({
        "type": "reply", "v": CONTRACT_VERSION, "request_id": frame["request_id"],
        "ok": true, "result": result,
    });
    peer.send(Message::Text(answer.to_string().into())).await?;
    timeout(TIMEOUT, read)
        .await?
        .map_err(|failure| anyhow::anyhow!("checkout.read failed: {failure:?}"))
}

#[tokio::test]
async fn checkout_read_effect_returns_file_facts_from_the_selected_node() -> Result<()> {
    channel_database(async |db| {
        let (hub, mut peer) = live(db).await?;
        let project = Uuid::new_v4().to_string();
        let answer = checkout_exchange(
            db,
            &sender(&hub),
            &mut peer,
            CheckoutQuery::Files {
                paths: vec![FILE.into()],
                read_limit: Some(3),
            },
            json!({"kind": "files", "paths": [FILE], "read_limit": 3}),
            json!({
                "root": ROOT, "project_id": project, "home": "/srv", "temp_dir": "/tmp",
                "files": [{
                    "path": FILE, "resolved": FILE, "kind": "file", "checkout_root": ROOT,
                    "git_common_dir": "/srv/fixture/.git", "project_root": ROOT,
                    "project_id": project, "data": "YWJj", "truncated": true,
                }], "git": null,
            }),
        )
        .await?;
        assert_eq!(answer.root, ROOT);
        assert_eq!(answer.project_id, project);
        let files = answer.files.context("missing file facts")?;
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].resolved, FILE);
        assert_eq!(files[0].data.as_deref(), Some("YWJj"));
        assert!(files[0].truncated);
        assert!(answer.git.is_none());
        Ok(())
    })
    .await
}

#[tokio::test]
async fn checkout_read_effect_preserves_git_limits_and_results() -> Result<()> {
    channel_database(async |db| {
        let (hub, mut peer) = live(db).await?;
        let answer = checkout_exchange(
            db,
            &sender(&hub),
            &mut peer,
            CheckoutQuery::Git {
                args: vec!["rev-parse".into(), "--show-toplevel".into()],
                stdin: None,
                timeout_ms: 2_000,
            },
            json!({"kind": "git", "args": ["rev-parse", "--show-toplevel"], "stdin": null, "timeout_ms": 2_000}),
            json!({
                "root": ROOT, "project_id": Uuid::new_v4(), "home": "/srv", "temp_dir": "/tmp",
                "files": null,
                "git": {"exit_code": 0, "timed_out": false, "stdout": "YWJjCg==", "stderr": "", "truncated": false},
            }),
        )
        .await?;
        assert!(answer.files.is_none());
        let git = answer.git.context("missing git result")?;
        assert_eq!(git.exit_code, Some(0));
        assert_eq!(git.stdout, "YWJjCg==");
        assert!(!git.timed_out);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn checkout_read_effect_does_not_fall_back_to_another_node() -> Result<()> {
    channel_database(async |db| {
        let (hub, mut peer) = live(db).await?;
        let result = sender(&hub)
            .checkout_read(
                Uuid::new_v4(),
                CheckoutRead {
                    cwd: ROOT.into(),
                    query: CheckoutQuery::Files {
                        paths: vec![FILE.into()],
                        read_limit: None,
                    },
                },
            )
            .await;
        let failure = result.expect_err("unconnected target accepted");
        assert_eq!(failure.code, "node_offline");
        no_frame(&mut peer).await;
        Ok(())
    })
    .await
}
