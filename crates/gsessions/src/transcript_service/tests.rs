use std::fs;
use std::os::unix::fs::symlink;

use serde_json::json;
use uuid::Uuid;

use super::{
    SessionRow, TranscriptReference, TranscriptRoots, WindowOrder, WindowRequest, render_reference,
};

#[path = "../../tests/support/session_row.rs"]
pub(crate) mod session_row;

/// Text comes from the transcript, the model from its settings file, and the input tokens are
/// its own settings' count less its parent's.
#[test]
fn a_reference_renders_the_transcript_it_resolved() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let root = base.join("root");
    let folder = root.join("day");
    let other = base.join("other");
    for (directory, label, parent_tokens) in [(&folder, "first", 40), (&other, "second", 90)] {
        fs::create_dir_all(directory).unwrap();
        let start = json!({
            "type": "session_start", "id": "session", "version": 2, "parent": "parent",
        });
        let message = json!({
            "type": "message", "id": "message-1", "timestamp": "2026-08-27T12:00:00Z",
            "message": {"role": "assistant", "content": [{"type": "text", "text": label}]},
        });
        let settings = json!({
            "model": format!("{label}-model"), "tokenUsage": {"inputTokens": 100},
        });
        let parent = json!({"tokenUsage": {"inputTokens": parent_tokens}});
        for (name, text) in [
            ("session.jsonl", format!("{start}\n{message}\n")),
            ("session.settings.json", settings.to_string()),
            ("parent.settings.json", parent.to_string()),
        ] {
            fs::write(directory.join(name), text).unwrap();
        }
    }
    let machine = Uuid::from_u128(7);
    let primary = folder.join("session.jsonl");
    let mut row = session_row::row(machine, Some(&primary), "session");
    row.source = "droid".to_owned();
    let archive_dir = base.join("archives");
    let roots = [root];
    let resolve = || {
        let roots = TranscriptRoots {
            transcript_roots: &roots,
            archive_dir: &archive_dir,
        };
        TranscriptReference::from_session_row(&row, machine, &roots).unwrap()
    };
    let render = |reference| {
        let request = WindowRequest {
            order: WindowOrder::Head,
            offset: 0,
            limit: 10,
            max_span: None,
        };
        render_reference(Some(reference), None, "droid", "session", request)
            .unwrap()
            .into_iter()
            .map(|message| {
                let tokens = message.usage.map(|usage| usage.input_tokens);
                (message.content, message.model, tokens)
            })
            .collect::<Vec<_>>()
    };
    let expected = vec![("first".to_owned(), Some("first-model".to_owned()), Some(60))];

    assert_eq!(render(resolve()), expected);
    let reference = resolve();
    fs::rename(&folder, base.join("moved")).unwrap();
    symlink(&other, &folder).unwrap();
    assert_eq!(render(reference), expected);
}
