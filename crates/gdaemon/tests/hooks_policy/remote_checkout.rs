//! Checkout reads through the composed hook door, with an in-process node effects fixture.

use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow};
use gobby_agents::effects::{
    CheckoutQuery, CheckoutRead, CheckoutReadReply, CheckoutStatus, CheckoutStatusRequest,
    DeliveryStage, EffectFailure, EntryKind, FileEntry, GitResult, LocalRemoveOutcome,
    LocalWorkspaceRemove, MachineEffects, MergeOutcome, RemoveOutcome, WorkspaceMerge,
    WorkspaceRemove,
};
use gobby_core::family::Extensions;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_runtime::hook_extensions::{
    HookExtensionInputs, hook_extensions_with_watchdog,
};
use gobby_ingress::sessions::coordinator::SessionCoordinator;
use serde_json::json;
use uuid::Uuid;

use super::{
    AdapterExecutionPort, AdapterOutcome, ConfigEpoch, ContextParts, FamilyContext, FramePublisher,
    Frames, NativeToolsSlot, config_channel, lane_handles, seams_with_config, seed_project_rule,
    tool,
};
use crate::hook_execution::{
    Delivery, EXTERNAL, HUB, Hub, NODE, NODE_PROJECT, PROJECT, SESSION, uuid,
};

const ROOT: &str = "/srv/node-app";
const HOME: &str = "/srv/node-home";
const TEMP: &str = "/srv/node-temp";
const NESTED_ROOT: &str = "/srv/node-app/nested";
const NESTED_PROJECT: &str = "93000000-0000-0000-0000-000000000001";
const WORKTREE: &str = "/srv/node-home/worktrees/app/run";
const SHARED_SESSION: &str = "93000000-0000-0000-0000-000000000002";
const SHARED_EXTERNAL: &str = "node-checkout-shared-session";
const WORKTREE_BRANCH: &str = "fixture/node-worktree";

#[derive(Default)]
struct Node {
    requests: Mutex<Vec<(Uuid, CheckoutRead)>>,
    refuse: Option<&'static str>,
    refuse_git_only: bool,
    reported_checkout: Option<&'static str>,
    root: Option<&'static str>,
    linked_worktree: bool,
}

impl MachineEffects for Node {
    fn workspace_merge(
        &self,
        _: Uuid,
        _: WorkspaceMerge,
    ) -> BoxFut<'_, Result<MergeOutcome, EffectFailure>> {
        panic!("a hook read requested a workspace merge")
    }

    fn workspace_remove(
        &self,
        _: Uuid,
        _: WorkspaceRemove,
    ) -> BoxFut<'_, Result<RemoveOutcome, EffectFailure>> {
        panic!("a hook read requested a workspace removal")
    }

    fn checkout_status(
        &self,
        _: Uuid,
        _: CheckoutStatusRequest,
    ) -> BoxFut<'_, Result<CheckoutStatus, EffectFailure>> {
        panic!("a hook read requested checkout.status")
    }

    fn checkout_read(
        &self,
        machine: Uuid,
        request: CheckoutRead,
    ) -> BoxFut<'_, Result<CheckoutReadReply, EffectFailure>> {
        Box::pin(async move {
            self.requests
                .lock()
                .unwrap()
                .push((machine, request.clone()));
            if let Some(code) = self.refuse
                && (!self.refuse_git_only || matches!(&request.query, CheckoutQuery::Git { .. }))
            {
                return Err(EffectFailure {
                    code: code.to_owned(),
                    stage: Some(DeliveryStage::None),
                });
            }
            let root = self.root.unwrap_or(ROOT);
            let (files, git) = match request.query {
                CheckoutQuery::Files { paths, .. } => {
                    let files = paths
                        .into_iter()
                        .map(|path| {
                            file_fact(path, root, self.reported_checkout, self.linked_worktree)
                        })
                        .collect();
                    (Some(files), None)
                }
                CheckoutQuery::Git { .. } => (
                    None,
                    Some(GitResult {
                        exit_code: Some(0),
                        timed_out: false,
                        stdout: String::new(),
                        stderr: String::new(),
                        truncated: false,
                    }),
                ),
            };
            Ok(CheckoutReadReply {
                root: root.to_owned(),
                project_id: NODE_PROJECT.to_owned(),
                home: HOME.to_owned(),
                temp_dir: TEMP.to_owned(),
                files,
                git,
            })
        })
    }

    fn local_workspace_remove(&self, _: LocalWorkspaceRemove) -> BoxFut<'_, LocalRemoveOutcome> {
        panic!("a hook read requested a local workspace removal")
    }
}

fn file_fact(path: String, root: &str, reported_checkout: Option<&str>, linked: bool) -> FileEntry {
    let resolved = if path.starts_with('/') {
        path.clone()
    } else {
        format!("{root}/{}", path.trim_start_matches("./"))
    };
    let entry_root = if linked && Path::new(&resolved).starts_with(WORKTREE) {
        WORKTREE
    } else {
        root
    };
    let inside = Path::new(&resolved).starts_with(entry_root);
    let nested = Path::new(&resolved).starts_with(NESTED_ROOT);
    FileEntry {
        path,
        resolved,
        kind: if inside {
            EntryKind::File
        } else {
            EntryKind::Outside
        },
        checkout_root: inside.then(|| reported_checkout.unwrap_or(entry_root).to_owned()),
        git_common_dir: inside.then(|| "/srv/main-app/.git".to_owned()),
        project_root: inside.then(|| if nested { NESTED_ROOT } else { entry_root }.to_owned()),
        project_id: inside.then(|| if nested { NESTED_PROJECT } else { NODE_PROJECT }.to_owned()),
        data: None,
        truncated: false,
    }
}

fn deliver(hub: &Hub, node: Arc<Node>, delivery: Delivery) -> Result<AdapterOutcome> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(deliver_async(hub, node, delivery))
}

async fn deliver_async(hub: &Hub, node: Arc<Node>, delivery: Delivery) -> Result<AdapterOutcome> {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let mut extensions = Extensions::new();
    extensions.insert(node as Arc<dyn MachineEffects>);
    extensions.insert(lane_handles(
        &hub.pool,
        &hub.transcripts,
        &hub.home,
        uuid(HUB)?,
    ));
    let door = hook_extensions_with_watchdog(
        HookExtensionInputs {
            pool: Arc::clone(&hub.pool),
            hub: uuid(HUB)?,
            home: hub.home.clone(),
            user_home: Some(hub.home.clone()),
            environment: Vec::new(),
            observer: seams_with_config(hub, config.clone()).observer_host,
            tools: NativeToolsSlot::default(),
            coordinator: Arc::new(SessionCoordinator::default()),
        },
        &mut extensions,
        None,
    )
    .await;
    let context = FamilyContext::new(ContextParts {
        publisher: Arc::new(Frames::default()) as Arc<dyn FramePublisher>,
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::clone(&hub.pool)),
        config,
        home: hub.home.clone(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    door.bind(&context);
    let port = context
        .extension::<AdapterExecutionPort>()
        .context("composed hook door")?;
    port.0
        .execute(delivery.admitted())
        .await
        .map_err(|error| anyhow!("hook delivery: {error:?}"))
}

fn remote_shell(command: &str) -> Result<Delivery> {
    remote_tool("Bash", json!({"command": command}))
}

fn remote_tool(tool_name: &str, tool_input: serde_json::Value) -> Result<Delivery> {
    remote_tool_at(ROOT, SESSION, EXTERNAL, tool_name, tool_input)
}

fn remote_tool_at(
    cwd: &str,
    session: &str,
    external: &str,
    tool_name: &str,
    tool_input: serde_json::Value,
) -> Result<Delivery> {
    Ok(Delivery::claude(
        "pre-tool-use",
        EpochScope::Remote(uuid(NODE)?),
        json!({
            "session_id": external,
            "cwd": cwd,
            "machine_id": NODE,
            "hook_event_name": "PreToolUse",
            "tool_name": tool_name,
            "tool_input": tool_input,
        }),
    )
    // A node forwards its run's conversation. The hub cannot claim its local process.
    .agent_run()
    .header(session))
}

fn seed_worktree(
    hub: &Hub,
    machine: &str,
    project: &str,
    status: &str,
    owner: Option<&str>,
) -> Result<()> {
    let machine = uuid(machine)?;
    let project = uuid(project)?;
    let owner = owner.map(uuid).transpose()?;
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "INSERT INTO worktrees (id, project_id, machine_id, worktree_path, branch_name, status,
                                agent_session_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
        &[
            &Uuid::new_v4(),
            &project,
            &machine,
            &WORKTREE,
            &WORKTREE_BRANCH,
            &status,
            &owner,
        ],
    )?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let client = hub.pool.get().await?;
            let recorded = gobby_agents::checkout_reads::worktree_branch_owner(
                &client,
                project,
                machine,
                WORKTREE_BRANCH,
            )
            .await?;
            assert_eq!(recorded, Some(owner));
            Ok(())
        })
}

#[test]
fn remote_worktree_admits_its_session() -> Result<()> {
    assert_worktree_admitted(SESSION, EXTERNAL)
}

#[test]
fn remote_worktree_admits_a_session_sharing_the_checkout() -> Result<()> {
    assert_worktree_admitted(SHARED_SESSION, SHARED_EXTERNAL)
}

fn assert_worktree_admitted(session: &str, external: &str) -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, NODE, "claude", NODE_PROJECT)?;
    if session != SESSION {
        hub.session(session, external, NODE, "claude", NODE_PROJECT)?;
    }
    seed_worktree(&hub, NODE, NODE_PROJECT, "active", Some(SESSION))?;
    let node = Arc::new(Node {
        root: Some(WORKTREE),
        ..Node::default()
    });
    let delivery = remote_tool_at(
        WORKTREE,
        session,
        external,
        "Bash",
        json!({"command": "bash ./fixture.sh"}),
    )?;
    let outcome = deliver(&hub, Arc::clone(&node), delivery)?;
    let requests = node.requests.lock().unwrap();
    let machine = uuid(NODE)?;
    assert!(
        requests.iter().any(|(_, read)| matches!(
            &read.query, CheckoutQuery::Files { paths, .. } if !paths.is_empty()
        )),
        "session {session} never fetched its worktree path facts"
    );
    assert!(
        requests
            .iter()
            .all(|(owner, read)| *owner == machine && read.cwd == WORKTREE)
    );
    assert!(
        outcome.evaluated,
        "session {session} must reach the rule pass"
    );
    Ok(())
}

#[test]
fn wrong_machine_wrong_project_and_ended_worktree_cwds_are_refused() -> Result<()> {
    for (case, machine, project, status, external) in [
        ("wrong machine", HUB, NODE_PROJECT, "active", EXTERNAL),
        ("wrong project", NODE, PROJECT, "active", EXTERNAL),
        ("ended worktree", NODE, NODE_PROJECT, "merged", EXTERNAL),
        ("unbound session", NODE, NODE_PROJECT, "active", ""),
    ] {
        let hub = Hub::new(Some(HUB))?;
        hub.session(SESSION, EXTERNAL, NODE, "claude", NODE_PROJECT)?;
        seed_worktree(&hub, machine, project, status, None)?;
        let node = Arc::new(Node {
            root: Some(WORKTREE),
            ..Node::default()
        });
        let delivery = remote_tool_at(
            WORKTREE,
            SESSION,
            external,
            "Bash",
            json!({"command": "bash ./fixture.sh"}),
        )?;
        let outcome = deliver(&hub, Arc::clone(&node), delivery)?;
        assert!(
            node.requests.lock().unwrap().is_empty(),
            "{case} reached checkout.read"
        );
        assert!(!outcome.evaluated, "{case} reached the rule pass");
        assert_eq!(
            outcome.response["hookSpecificOutput"]["permissionDecision"],
            json!("deny"),
            "{case} must deny the tool call"
        );
    }
    Ok(())
}

#[test]
fn remote_registered_linked_path_does_not_refuse_the_delivery() -> Result<()> {
    assert_linked_path_evaluates(true)
}

#[test]
fn remote_unknown_linked_path_does_not_refuse_the_delivery() -> Result<()> {
    assert_linked_path_evaluates(false)
}

fn assert_linked_path_evaluates(registered: bool) -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, NODE, "claude", NODE_PROJECT)?;
    if registered {
        seed_worktree(&hub, NODE, NODE_PROJECT, "active", Some(SESSION))?;
    }
    let node = Arc::new(Node {
        linked_worktree: true,
        ..Node::default()
    });
    let path = format!("{WORKTREE}/fixture.sh");
    let delivery = remote_shell(&format!("bash {path}"))?;
    let outcome = deliver(&hub, Arc::clone(&node), delivery)?;
    assert!(
        node.requests
            .lock()
            .unwrap()
            .iter()
            .any(|(_, read)| matches!(
                &read.query, CheckoutQuery::Files { paths, .. } if paths.contains(&path)
            )),
        "the linked operand never reached checkout.read"
    );
    assert!(
        outcome.evaluated,
        "linked path fact must permit evaluation (registered={registered})"
    );
    Ok(())
}

#[test]
fn remote_shell_path_facts_reach_the_admitted_checkout() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, NODE, "claude", NODE_PROJECT)?;
    let node = Arc::new(Node::default());
    let delivery = remote_shell("bash ./nested/deploy.sh")?;
    let outcome = deliver(&hub, Arc::clone(&node), delivery)?;
    let requests = node.requests.lock().unwrap();
    let machine = uuid(NODE)?;
    assert!(
        requests.iter().any(|(_, read)| matches!(&read.query,
            CheckoutQuery::Files { paths, read_limit: None }
            if paths.iter().any(|path| path.ends_with("nested/deploy.sh"))
        )),
        "shell path facts were never requested: {requests:?}"
    );
    assert!(
        requests
            .iter()
            .all(|(owner, read)| *owner == machine && read.cwd == ROOT)
    );
    assert!(
        outcome.evaluated,
        "path facts must let the composed pass evaluate"
    );
    drop(requests);

    for (name, condition, paths) in [
        (
            "fixture-node-home",
            "write_paths_match(event.data, tool_input, '~/fixture.rs')",
            vec![format!("{HOME}/fixture.rs")],
        ),
        (
            "fixture-node-temp",
            "temp_scratchpad_write(event.data, tool_input)",
            vec![format!("{TEMP}/fixture.rs"), "/tmp/fixture.rs".to_owned()],
        ),
    ] {
        let rule = json!({"event": "before_tool", "when": condition,
            "effects": [{"type": "block", "tools": ["Write"], "reason": name}]});
        seed_project_rule(&hub, NODE_PROJECT, name, 10, rule)?;
        for path in paths {
            node.requests.lock().unwrap().clear();
            let delivery = remote_tool("Write", json!({"file_path": path, "content": "fixture"}))?;
            let outcome = deliver(&hub, Arc::clone(&node), delivery)?;
            assert!(
                outcome.evaluated,
                "node path condition {condition} must be evaluated for {path}"
            );
            assert_eq!(
                outcome
                    .response
                    .get("hookSpecificOutput")
                    .and_then(|output| output.get("permissionDecision"))
                    .and_then(serde_json::Value::as_str),
                Some("deny"),
                "node path condition {condition} must block {path}: {:?}, requests: {:?}",
                outcome.response,
                node.requests.lock().unwrap()
            );
            assert!(serde_json::to_string(&outcome.response)?.contains(name));
        }
    }
    Ok(())
}

#[test]
fn remote_git_probe_keeps_its_deadline_and_reaches_the_rule_pass() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, NODE, "claude", NODE_PROJECT)?;
    let node = Arc::new(Node::default());
    let delivery = remote_shell("git checkout fixture-branch")?;
    let outcome = deliver(&hub, Arc::clone(&node), delivery)?;
    let requests = node.requests.lock().unwrap();
    let machine = uuid(NODE)?;
    assert!(
        requests.iter().any(|(owner, read)| {
            *owner == machine
                && read.cwd == ROOT
                && matches!(&read.query, CheckoutQuery::Git { args, stdin: None, timeout_ms: 1_000 }
                if args.iter().any(|arg| arg == "fixture-branch^{commit}"))
        }),
        "the revision probe did not reach the node with its deadline: {requests:?}"
    );
    assert!(
        outcome.evaluated,
        "the Git result must reach the composed pass"
    );
    Ok(())
}

#[test]
fn inconsistent_checkout_root_refuses_the_hook() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, NODE, "claude", NODE_PROJECT)?;
    let node = Arc::new(Node {
        reported_checkout: Some("/srv/main-app"),
        ..Node::default()
    });
    let delivery = remote_shell("bash ./first.sh && bash ./second.sh")?;
    let outcome = deliver(&hub, Arc::clone(&node), delivery)?;
    let requests = node.requests.lock().unwrap();
    let invalid_reply = requests.iter().position(
        |(_, read)| matches!(&read.query, CheckoutQuery::Files { paths, .. } if !paths.is_empty()),
    );
    assert_eq!(
        invalid_reply.map(|index| index + 1),
        Some(requests.len()),
        "reads must stop after the invalid reply: {requests:?}"
    );
    assert!(!outcome.evaluated);
    assert_eq!(
        outcome.response["hookSpecificOutput"]["permissionDecision"],
        json!("deny")
    );
    Ok(())
}

#[test]
fn one_refused_read_blocks_the_hook_without_another_node_attempt() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, NODE, "claude", NODE_PROJECT)?;
    let node = Arc::new(Node {
        refuse: Some("node_offline"),
        ..Node::default()
    });
    let delivery = remote_shell("bash ./first.sh && bash ./second.sh")?;
    let outcome = deliver(&hub, Arc::clone(&node), delivery)?;
    let requests = node.requests.lock().unwrap();
    assert_eq!(
        requests.len(),
        1,
        "expected one refused node read: {requests:?}"
    );
    assert_eq!(requests[0].0, uuid(NODE)?);
    assert!(!outcome.evaluated);
    assert_eq!(
        outcome.response["hookSpecificOutput"]["permissionDecision"],
        json!("deny")
    );
    Ok(())
}

#[test]
fn refused_git_probe_latches_across_checkout_consumers() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, NODE, "claude", NODE_PROJECT)?;
    let node = Arc::new(Node {
        refuse: Some("node_offline"),
        refuse_git_only: true,
        ..Node::default()
    });
    let delivery = remote_shell("git checkout fixture-branch")?;
    deliver(&hub, Arc::clone(&node), delivery)?;
    let requests = node.requests.lock().unwrap();
    let refused = requests
        .iter()
        .position(|(_, read)| matches!(read.query, CheckoutQuery::Git { .. }))
        .context("the Git probe should have reached the node before failing")?;
    assert!(
        requests[refused + 1..].is_empty(),
        "a later checkout consumer retried the failed node: {requests:?}"
    );
    Ok(())
}

#[test]
fn local_hook_does_not_request_a_node_read() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let node = Arc::new(Node::default());
    let delivery =
        Delivery::claude("pre-tool-use", EpochScope::Local, tool("Glob", &hub)).header(SESSION);
    let outcome = deliver(&hub, Arc::clone(&node), delivery)?;
    assert!(outcome.evaluated);
    assert!(node.requests.lock().unwrap().is_empty());
    Ok(())
}
