use std::fs;
use std::path::Path;
use std::sync::Arc;

use gobby_core::config::public_config_schema;
use gobby_core::family::ConfigEpoch;
use serde_json::{Value, json};

use super::{
    CLAUDE_PROJECT_ESCAPE, DROID_PARENT_ID, DiscoveryContext, DiscoveryOptions, TRANSCRIPT_FOLDERS,
    TranscriptFolders, find_hook_transcript_replacement, find_transcript_on_disk,
    usable_hook_transcript,
};

#[test]
fn hook_recheck_falls_back_to_the_bound_direct_path() -> std::io::Result<()> {
    let home = tempfile::tempdir()?;
    let folders = TranscriptFolders::new(home.path(), None);
    let expected = home.path().join(".claude/projects/-fixture/thread.jsonl");
    fs::create_dir_all(expected.parent().unwrap())?;
    fs::write(&expected, "{}\n")?;
    let unrelated = home.path().join("other.jsonl");
    fs::write(&unrelated, "{}\n")?;
    let discovered = find_hook_transcript_replacement(
        Some(&folders),
        "claude",
        "thread",
        Some(Path::new("/fixture")),
        Some(&unrelated),
    )?;
    assert_eq!(discovered.as_deref(), Some(expected.as_path()));
    assert!(usable_hook_transcript(&expected));
    Ok(())
}

/// Writes a Codex rollout whose header names `thread` at `path`, creating its folders.
fn codex_rollout(path: &Path, thread: &str) -> std::io::Result<()> {
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(
        path,
        json!({"type": "session_meta", "payload": {"id": thread, "originator": "fixture"}})
            .to_string(),
    )
}

/// A temporary home, its folders, and a rollout path under its Codex root.
fn codex_home() -> std::io::Result<(tempfile::TempDir, TranscriptFolders, std::path::PathBuf)> {
    let home = tempfile::tempdir()?;
    let folders = TranscriptFolders::new(home.path(), None);
    let inside = home
        .path()
        .join(".codex/sessions/2026/12/17/rollout-thread.jsonl");
    Ok((home, folders, inside))
}

#[test]
fn hook_recheck_rejects_reported_codex_paths_for_another_thread() -> std::io::Result<()> {
    let (_home, folders, reported) = codex_home()?;
    codex_rollout(&reported, "other")?;
    assert_eq!(
        find_hook_transcript_replacement(Some(&folders), "codex", "thread", None, Some(&reported))?,
        None
    );
    Ok(())
}

#[test]
fn hook_recheck_accepts_a_reported_codex_path_under_the_codex_root() -> std::io::Result<()> {
    let (_home, folders, reported) = codex_home()?;
    codex_rollout(&reported, "thread")?;
    assert_eq!(
        find_hook_transcript_replacement(Some(&folders), "codex", "thread", None, Some(&reported))?,
        Some(reported)
    );
    Ok(())
}

#[test]
fn hook_recheck_rejects_reported_codex_paths_outside_the_codex_root() -> std::io::Result<()> {
    let (home, folders, _) = codex_home()?;
    let reported = home.path().join("elsewhere/rollout-thread.jsonl");
    codex_rollout(&reported, "thread")?;
    assert_eq!(
        find_hook_transcript_replacement(Some(&folders), "codex", "thread", None, Some(&reported))?,
        None
    );
    Ok(())
}

#[test]
fn hook_recheck_rejects_reported_codex_paths_without_folders() -> std::io::Result<()> {
    let (_home, _, reported) = codex_home()?;
    codex_rollout(&reported, "thread")?;
    assert_eq!(
        find_hook_transcript_replacement(None, "codex", "thread", None, Some(&reported))?,
        None
    );
    Ok(())
}

#[test]
fn hook_recheck_rejects_reported_codex_paths_that_climb_out_of_the_root() -> std::io::Result<()> {
    let (home, folders, _) = codex_home()?;
    codex_rollout(
        &home.path().join("elsewhere/rollout-thread.jsonl"),
        "thread",
    )?;
    fs::create_dir_all(home.path().join(".codex/sessions"))?;
    let reported = home
        .path()
        .join(".codex/sessions/../../elsewhere/rollout-thread.jsonl");
    assert_eq!(
        find_hook_transcript_replacement(Some(&folders), "codex", "thread", None, Some(&reported))?,
        None
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn hook_recheck_rejects_reported_codex_links_that_leave_the_root() -> std::io::Result<()> {
    let (home, folders, reported) = codex_home()?;
    let outside = home.path().join("elsewhere/rollout-thread.jsonl");
    codex_rollout(&outside, "thread")?;
    fs::create_dir_all(reported.parent().unwrap())?;
    std::os::unix::fs::symlink(&outside, &reported)?;
    assert_eq!(
        find_hook_transcript_replacement(Some(&folders), "codex", "thread", None, Some(&reported))?,
        None
    );
    Ok(())
}

#[test]
fn claude_escape_replaces_each_non_ascii_alphanumeric_character() {
    assert_eq!(
        CLAUDE_PROJECT_ESCAPE.replace_all("/Work/a_b-élan 2", "-"),
        "-Work-a-b--lan-2"
    );
}

#[test]
fn droid_parent_id_matches_the_complete_ascii_identifier() {
    for id in ["a", "7", "a-B_2"] {
        assert!(DROID_PARENT_ID.is_match(id), "{id:?}");
    }
    for id in ["", "-a", "_a", "a.b", "../b", "a/b", "a\nb", "a\n", "é"] {
        assert!(!DROID_PARENT_ID.is_match(id), "{id:?}");
    }
}

#[test]
fn discovery_rejects_external_ids_that_are_dot_components() -> std::io::Result<()> {
    for source in ["claude", "codex", "droid", "grok", "agy"] {
        for id in [".", ".."] {
            for context in [DiscoveryContext::Hook, DiscoveryContext::Recovery] {
                assert_eq!(
                    find_transcript_on_disk(
                        &TranscriptFolders::new(Path::new("unused"), None),
                        source,
                        id,
                        DiscoveryOptions {
                            context,
                            cwd: None,
                            // An unrefused ID would fail before any filesystem lookup.
                            max_age_days: 0,
                        },
                    )?,
                    None,
                    "{source} {id} {context:?}",
                );
            }
        }
    }
    Ok(())
}

#[test]
fn each_folder_key_is_a_nullable_string_setting() {
    let schema = public_config_schema();
    let actual = TRANSCRIPT_FOLDERS.map(|(_, key, _)| {
        let setting = &schema["properties"][key];
        (
            key,
            setting["type"].clone(),
            setting.get("default").cloned(),
        )
    });
    let expected =
        TRANSCRIPT_FOLDERS.map(|(_, key, _)| (key, json!(["string", "null"]), Some(Value::Null)));
    assert_eq!(actual, expected);
}

/// Each source has the same transcript in its default folder and in a moved one.
#[test]
fn discovery_and_roots_use_the_configured_folder() -> std::io::Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path().join("home");
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (index, (source, key, default)) in TRANSCRIPT_FOLDERS.into_iter().enumerate() {
        let file = match source {
            "codex" => "2026/08/27/rollout-session.jsonl",
            "grok" => "project/session/updates.jsonl",
            "agy" => "session/.system_generated/logs/transcript_full.jsonl",
            _ => "project/session.jsonl",
        };
        let default = home.join(default);
        let moved = temp.path().join("moved").join(source);
        for folder in [&default, &moved] {
            let path = folder.join(file);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, "{}\n")?;
        }
        for (value, folder) in [
            (Value::Null, &default),
            (json!(""), &default),
            (json!(moved), &moved),
        ] {
            let mut config = ConfigEpoch::unpublished();
            Arc::make_mut(&mut config.active_values).insert(key.into(), value);
            let folders = TranscriptFolders::new(&home, Some(&config));
            let options = DiscoveryOptions {
                context: DiscoveryContext::Recovery,
                cwd: None,
                max_age_days: 90,
            };
            let found = find_transcript_on_disk(&folders, source, "session", options)?;
            actual.push((source, found, folders.roots()[index].clone()));
            expected.push((source, Some(folder.join(file)), folder.clone()));
        }
    }
    assert_eq!(actual, expected);
    Ok(())
}
