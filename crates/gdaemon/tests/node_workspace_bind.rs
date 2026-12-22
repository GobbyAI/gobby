use std::{fs, path::PathBuf, sync::Arc};

use anyhow::Result;
use gobby_daemon::{
    node_commands::CONTRACT_VERSION,
    nodes::agents::{
        NodeAgents, commands::dispatch, launch::LaunchContext, sandbox::runtime::SrtInstallation,
    },
};
use serde_json::{Value, json};
use uuid::Uuid;

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    agents: Arc<NodeAgents>,
    launch: Arc<LaunchContext>,
    project_id: Uuid,
}

impl Fixture {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let home = temp.path().canonicalize()?.join("node");
        let agents = Arc::new(NodeAgents::open(&home)?);
        let root = home.join("agents_workspaces");
        let launch = Arc::new(LaunchContext {
            installation: SrtInstallation {
                root: PathBuf::new(),
                node: PathBuf::new(),
                runner: PathBuf::new(),
            },
            front_door_url: String::new(),
            home,
            path_env: String::new(),
            ambient: Default::default(),
            cache_env: Default::default(),
            daemon_port: 0,
            websocket_port: 0,
            platform: std::env::consts::OS.into(),
        });
        Ok(Self {
            _temp: temp,
            root,
            agents,
            launch,
            project_id: Uuid::new_v4(),
        })
    }

    async fn bind(
        &self,
        project: &str,
        definition: &str,
        session: Uuid,
        seq: u64,
        fence: Option<u64>,
    ) -> Value {
        let request_id = Uuid::new_v4();
        let frame = json!({
            "type": "command",
            "v": CONTRACT_VERSION,
            "request_id": request_id,
            "command": "workspace.bind",
            "payload": {
                "project_id": self.project_id,
                "project_name": project,
                "definition": definition,
                "session_id": session,
                "session_seq": seq,
                "persistent": fence.is_some(),
                "fence": fence,
            },
        });
        let reply = dispatch(self.agents.clone(), self.launch.clone(), frame).await;
        assert_eq!(reply["request_id"], request_id.to_string(), "{reply}");
        reply
    }

    fn owner_file(&self) -> PathBuf {
        self.root.join("fixture.git/workspace-owners/builder.json")
    }
}

#[tokio::test]
async fn binds_a_session_folder_under_the_node_root() -> Result<()> {
    let case = Fixture::new()?;
    let session = Uuid::new_v4();
    let expected = case.root.join("fixture/default/session-12");
    let result = json!({"path": expected});
    let first = case.bind("fixture", "default", session, 12, None).await;
    assert_eq!(first["result"], result, "{first}");
    assert!(expected.is_absolute() && expected.is_dir());
    fs::write(expected.join("note"), b"session data")?;
    let repeated = case.bind("fixture", "default", session, 12, None).await;
    assert_eq!(repeated["result"], result, "{repeated}");
    assert_eq!(fs::read(expected.join("note"))?, b"session data");
    assert_eq!(fs::read_dir(expected.parent().unwrap())?.count(), 1);
    Ok(())
}

#[tokio::test]
async fn rotates_a_persistent_current_like_the_hub() -> Result<()> {
    let case = Fixture::new()?;
    let first_owner = Uuid::new_v4();
    let next_owner = Uuid::new_v4();
    let definition = case.root.join("fixture/builder");
    let current = definition.join("current");
    let history = definition.join("history");
    let expected = json!({"path": current});
    let first = case
        .bind("fixture", "builder", first_owner, 12, Some(101))
        .await;
    assert_eq!(first["result"], expected, "{first}");
    let owner_file = case.owner_file();
    let first_bytes = fs::read(&owner_file)?;
    let first_record: Value = serde_json::from_slice(&first_bytes)?;
    assert_eq!(first_record["owner"], first_owner.to_string());
    assert_eq!(first_record["fence"], 101);
    fs::write(current.join("note"), b"first owner data")?;

    let repeat = case
        .bind("fixture", "builder", first_owner, 12, Some(101))
        .await;
    assert_eq!(repeat["result"], expected, "{repeat}");
    assert_eq!(fs::read(&owner_file)?, first_bytes);
    assert_eq!(fs::read(current.join("note"))?, b"first owner data");
    assert!(!history.join("session-12").exists());

    let next = case
        .bind("fixture", "builder", next_owner, 13, Some(102))
        .await;
    assert_eq!(next["result"], expected, "{next}");
    assert!(current.is_dir());
    assert!(!current.join("note").exists());
    assert_eq!(
        fs::read(history.join("session-12/note"))?,
        b"first owner data"
    );
    let next_record: Value = serde_json::from_slice(&fs::read(owner_file)?)?;
    assert_eq!(next_record["owner"], next_owner.to_string());
    assert_eq!(next_record["fence"], 102);
    Ok(())
}

#[tokio::test]
async fn refuses_a_folder_outside_the_node_root() -> Result<()> {
    let case = Fixture::new()?;
    let outside = case.root.with_file_name("outside");
    fs::create_dir_all(&outside)?;
    let session = Uuid::new_v4();
    let mut disagreements = Vec::new();
    for (project, definition) in [("../outside", "default"), ("fixture", "../outside")] {
        let refusal = case.bind(project, definition, session, 12, None).await;
        if refusal["error"]["code"] != "invalid_payload" {
            disagreements.push(format!(
                "{project}/{definition}: expected invalid_payload, got {refusal}"
            ));
        }
    }
    #[cfg(unix)]
    {
        fs::create_dir_all(case.root.join("fixture/default"))?;
        fs::create_dir_all(case.root.join("fixture/builder"))?;
        for name in ["fixture", "linked", "owners"] {
            let metadata = case.root.join(format!("{name}.git"));
            fs::create_dir_all(&metadata)?;
            fs::write(
                metadata.join("workspace-project.json"),
                serde_json::to_vec(&json!({"project_id": case.project_id, "name": name}))?,
            )?;
        }
        for (link, project, definition, seq, fence) in [
            ("linked", "linked", "default", 13, None),
            ("fixture/linked", "fixture", "linked", 13, None),
            ("fixture/default/session-13", "fixture", "default", 13, None),
            (
                "fixture/builder/current",
                "fixture",
                "builder",
                13,
                Some(101),
            ),
            ("companion.git", "companion", "builder", 13, Some(101)),
            (
                "owners.git/workspace-owners",
                "owners",
                "metadata",
                13,
                Some(101),
            ),
        ] {
            std::os::unix::fs::symlink(&outside, case.root.join(link))?;
            let refusal = case.bind(project, definition, session, seq, fence).await;
            if refusal["error"]["code"] != "workspace_unavailable" {
                disagreements.push(format!(
                    "{link}: expected workspace_unavailable, got {refusal}"
                ));
            }
        }

        let prior_owner = case
            .bind("rotation", "builder", session, 12, Some(101))
            .await;
        if prior_owner["ok"] == true {
            let definition = case.root.join("rotation/builder");
            let note = definition.join("current/note");
            let owner_file = case.root.join("rotation.git/workspace-owners/builder.json");
            let owner_bytes = fs::read(&owner_file)?;
            fs::write(&note, b"current owner data")?;
            std::os::unix::fs::symlink(&outside, definition.join("history"))?;
            let refusal = case
                .bind("rotation", "builder", Uuid::new_v4(), 13, Some(102))
                .await;
            if refusal["error"]["code"] != "workspace_unavailable" {
                disagreements.push(format!(
                    "rotation history link: expected workspace_unavailable, got {refusal}"
                ));
            }
            if fs::read(&note).as_deref().ok() != Some(b"current owner data".as_slice()) {
                disagreements.push("rotation history link changed current contents".into());
            }
            if fs::read(&owner_file).as_deref().ok() != Some(owner_bytes.as_slice()) {
                disagreements.push("rotation history link changed owner record".into());
            }
        } else {
            disagreements.push(format!(
                "rotation history link setup: expected prior owner, got {prior_owner}"
            ));
        }
    }
    assert_eq!(fs::read_dir(outside)?.count(), 0);
    assert!(disagreements.is_empty(), "{}", disagreements.join("\n"));
    Ok(())
}

#[tokio::test]
async fn refuses_an_older_fence_without_rotating() -> Result<()> {
    let case = Fixture::new()?;
    let previous = Uuid::new_v4();
    let owner = Uuid::new_v4();
    let contender = Uuid::new_v4();
    let previous_reply = case
        .bind("fixture", "builder", previous, 11, Some(101))
        .await;
    assert_eq!(previous_reply["ok"], true, "{previous_reply}");
    let definition = case.root.join("fixture/builder");
    let current_note = definition.join("current/note");
    fs::write(&current_note, b"archive contents")?;
    let owner_reply = case.bind("fixture", "builder", owner, 12, Some(102)).await;
    assert_eq!(owner_reply["ok"], true, "{owner_reply}");
    fs::write(&current_note, b"current contents")?;
    let history = definition.join("history");
    let archived_note = history.join("session-11/note");
    assert_eq!(fs::read(&archived_note)?, b"archive contents");
    let owner_bytes = fs::read(case.owner_file())?;
    for fence in [101, 102] {
        let refused = case
            .bind("fixture", "builder", contender, 13, Some(fence))
            .await;
        assert_eq!(refused["error"]["code"], "workspace_stale", "{refused}");
        assert_eq!(fs::read(&current_note)?, b"current contents");
        assert_eq!(fs::read(&archived_note)?, b"archive contents");
        assert_eq!(fs::read_dir(&history)?.count(), 1);
        assert_eq!(fs::read(case.owner_file())?, owner_bytes);
    }
    Ok(())
}
