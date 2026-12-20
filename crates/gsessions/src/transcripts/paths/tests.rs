use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_core::config::public_config_schema;
use gobby_core::family::ConfigEpoch;
use serde_json::{Value, json};

use super::{
    CLAUDE_PROJECT_ESCAPE, DROID_PARENT_ID, DiscoveryContext, DiscoveryOptions, TRANSCRIPT_FOLDERS,
    TranscriptFolders, find_deferred_hook_transcript, find_hook_transcript_replacement,
    find_transcript_on_disk, usable_hook_transcript,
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
    assert!(usable_hook_transcript(Some(&folders), "claude", &expected));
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

/// The two CLIs whose transcript a start records from its folder, with `thread`'s file there.
const LAYOUTS: [(&str, &str); 2] = [
    (
        "agy",
        ".gemini/antigravity-cli/brain/thread/.system_generated/logs/transcript_full.jsonl",
    ),
    ("droid", ".factory/sessions/project/thread.jsonl"),
];

/// What the hook recheck, then the start's own lookup, find for `thread`.
fn hook_lookups(
    folders: &TranscriptFolders,
    source: &str,
    reported: Option<&Path>,
) -> std::io::Result<[Option<PathBuf>; 2]> {
    Ok([
        find_hook_transcript_replacement(Some(folders), source, "thread", None, reported)?,
        find_deferred_hook_transcript(folders, source, "thread", None, reported, None),
    ])
}

fn transcript(path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(path, "{}\n")
}

#[test]
fn hook_lookups_accept_a_reported_agy_or_droid_transcript() -> std::io::Result<()> {
    for (source, layout) in LAYOUTS {
        let home = tempfile::tempdir()?;
        let folders = TranscriptFolders::new(home.path(), None);
        let inside = home.path().join(layout);
        transcript(&inside)?;
        let found = hook_lookups(&folders, source, Some(&inside))?;
        assert_eq!(
            found,
            [Some(inside.clone()), Some(inside.clone())],
            "{source}"
        );
        let reused =
            find_deferred_hook_transcript(&folders, source, "thread", None, None, Some(&inside));
        assert_eq!(reused, Some(inside), "{source} stored");
    }
    Ok(())
}

/// An AGY layout names one file. A Droid one needs its project folder, which only a report names.
#[test]
fn hook_lookups_find_an_unreported_transcript_for_agy_alone() -> std::io::Result<()> {
    for (source, layout) in LAYOUTS {
        let home = tempfile::tempdir()?;
        let folders = TranscriptFolders::new(home.path(), None);
        let inside = home.path().join(layout);
        transcript(&inside)?;
        let expected = (source == "agy").then_some(inside);
        let found = hook_lookups(&folders, source, None)?;
        assert_eq!(found, [expected.clone(), expected], "{source}");
    }
    Ok(())
}

#[test]
fn hook_lookups_reject_agy_and_droid_paths_that_are_not_the_threads_own() -> std::io::Result<()> {
    for (source, layout) in LAYOUTS {
        let home = tempfile::tempdir()?;
        let folders = TranscriptFolders::new(home.path(), None);
        let outside = home.path().join("elsewhere/thread.jsonl");
        let other = home.path().join(layout.replace("thread", "other"));
        for path in [outside, other] {
            transcript(&path)?;
            let found = hook_lookups(&folders, source, Some(&path))?;
            assert_eq!(found, [None, None], "{source} {}", path.display());
            let reused =
                find_deferred_hook_transcript(&folders, source, "thread", None, None, Some(&path));
            assert_eq!(reused, None, "{source} stored {}", path.display());
        }
    }
    Ok(())
}

/// Neither a linked transcript nor one in a linked folder is followed out of the root.
#[cfg(unix)]
#[test]
fn hook_lookups_reject_agy_and_droid_links_that_leave_the_root() -> std::io::Result<()> {
    for (source, layout) in LAYOUTS {
        for linked_folder in [false, true] {
            let home = tempfile::tempdir()?;
            let folders = TranscriptFolders::new(home.path(), None);
            let inside = home.path().join(layout);
            let outside = home
                .path()
                .join("elsewhere")
                .join(inside.file_name().unwrap());
            transcript(&outside)?;
            let (link, target) = if linked_folder {
                (inside.parent().unwrap(), outside.parent().unwrap())
            } else {
                (inside.as_path(), outside.as_path())
            };
            fs::create_dir_all(link.parent().unwrap())?;
            std::os::unix::fs::symlink(target, link)?;
            assert!(inside.is_file(), "the link leads to a transcript");
            let found = hook_lookups(&folders, source, Some(&inside))?;
            assert_eq!(found, [None, None], "{source}, folder {linked_folder}");
        }
    }
    Ok(())
}

/// A linked project folder is discovered only while it stays inside the source's own root.
#[cfg(unix)]
#[test]
fn hook_recheck_confines_linked_claude_and_grok_project_folders() -> std::io::Result<()> {
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (source, root, project, file) in [
        ("claude", ".claude/projects", "-fixture", "thread.jsonl"),
        (
            "grok",
            ".grok/sessions",
            "%2Ffixture",
            "thread/updates.jsonl",
        ),
    ] {
        for (target, inside) in [("elsewhere", false), (root, true)] {
            let home = tempfile::tempdir()?;
            let folders = TranscriptFolders::new(home.path(), None);
            let target = home.path().join(target).join("target");
            transcript(&target.join(file))?;
            let link = home.path().join(root).join(project);
            fs::create_dir_all(link.parent().unwrap())?;
            std::os::unix::fs::symlink(&target, &link)?;
            let reported = link.join(file);
            assert!(reported.is_file(), "the link leads to a transcript");
            let cwd = Some(Path::new("/fixture"));
            let found =
                find_hook_transcript_replacement(Some(&folders), source, "thread", cwd, None)?;
            actual.push((source, inside, found));
            expected.push((source, inside, inside.then_some(reported)));
        }
    }
    assert_eq!(actual, expected);
    Ok(())
}

/// A stored path is reused only as a transcript of its own source's root.
#[cfg(unix)]
#[test]
fn a_stored_path_is_reusable_only_under_its_sources_own_root() -> std::io::Result<()> {
    let home = tempfile::tempdir()?;
    let folders = TranscriptFolders::new(home.path(), None);
    let projects = home.path().join(".claude/projects");
    let ordinary = projects.join("project/thread.jsonl");
    let codex = home.path().join(".codex/sessions/rollout-thread.jsonl");
    let outside = home.path().join("elsewhere/thread.jsonl");
    for path in [&ordinary, &codex, &outside] {
        transcript(path)?;
    }
    let link = |target: &Path, name: &str| {
        let link = projects.join(name);
        std::os::unix::fs::symlink(target.parent().unwrap(), &link).map(|()| link)
    };
    let linked_in = link(&ordinary, "in")?.join("thread.jsonl");
    let linked_out = link(&outside, "out")?.join("thread.jsonl");
    let folders = Some(&folders);
    let cases = [
        ("an ordinary file", folders, "claude", &ordinary, true),
        (
            "a folder linked inside",
            folders,
            "claude",
            &linked_in,
            true,
        ),
        ("a folder linked out", folders, "claude", &linked_out, false),
        ("a file outside", folders, "claude", &outside, false),
        ("another source's root", folders, "claude", &codex, false),
        (
            "a source without its root",
            folders,
            "grok",
            &ordinary,
            false,
        ),
        ("an unknown source", folders, "unknown", &ordinary, false),
        ("no folders", None, "claude", &ordinary, false),
    ];
    let actual = cases.map(|(name, folders, source, path, _)| {
        (name, usable_hook_transcript(folders, source, path))
    });
    assert_eq!(actual, cases.map(|(name, .., usable)| (name, usable)));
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
