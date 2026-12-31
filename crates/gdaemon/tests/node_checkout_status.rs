use std::{fs, path::Path, path::PathBuf, sync::Arc};

use anyhow::{Result, ensure};
use gobby_core::git_checkout::clean_git;
use gobby_daemon::{
    node_commands::CONTRACT_VERSION,
    nodes::agents::{
        NodeAgents, commands::dispatch, launch::LaunchContext, sandbox::runtime::SrtInstallation,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

struct Fixture {
    _temp: tempfile::TempDir,
    checkout: PathBuf,
    agents: Arc<NodeAgents>,
    context: Arc<LaunchContext>,
}

impl Fixture {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let checkout = root.join("checkout");
        fs::create_dir(&checkout)?;
        let home = root.join("node");
        let agents = Arc::new(NodeAgents::open(&home)?);
        let context = Arc::new(LaunchContext {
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
            checkout,
            agents,
            context,
        })
    }

    fn git(&self, args: &[&str]) -> Result<()> {
        let output = clean_git()
            .current_dir(&self.checkout)
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
            ])
            .args(args)
            .output()?;
        ensure!(output.status.success(), "fixture git failed");
        Ok(())
    }

    async fn status(&self, root: &Path) -> Value {
        let request_id = Uuid::new_v4();
        let reply = dispatch(
            self.agents.clone(),
            self.context.clone(),
            json!({
                "type": "command",
                "v": CONTRACT_VERSION,
                "request_id": request_id,
                "command": "checkout.status",
                "payload": {"project_id": Uuid::new_v4(), "root_path": root},
            }),
        )
        .await;
        assert_eq!(reply["request_id"], request_id.to_string());
        reply
    }
}

#[tokio::test]
async fn status_matches_local_fields() -> Result<()> {
    let case = Fixture::new()?;
    case.git(&["init", "--initial-branch=main"])?;
    case.git(&["commit", "--allow-empty", "-m", "base"])?;
    case.git(&["branch", "upstream"])?;
    case.git(&["branch", "spare"])?;
    case.git(&["switch", "upstream"])?;
    case.git(&["commit", "--allow-empty", "-m", "upstream"])?;
    case.git(&["switch", "main"])?;
    case.git(&["branch", "--set-upstream-to=upstream"])?;
    case.git(&["commit", "--allow-empty", "-m", "first"])?;
    case.git(&["commit", "--allow-empty", "-m", "second"])?;

    let reply = case.status(&case.checkout).await;
    assert_eq!(
        reply["result"],
        json!({"current_branch": "main", "branch_count": 3, "ahead": 2, "behind": 1}),
        "{reply}",
    );

    case.git(&["switch", "spare"])?;
    let reply = case.status(&case.checkout).await;
    assert_eq!(
        reply["result"],
        json!({"current_branch": "spare", "branch_count": 3, "ahead": null, "behind": null}),
        "{reply}",
    );
    Ok(())
}

#[derive(Deserialize)]
struct TrackCase {
    track: String,
    ahead: i64,
    behind: i64,
}

#[test]
fn track_parser_matches_golden() -> Result<()> {
    let cases: Vec<TrackCase> =
        serde_json::from_str(include_str!("fixtures/node_commands/upstream_track.json"))?;
    for case in cases {
        let refs = format!("*\tmain\tupstream\t{}", case.track);
        let status = gobby_source::parse_branch_status(&refs);
        assert_eq!(
            (status.ahead, status.behind),
            (Some(case.ahead), Some(case.behind)),
            "{}",
            case.track
        );
    }
    Ok(())
}

#[tokio::test]
async fn status_refusals_change_nothing() -> Result<()> {
    let case = Fixture::new()?;
    let failed = case.status(&case.checkout).await;
    assert_eq!(failed["error"]["code"], "command_failed", "{failed}");
    assert_eq!(failed["error"]["stage"], "none");
    assert_eq!(fs::read_dir(&case.checkout)?.count(), 0);

    case.git(&["init", "--initial-branch=main"])?;
    let nested = case.checkout.join("nested");
    fs::create_dir(&nested)?;
    for root in [Path::new("checkout"), &nested] {
        let refused = case.status(root).await;
        assert_eq!(refused["error"]["code"], "invalid_payload", "{refused}");
        assert_eq!(refused["error"]["stage"], "none");
    }
    assert_eq!(fs::read_dir(&nested)?.count(), 0);
    Ok(())
}
