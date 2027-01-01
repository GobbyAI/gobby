//! Dormant auth CLI replay against the recorded Python contract.

use std::fs;
use std::time::Duration;

use anyhow::{anyhow, Result};
use gobby_client::command::operator::OperatorOutput;
use gobby_client::command::operator_dispatch::{run, OperatorContext};
use gobby_core::api_key_format;
use gobby_core::pid_file::{claim_pid_file, PidFileClaim, Role};
use serde_json::json;

use super::config_verb::{text, OperatorProgram};
use super::mock_daemon::MockDaemon;
use super::sessions_verbs::cli_golden::CliGolden;

const TOKEN: &str = "auth-fixture-operator";
const CURRENT_ID: &str = "6e73f47a-9363-4947-8b07-d28da5c01824";
const OTHER_ID: &str = "c744321c-4e61-4e04-8fb9-4e36b6653cf6";
const MACHINE_ID: &str = "91d7cbb5-be5c-49ae-a1b8-dce4a8066d30";
const KEYS: &str = "/api/auth/keys";
const STATUS: &str = "/api/auth/status";

struct KeyFixture {
    _claim: PidFileClaim,
    _home: tempfile::TempDir,
    daemon: MockDaemon,
    context: OperatorContext,
    current: String,
    successor: String,
    bootstrap: String,
}

impl KeyFixture {
    async fn new() -> Result<Self> {
        let home = tempfile::tempdir()?;
        let claim = claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?
            .ok_or_else(|| anyhow!("fixture daemon PID file unavailable"))?;
        let current = api_key_format::encode(&[31; 32]);
        let successor = api_key_format::encode(&[32; 32]);
        let daemon = MockDaemon::start(&current).await;
        let files_home = serde_json::to_string(home.path())?;
        let bootstrap = format!(
            "api_key: {current}\napi_key_id: {CURRENT_ID}\nlog_level: info\nfiles_home: {files_home}\n"
        );
        let view = gobby_core::bootstrap::parse_files_home_view(&bootstrap)
            .map_err(|_| anyhow!("fixture bootstrap must pass local file-home validation"))?;
        assert_eq!(view.files_home.as_deref(), Some(home.path()));
        fs::write(home.path().join("bootstrap.yaml"), &bootstrap)?;
        fs::write(home.path().join("machine_id"), MACHINE_ID)?;
        let context = OperatorContext {
            config_path: None,
            cwd: home.path().to_path_buf(),
            gobby_home: home.path().to_path_buf(),
            bin_dir: home.path().join("bin"),
            cargo_target_dir: None,
            search_path: None,
            session: None,
            daemon_url: Some(daemon.url().to_owned()),
        };
        Ok(Self {
            _claim: claim,
            _home: home,
            daemon,
            context,
            current,
            successor,
            bootstrap,
        })
    }

    fn minted(&self) -> serde_json::Value {
        json!({
            "key": self.successor,
            "key_id": OTHER_ID,
            "hint": api_key_format::hint(&self.successor),
            "user_id": "a1620be1-be1d-48a0-baaa-1f4df60d14cb",
            "machine_id": MACHINE_ID,
        })
    }

    async fn key(&self, args: &[&str]) -> OperatorOutput {
        let argv = ["auth", "key"]
            .into_iter()
            .chain(args.iter().copied())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        run(&argv, &self.context).await
    }

    fn bootstrap_text(&self) -> Result<String> {
        Ok(fs::read_to_string(
            self.context.gobby_home.join("bootstrap.yaml"),
        )?)
    }
}

fn golden(name: &str) -> CliGolden {
    CliGolden::load(&format!("cli_v1b_auth_{name}")).expect("read auth CLI golden")
}

async fn assert_replay(daemon: &MockDaemon, golden: &CliGolden) {
    let argv: Vec<_> = golden.invocation.argv.iter().map(String::as_str).collect();
    let output = OperatorProgram::new()
        .run(daemon.url(), Some(TOKEN), &argv)
        .await;
    golden.assert_output(
        output.status.code().expect("normal exit"),
        text(&output.stdout),
        text(&output.stderr),
    );
}

#[tokio::test]
async fn auth_help_replays_the_supported_command_group() {
    let daemon = MockDaemon::start(TOKEN).await;
    let mut help = golden("help");
    help.response.stdout = help
        .response
        .stdout
        .replace(
            "web credentials, node enrollment, and API keys",
            "web credentials and API keys",
        )
        .replace(
            "  login        Enroll this node with its hub and store the minted API key.\n",
            "",
        );
    assert_replay(&daemon, &help).await;
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn auth_group_and_key_usage_replay_without_requests() {
    let daemon = MockDaemon::start(TOKEN).await;
    for name in [
        "unknown_subcommand",
        "key_help",
        "key_bare",
        "key_unknown_subcommand",
        "key_revoke_not_a_uuid",
    ] {
        assert_replay(&daemon, &golden(name)).await;
    }
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn auth_key_without_enrollment_points_to_node_enroll() {
    let daemon = MockDaemon::start(TOKEN).await;
    for name in [
        "key_show_not_enrolled",
        "key_list_not_enrolled",
        "key_revoke_not_enrolled",
    ] {
        let mut refusal = golden(name);
        refusal.response.stderr = refusal
            .response
            .stderr
            .replace("`gobby auth login`", "`gobby node enroll`");
        assert_replay(&daemon, &refusal).await;
    }
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn auth_key_list_marks_current_and_revoke_refuses_it_before_network() -> Result<()> {
    let fixture = KeyFixture::new().await?;
    let daemon = &fixture.daemon;
    let refused = fixture.key(&["revoke", CURRENT_ID]).await;
    assert_eq!(refused.exit, 1);
    assert!(refused
        .stderr
        .contains("cannot revoke the bootstrap's own key"));
    assert!(daemon.requests().is_empty());

    daemon.enqueue(
        "GET",
        KEYS,
        200,
        json!({"keys": [{"id": CURRENT_ID, "hint": "current-hint"}, {"id": OTHER_ID}]}),
    );
    let listed = fixture.key(&["list"]).await;
    assert_eq!(listed.exit, 0);
    let expected = format!(
        "{CURRENT_ID}\tcurrent-hint\t-\t-\t-\t-\t-\tcurrent\n{OTHER_ID}\t-\t-\t-\t-\t-\t-\n"
    );
    assert!(listed.stdout == expected, "unexpected key list output");

    let endpoint = format!("{KEYS}/{OTHER_ID}");
    daemon.enqueue("DELETE", &endpoint, 200, json!({"ok": true}));
    let revoked = fixture.key(&["revoke", OTHER_ID]).await;
    assert_eq!(revoked.exit, 0);
    assert_eq!(revoked.stdout, format!("Revoked key id {OTHER_ID}.\n"));
    assert_eq!(daemon.requests().len(), 2);
    assert!(fixture.bootstrap_text()? == fixture.bootstrap);
    Ok(())
}

#[tokio::test]
async fn auth_key_show_hides_current_key_and_mint_leaves_bootstrap_alone() -> Result<()> {
    let fixture = KeyFixture::new().await?;
    let shown = fixture.key(&["--show"]).await;
    assert_eq!(shown.exit, 0);
    let hint = api_key_format::hint(&fixture.current);
    assert!(shown.stdout == format!("API key {hint} (id {CURRENT_ID})\n"));
    assert!(fixture.daemon.requests().is_empty());

    fixture.daemon.enqueue("POST", KEYS, 201, fixture.minted());
    let minted = fixture.key(&["--mint", "Fixture label"]).await;
    assert_eq!(minted.exit, 0);
    let hint = api_key_format::hint(&fixture.successor);
    let expected = format!(
        "API key: {}\nHint: {hint} (id {OTHER_ID})\nSave this key securely; it is not shown again.\n",
        fixture.successor
    );
    assert!(minted.stdout == expected, "unexpected mint output");
    assert!(minted.stderr.is_empty());
    let requests = fixture.daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body, Some(json!({"label": "Fixture label"})));
    assert!(fixture.bootstrap_text()? == fixture.bootstrap);
    Ok(())
}

#[tokio::test]
async fn auth_key_escapes_untrusted_table_cells_and_refuses_an_invalid_hint() -> Result<()> {
    let fixture = KeyFixture::new().await?;
    fixture.daemon.enqueue(
        "GET",
        KEYS,
        200,
        json!({"keys": [{
            "id": CURRENT_ID,
            "hint": "hint\u{1b}",
            "label": "label\twith\ncontrols",
            "machine_id": "machine\u{202e}",
            "created_at": "created\r",
        }]}),
    );
    let listed = fixture.key(&["list"]).await;
    assert_eq!(listed.exit, 0);
    let expected = format!(
        "{CURRENT_ID}\thint\\u{{1b}}\tlabel\\twith\\ncontrols\tmachine\\u{{202e}}\tcreated\\r\t-\t-\tcurrent\n"
    );
    assert!(
        listed.stdout == expected,
        "key table did not escape its fields"
    );

    let malformed = fixture.bootstrap.replace(&fixture.current, "invalid-key");
    fs::write(fixture.context.gobby_home.join("bootstrap.yaml"), malformed)?;
    let shown = fixture.key(&["--show"]).await;
    assert_eq!(shown.exit, 1);
    assert!(shown.stdout.is_empty());
    assert_eq!(shown.stderr, "Error: invalid enrolled API key\n");
    assert_eq!(fixture.daemon.requests().len(), 1);
    Ok(())
}

#[tokio::test]
async fn auth_key_rotate_publishes_before_verification_and_retires_old_key() -> Result<()> {
    let fixture = KeyFixture::new().await?;
    let retire = format!("{KEYS}/{CURRENT_ID}");
    let minted = fixture
        .daemon
        .enqueue_held("POST", KEYS, 201, fixture.minted());
    let verified = fixture
        .daemon
        .enqueue_held("GET", STATUS, 200, json!({"authenticated": true}));
    fixture
        .daemon
        .enqueue("DELETE", &retire, 200, json!({"ok": true}));

    let rotate = fixture.key(&["--rotate"]);
    tokio::pin!(rotate);
    let output = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::select! {
            output = &mut rotate => return Ok::<_, anyhow::Error>(output),
            () = fixture.daemon.wait_for_request(|r| r.method == "POST" && r.target == KEYS) => {}
        }
        assert!(fixture.bootstrap_text()? == fixture.bootstrap);
        fixture.daemon.set_token(&fixture.successor);
        minted.notify_one();
        tokio::select! {
            output = &mut rotate => return Ok(output),
            () = fixture.daemon.wait_for_request(|r| r.method == "GET" && r.target == STATUS) => {}
        }
        let published = fixture.bootstrap_text()?;
        assert!(published.contains(&fixture.successor));
        assert!(published.contains(OTHER_ID) && published.contains("log_level: info"));
        assert_eq!(fixture.daemon.requests().len(), 2);
        verified.notify_one();
        Ok(rotate.await)
    })
    .await??;

    assert_eq!(output.exit, 0);
    let hint = api_key_format::hint(&fixture.successor);
    assert!(output.stdout == format!("API key {hint} (id {OTHER_ID})\n"));
    assert!(output.stderr.is_empty());
    let requests = fixture.daemon.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[2].method, "DELETE");
    assert_eq!(requests[2].target, retire);
    Ok(())
}

#[tokio::test]
async fn auth_key_rotate_restores_bootstrap_after_new_key_verification_fails() -> Result<()> {
    let fixture = KeyFixture::new().await?;
    fixture.daemon.enqueue("POST", KEYS, 201, fixture.minted());
    let revoke = format!("{KEYS}/{OTHER_ID}");
    fixture
        .daemon
        .enqueue("DELETE", &revoke, 200, json!({"ok": true}));

    // The mock still admits only the original credential. A status request
    // using the newly minted credential must fail.
    let output = fixture.key(&["--rotate"]).await;
    assert_eq!(output.exit, 1);
    assert!(output
        .stderr
        .contains("old key restored; the new key was revoked"));
    assert!(output.stdout.is_empty());
    assert!(
        !output.stderr.contains(&fixture.current) && !output.stderr.contains(&fixture.successor)
    );
    let restored = fixture.bootstrap_text()?;
    assert!(restored.contains(&fixture.current) && !restored.contains(&fixture.successor));
    assert!(restored.contains(CURRENT_ID) && restored.contains("log_level: info"));
    let requests = fixture.daemon.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].method, "DELETE");
    assert_eq!(requests[1].target, revoke);
    Ok(())
}
