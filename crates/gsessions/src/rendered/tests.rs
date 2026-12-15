//! A snapshot keeps reading the transcript it resolved when it was opened.

use std::fs;
use std::os::unix::fs::symlink;

use uuid::Uuid;

use super::Snapshot;
use crate::transcript_service::tests::session_row;
use crate::transcripts::window::{WindowOrder, WindowRequest};

#[test]
fn a_window_comes_from_the_folder_the_snapshot_opened() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let root = base.join("root");
    let folder = root.join("day");
    let other = base.join("other");
    for (directory, text) in [(&folder, "first"), (&other, "second")] {
        fs::create_dir_all(directory).unwrap();
        let line = serde_json::json!({
            "type": "user", "uuid": "synthetic", "timestamp": "2026-01-01T00:00:00Z",
            "message": {"role": "user", "content": text},
        });
        fs::write(directory.join("session.jsonl"), format!("{line}\n")).unwrap();
    }
    let row = session_row::row(
        Uuid::from_u128(3),
        Some(&folder.join("session.jsonl")),
        "session",
    );
    let snapshot = Snapshot::open(&row, &[root], &base.join("archives"))
        .unwrap()
        .expect("the live transcript is selected");
    let texts = || {
        let window = snapshot.window(WindowRequest {
            order: WindowOrder::Head,
            offset: 0,
            limit: 10,
            max_span: None,
        });
        window.ok().map(|window| {
            let groups = window.groups.into_iter();
            groups.map(|group| group.content).collect::<Vec<_>>()
        })
    };
    let expected = Some(vec!["first".to_owned()]);

    assert_eq!(texts(), expected, "control");
    fs::rename(&folder, base.join("moved")).unwrap();
    symlink(&other, &folder).unwrap();
    assert_eq!(texts(), expected);
}
