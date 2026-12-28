use std::io::Write;

use super::super::transcript::Transcript;
use super::*;

const HEADER: &str =
    r#"{"type":"session_meta","payload":{"id":"thread-a","originator":"codex_cli_rs"}}"#;

#[tokio::test]
async fn transcript_refuses_outside_symlink_and_foreign_thread() {
    let fixture = Fixture::new(":", None);
    let sessions = fixture.root.join("sessions");
    let outside = fixture.root.join("outside.jsonl");
    let symlink = sessions.join("symlink.jsonl");
    let foreign = sessions.join("foreign.jsonl");
    fs::write(&outside, format!("{HEADER}\n")).unwrap();
    std::os::unix::fs::symlink(&outside, &symlink).unwrap();
    fs::write(
        &foreign,
        format!("{}\n", HEADER.replace("thread-a", "foreign")),
    )
    .unwrap();
    for candidate in [outside, symlink, foreign] {
        assert!(
            Transcript::capture(sessions.clone(), candidate.clone(), "thread-a".into())
                .await
                .is_none(),
            "accepted {candidate:?}"
        );
    }
}

#[tokio::test]
async fn transcript_discards_an_oversized_turn_append() {
    let fixture = Fixture::new(":", None);
    let sessions = fixture.root.join("sessions");
    let path = sessions.join("valid.jsonl");
    fs::write(&path, format!("{HEADER}\n")).unwrap();
    let transcript = Transcript::capture(sessions, path.clone(), "thread-a".into())
        .await
        .unwrap();
    let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
    writeln!(
        file,
        "{}",
        json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"turn-a"}})
    )
    .unwrap();
    writeln!(file, "{}", json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"blocked"}]}})).unwrap();
    let oversized = file.metadata().unwrap().len() + 3 * 1024 * 1024;
    file.set_len(oversized).unwrap();
    assert!(transcript.appended("turn-a".into()).await.is_empty());
}
