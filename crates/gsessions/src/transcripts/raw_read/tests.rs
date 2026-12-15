use std::fs;
use std::os::unix::fs::symlink;

use super::ConfinedPrimary;

#[test]
fn droid_supplementals_come_from_the_folder_the_primary_resolved_to() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let root = base.join("root");
    let folder = root.join("day");
    let other = base.join("other");
    for (directory, parent) in [(&folder, "first"), (&other, "second")] {
        fs::create_dir_all(directory).unwrap();
        fs::write(
            directory.join("session.jsonl"),
            format!("{{\"type\":\"session_start\",\"id\":\"session\",\"parent\":\"{parent}\"}}\n"),
        )
        .unwrap();
        fs::write(
            directory.join(format!("{parent}.jsonl")),
            format!("{{\"type\":\"session_start\",\"id\":\"{parent}\"}}\n"),
        )
        .unwrap();
    }
    let expected = vec![folder.join("first.jsonl")];

    let confined = ConfinedPrimary::new(folder.join("session.jsonl"), &[root]).unwrap();
    assert_eq!(confined.supplementals("droid").unwrap(), expected);
    fs::rename(&folder, base.join("moved")).unwrap();
    symlink(&other, &folder).unwrap();
    assert_eq!(confined.supplementals("droid").ok(), Some(expected));
}

#[test]
fn claude_supplementals_come_from_the_folder_the_primary_resolved_to() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let root = base.join("root");
    let folder = root.join("day");
    let other = base.join("other");
    for (directory, agent) in [(&folder, "agent-first"), (&other, "agent-second")] {
        let agents = directory.join("session/subagents");
        fs::create_dir_all(&agents).unwrap();
        fs::write(directory.join("session.jsonl"), "{}\n").unwrap();
        fs::write(agents.join(format!("{agent}.jsonl")), "{}\n").unwrap();
    }
    let expected = vec![folder.join("session/subagents/agent-first.jsonl")];

    let confined = ConfinedPrimary::new(folder.join("session.jsonl"), &[root]).unwrap();
    assert_eq!(confined.supplementals("claude").unwrap(), expected);
    fs::rename(&folder, base.join("moved")).unwrap();
    symlink(&other, &folder).unwrap();
    assert_eq!(confined.supplementals("claude").ok(), Some(expected));
}
