use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::symlink;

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
