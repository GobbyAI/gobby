use std::sync::Arc;

use gobby_agents::effects::{
    CheckoutQuery, CheckoutRead, CheckoutReadReply, DeliveryStage, EffectFailure, MachineEffects,
};
use gobby_core::bootstrap::parse_hub_database_bootstrap;
use gobby_daemon::{agent_effects::AgentEffects, nodes::channel::run_client, state::NodeServices};

use super::*;

const ROOT: &str = "/srv/fixture";
const NESTED_CWD: &str = "/srv/fixture/src";
const FILE: &str = "/srv/fixture/src/lib.rs";
const CHECKOUT_WIRE_VERSION: u64 = 7;

fn sender(hub: &ChannelHub) -> AgentEffects {
    AgentEffects::new(
        hub._home.path().to_owned(),
        Some(Arc::clone(&hub.nodes)),
        Arc::clone(&hub.nodes.db),
    )
}

#[tokio::test]
async fn authenticated_checkout_channel_refuses_unbound_working_directory() -> Result<()> {
    channel_database(async |db| {
        let timing = channel_timing();
        let hub = channel_hub(db, timing).await?;
        let home = tempfile::tempdir()?;
        let bootstrap_path =
            write_bootstrap(home.path(), &format!("http://{}", hub.addr), None, None);
        let bootstrap = parse_hub_database_bootstrap(&std::fs::read_to_string(&bootstrap_path)?)?
            .context("node bootstrap")?;
        let (node, _claim) = NodeServices::prepare(&bootstrap, &bootstrap_path, home.path())?
            .context("node services")?;

        let checkout = tempfile::tempdir()?;
        let root = checkout.path().canonicalize()?;
        std::fs::create_dir(root.join(".gobby"))?;
        std::fs::write(
            root.join(".gobby/project.json"),
            serde_json::to_vec(&json!({"id": Uuid::new_v4()}))?,
        )?;
        let file = root.join("fixture.txt");
        std::fs::write(&file, b"synthetic unbound content")?;
        let effects = sender(&hub);
        let check = timeout(TIMEOUT, async {
            let mut poll = tokio::time::interval(Duration::from_millis(5));
            while !hub.nodes.registry.is_connected(db.machine) {
                poll.tick().await;
            }
            effects
                .checkout_read(
                    db.machine,
                    CheckoutRead {
                        cwd: root.to_str().context("checkout path")?.into(),
                        query: CheckoutQuery::Files {
                            paths: vec![file.to_str().context("file path")?.into()],
                            read_limit: Some(128),
                        },
                    },
                )
                .await
                .err()
                .context("unbound checkout should refuse the read")
        });
        let failure = tokio::select! {
            () = run_client(node, timing) => anyhow::bail!("node exited before checkout refusal"),
            result = check => result.context("authenticated node channel and checkout reply")??,
        };
        assert_eq!(failure.code, "outside");
        assert_eq!(failure.stage, Some(DeliveryStage::None));
        Ok(())
    })
    .await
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
    assert_eq!(frame["v"], CHECKOUT_WIRE_VERSION);
    assert_eq!(frame["command"], "checkout.read");
    assert_eq!(
        frame["payload"],
        json!({"cwd": ROOT, "query": expected_query})
    );
    let answer = json!({
        "type": "reply", "v": CHECKOUT_WIRE_VERSION, "request_id": frame["request_id"],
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

async fn pending_git(
    hub: &ChannelHub,
    db: &ChannelDb,
    peer: &mut ChannelPeer,
    timeout_ms: u64,
) -> Result<(JoinHandle<Result<CheckoutReadReply, EffectFailure>>, Value)> {
    let effects = sender(hub);
    let machine = db.machine;
    let mut read = tokio::spawn(async move {
        effects
            .checkout_read(
                machine,
                CheckoutRead {
                    cwd: NESTED_CWD.into(),
                    query: CheckoutQuery::Git {
                        args: vec!["rev-parse".into(), "--show-toplevel".into()],
                        stdin: None,
                        timeout_ms,
                    },
                },
            )
            .await
    });
    let frame = tokio::select! {
        result = &mut read => anyhow::bail!("Git read completed before sending: {:?}", result?),
        frame = command_frame(peer) => frame,
    };
    assert_eq!(frame["payload"]["cwd"], NESTED_CWD);
    assert_eq!(frame["payload"]["query"]["timeout_ms"], timeout_ms);
    Ok((read, frame))
}

fn success(frame: &Value, result: Value) -> Message {
    Message::Text(
        json!({
            "type": "reply", "v": CONTRACT_VERSION, "request_id": frame["request_id"],
            "ok": true, "result": result,
        })
        .to_string()
        .into(),
    )
}

fn git_result(root: &str) -> Value {
    json!({
        "root": root, "project_id": Uuid::new_v4(), "home": "/srv", "temp_dir": "/tmp",
        "files": null,
        "git": {"exit_code": 0, "timed_out": false, "stdout": "", "stderr": "", "truncated": false},
    })
}

#[tokio::test]
async fn checkout_read_effect_refuses_a_previous_version_reply() -> Result<()> {
    channel_database(async |db| {
        let (hub, mut peer) = live(db).await?;
        let (read, frame) = pending_git(&hub, db, &mut peer, 2_000).await?;
        let result = git_result(ROOT);
        let old = json!({
            "type": "reply", "v": CHECKOUT_WIRE_VERSION - 1, "request_id": frame["request_id"],
            "ok": true, "result": result,
        });
        peer.send(Message::Text(old.to_string().into())).await?;
        let failure = timeout(TIMEOUT, read)
            .await??
            .expect_err("checkout transport accepted a previous-version reply");
        assert_eq!(failure.code, "invalid_reply");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn checkout_read_effect_preserves_the_node_refusal_code() -> Result<()> {
    channel_database(async |db| {
        let (hub, mut peer) = live(db).await?;
        let (read, frame) = pending_git(&hub, db, &mut peer, 2_000).await?;
        let mut answer = reply(&frame);
        answer["error"]["code"] = json!("outside");
        peer.send(Message::Text(answer.to_string().into())).await?;
        let failure = timeout(TIMEOUT, read)
            .await??
            .expect_err("node refusal lost");
        assert_eq!(failure.code, "outside");
        assert_eq!(failure.stage, Some(DeliveryStage::None));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn checkout_read_effect_gives_git_reply_time_and_reports_disconnect() -> Result<()> {
    channel_database(async |db| {
        let (hub, mut peer) = live(db).await?;
        let (mut read, frame) = pending_git(&hub, db, &mut peer, 100).await?;
        assert!(
            timeout(Duration::from_millis(200), &mut read)
                .await
                .is_err()
        );
        peer.send(success(&frame, git_result(ROOT))).await?;
        assert!(timeout(TIMEOUT, read).await??.is_ok());

        let (read, _) = pending_git(&hub, db, &mut peer, 100).await?;
        let failure = timeout(Duration::from_secs(2), read)
            .await??
            .expect_err("unanswered Git read succeeded");
        assert_eq!(failure.code, "node_timeout");

        let (read, _) = pending_git(&hub, db, &mut peer, 2_000).await?;
        peer.close(None).await?;
        let failure = timeout(TIMEOUT, read)
            .await??
            .expect_err("node disconnected");
        assert_eq!(failure.code, "channel_closed");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn checkout_read_effect_refuses_wrong_shape_and_unrelated_root() -> Result<()> {
    channel_database(async |db| {
        let (hub, mut peer) = live(db).await?;
        let mut files = git_result(ROOT);
        files["files"] = json!([]);
        files["git"] = Value::Null;
        for result in [json!({}), files, git_result("/srv/other")] {
            let (read, frame) = pending_git(&hub, db, &mut peer, 2_000).await?;
            peer.send(success(&frame, result)).await?;
            let failure = timeout(TIMEOUT, read)
                .await??
                .expect_err("unexpected reply accepted");
            assert_eq!(failure.code, "invalid_reply");
        }
        let effects = sender(&hub);
        let mut wrong_path = git_result(ROOT);
        wrong_path["git"] = Value::Null;
        wrong_path["files"] = json!([{
            "path": "/srv/fixture/wrong.rs", "resolved": "/srv/fixture/wrong.rs", "kind": "missing",
            "checkout_root": ROOT, "git_common_dir": "/srv/fixture/.git", "project_root": ROOT,
            "project_id": wrong_path["project_id"], "data": null, "truncated": false,
        }]);
        for result in [git_result(ROOT), wrong_path] {
            let read = effects.checkout_read(
                db.machine,
                CheckoutRead {
                    cwd: ROOT.into(),
                    query: CheckoutQuery::Files {
                        paths: vec![FILE.into()],
                        read_limit: None,
                    },
                },
            );
            tokio::pin!(read);
            let frame = tokio::select! {
                result = &mut read => anyhow::bail!("files read completed before sending: {result:?}"),
                frame = command_frame(&mut peer) => frame,
            };
            peer.send(success(&frame, result)).await?;
            let failure = timeout(TIMEOUT, read)
                .await?
                .expect_err("files query accepted an unrelated reply");
            assert_eq!(failure.code, "invalid_reply");
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn checkout_read_effect_refuses_invalid_limits_without_sending() -> Result<()> {
    channel_database(async |db| {
        let (hub, mut peer) = live(db).await?;
        let effects = sender(&hub);
        for query in [
            CheckoutQuery::Files {
                paths: vec![FILE.into(); 1_001],
                read_limit: None,
            },
            CheckoutQuery::Files {
                paths: vec![FILE.into()],
                read_limit: Some(8_388_609),
            },
            CheckoutQuery::Git {
                args: vec!["rev-parse".into(), "--show-toplevel".into()],
                stdin: None,
                timeout_ms: 0,
            },
            CheckoutQuery::Git {
                args: vec!["rev-parse".into(), "--show-toplevel".into()],
                stdin: None,
                timeout_ms: 600_001,
            },
        ] {
            let read = effects.checkout_read(
                db.machine,
                CheckoutRead {
                    cwd: ROOT.into(),
                    query,
                },
            );
            tokio::pin!(read);
            let result = tokio::select! {
                result = &mut read => result,
                _ = command_frame(&mut peer) => anyhow::bail!("invalid limits sent a frame"),
            };
            let failure = result.expect_err("invalid limits accepted");
            assert_eq!(failure.code, "invalid_payload");
        }
        no_frame(&mut peer).await;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn checkout_read_effect_refuses_oversized_and_invalid_content() -> Result<()> {
    channel_database(async |db| {
        let (hub, mut peer) = live(db).await?;
        let effects = sender(&hub);
        let project = Uuid::new_v4();
        for (description, data) in [("oversized data", "YWJjZA=="), ("invalid base64", "%%%%")] {
            let read = effects.checkout_read(
                db.machine,
                CheckoutRead {
                    cwd: ROOT.into(),
                    query: CheckoutQuery::Files {
                        paths: vec![FILE.into()],
                        read_limit: Some(3),
                    },
                },
            );
            tokio::pin!(read);
            let frame = tokio::select! {
                result = &mut read => anyhow::bail!("files read completed before sending: {result:?}"),
                frame = command_frame(&mut peer) => frame,
            };
            let result = json!({
                "root": ROOT, "project_id": project, "home": "/srv", "temp_dir": "/tmp",
                "files": [{
                    "path": FILE, "resolved": FILE, "kind": "file", "checkout_root": ROOT,
                    "git_common_dir": "/srv/fixture/.git", "project_root": ROOT,
                    "project_id": project, "data": data, "truncated": false,
                }], "git": null,
            });
            peer.send(success(&frame, result)).await?;
            let failure = timeout(TIMEOUT, read)
                .await?
                .expect_err(description);
            assert_eq!(failure.code, "invalid_reply");
        }
        Ok(())
    })
    .await
}
