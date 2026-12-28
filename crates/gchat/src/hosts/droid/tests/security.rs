use std::io::ErrorKind;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::{env, fs, time::Duration};

use gobby_core::child::fake::Record;
use serde_json::{Value, json};

use super::fixture::Fixture;
use super::permissions::{read, reply, request};
use super::{PROMPT, idle, start_and_read_prompt, success_script};
use crate::ws_config::ChatMode;

const REPLY_OBSERVED: &str = "fixture-permission-observed";

fn permission_fixture(request: Value, selected: &str) -> Fixture {
    let script = format!(
        "{}stdout {request}\nexpect-stdin-json {}\nwrite {REPLY_OBSERVED} {selected}\nstdout {}\nhang\n",
        start_and_read_prompt(),
        reply(selected),
        idle(),
    );
    let fixture = Fixture::new(&script, ChatMode::Bypass);
    fs::write(fixture.workspace().join("README.md"), "read fixture").expect("write read fixture");
    fixture
}

async fn observed_reply(fixture: &Fixture) -> Option<String> {
    fixture.turn("security-permission", PROMPT).await;
    fixture.stop().await;
    match fs::read_to_string(fixture.workspace().join(REPLY_OBSERVED)) {
        Ok(reply) => Some(reply),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => panic!("could not read permission observation: {error}"),
    }
}

fn read_options(options: Value) -> Value {
    let mut frame = request(vec![read("security-read")]);
    frame["params"]["options"] = options;
    frame
}

#[tokio::test]
async fn only_proceed_always_is_cancelled_on_the_wire() {
    let request = read_options(json!([{"label":"Always proceed", "value":"proceed_always"}]));
    let fixture = permission_fixture(request, "cancel");
    assert_eq!(observed_reply(&fixture).await.as_deref(), Some("cancel"));
}

#[tokio::test]
async fn only_an_unknown_option_is_cancelled_on_the_wire() {
    let request = read_options(json!([{"label":"Other", "value":"fixture_unknown"}]));
    let fixture = permission_fixture(request, "cancel");
    assert_eq!(observed_reply(&fixture).await.as_deref(), Some("cancel"));
}

#[tokio::test]
async fn offered_proceed_once_allows_the_read_on_the_wire() {
    let request = read_options(json!([{"label":"Proceed once", "value":"proceed_once"}]));
    let fixture = permission_fixture(request, "proceed_once");
    assert_eq!(
        observed_reply(&fixture).await.as_deref(),
        Some("proceed_once")
    );
}

#[tokio::test]
async fn child_receives_the_chat_marker_and_excludes_the_parent_harness_variable() {
    let fixture = Fixture::new(&success_script(), ChatMode::Bypass);
    let prepared = fixture.prepare("security-env").await;
    let child = fixture.record(1);
    fixture.stop().await;

    assert!(prepared.is_ok(), "fixture child must initialize");
    let child = child.expect("fake child records its launch");
    let chat_marker = child
        .env
        .iter()
        .any(|(name, value)| name == "GOBBY_WEB_CHAT_CHILD" && value == "1");
    // Fixture::new requires this harmless variable in the test parent.
    let inherited_harness = child
        .env
        .iter()
        .any(|(name, _)| name == "GOBBY_TEST_FAKE_CHILD");
    assert_eq!((chat_marker, inherited_harness), (true, false));
}

#[cfg(unix)]
fn edit_through_link(selected: &str) -> Fixture {
    let edit = json!({
        "toolUse": {
            "type": "tool_use", "id": "security-edit", "name": "Edit",
            "input": {"file_path":"fixture-link.txt", "old_string":"before", "new_string":"after"}
        },
        "confirmationType": "write", "details": {"type":"write"}
    });
    permission_fixture(request(vec![edit]), selected)
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_target_outside_the_workspace_is_cancelled_before_policy() {
    let fixture = edit_through_link("cancel");
    let outside = tempfile::tempdir().expect("isolated outside directory");
    let target = outside.path().join("target.txt");
    fs::write(&target, "before").expect("write outside fixture");
    symlink(target, fixture.workspace().join("fixture-link.txt")).expect("link to outside fixture");

    assert_eq!(observed_reply(&fixture).await.as_deref(), Some("cancel"));
    assert!(fixture.gates().is_empty(), "outside target reached policy");
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_target_inside_the_workspace_can_receive_proceed_once() {
    let fixture = edit_through_link("proceed_once");
    fs::write(fixture.workspace().join("target.txt"), "before").expect("write inside fixture");
    symlink("target.txt", fixture.workspace().join("fixture-link.txt"))
        .expect("link to inside fixture");

    assert_eq!(
        observed_reply(&fixture).await.as_deref(),
        Some("proceed_once")
    );
    assert_eq!(fixture.gates().len(), 1, "inside target must reach policy");
}

#[tokio::test]
async fn default_chat_hosts_refuses_before_starting_a_droid_child() {
    const ISOLATED: &str = "GOBBY_TEST_DROID_DORMANCY_CHILD";
    const FAKE_CHILD: &str = "GOBBY_TEST_FAKE_CHILD";
    const EXIT_SCRIPT: &str = "launch 1\nexit 88\n";
    if env::var_os(ISOLATED).is_some() {
        let fixture = Fixture::new(EXIT_SCRIPT, ChatMode::Bypass);
        let prepared = fixture.prepare_default("droid-dormant").await;
        assert!(
            prepared.is_err(),
            "default Droid transport must refuse prepare"
        );
        assert!(
            fixture.record(1).is_none(),
            "default Droid host spawned a child"
        );
        return;
    }

    // The normal host factory must never find the installed provider in this test.
    let isolated = tempfile::tempdir().expect("isolated executable directory");
    let droid = isolated.path().join("droid");
    fs::copy(
        env::var_os(FAKE_CHILD).expect("fake-child harness binary"),
        &droid,
    )
    .expect("stage fake Droid executable");
    // The fake reads and records beside the executable, even with a different cwd.
    fs::write(isolated.path().join(".fake-child-script"), EXIT_SCRIPT)
        .expect("write fake Droid PATH script");
    let (_, test_name) = concat!(
        module_path!(),
        "::default_chat_hosts_refuses_before_starting_a_droid_child"
    )
    .split_once("::")
    .expect("libtest name without crate prefix");
    let output = tokio::time::timeout(
        Duration::from_secs(30),
        tokio::process::Command::new(env::current_exe().expect("libtest executable"))
            .args(["--exact", test_name])
            .env_clear()
            .env("PATH", isolated.path())
            .env("HOME", isolated.path())
            .env(ISOLATED, "1")
            .env(FAKE_CHILD, &droid)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("isolated dormancy check must finish")
    .expect("run isolated libtest check");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("1 passed; 0 failed"),
        "isolated dormancy check did not pass: {stdout}\n{stderr}"
    );
    assert!(
        Record::read(isolated.path(), 1).is_none(),
        "default Droid host spawned the PATH fake"
    );
}
