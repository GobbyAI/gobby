//! `rtk [options] git …` runs Git, so it is classified as the same plain `git …` call.
//!
//! The Python normalizer does not do this; the difference is an operator decision (#27661).

use std::path::Path;
use std::process::Command;

use gobby_core::hook_ledger::EpochScope;
use gobby_workflows::matching::patterns::compile;
use gobby_workflows::matching::{CommandPatterns, CommandSelection, command_patterns_match};
use gobby_workflows::normalize::normalize_tool_fields;
use gobby_workflows::seams::memory::ScriptedCheckout;
use gobby_workflows::seams::{CheckoutReads, LocalCheckout};
use serde_json::{Map, Value, json};

/// Every spelling rtk accepts before its `git` subcommand.
const RTK_GIT: [&str; 7] = [
    "rtk git",
    "/opt/tools/rtk git",
    "rtk -v git",
    "rtk -vvv git",
    "rtk --verbose git",
    "rtk --skip-env git",
    "rtk --skip-env -v git",
];

fn repository() -> tempfile::TempDir {
    let folder = tempfile::tempdir().expect("fixture folder");
    let status = Command::new("git")
        .args(["init", "--quiet", "--template="])
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", folder.path().join("gitconfig"))
        .current_dir(folder.path())
        .status()
        .expect("fixture git init starts");
    assert!(status.success(), "fixture git init succeeds");
    std::fs::write(folder.path().join("tracked.rs"), "fn fixture() {}\n").expect("fixture file");
    folder
}

/// The normalized fields of a shell call, without the command text itself.
fn classified(root: &Path, command: &str) -> Map<String, Value> {
    let root = root.to_str().expect("text path");
    let local = LocalCheckout::default();
    let mut node = ScriptedCheckout::default();
    let mut reads = CheckoutReads::new(EpochScope::Local, root, &local, &mut node);
    let mut data = json!({
        "tool_name": "Bash",
        "tool_input": {"command": command},
        "cwd": root,
    })
    .as_object()
    .expect("fixture object")
    .clone();
    normalize_tool_fields(&mut reads, &mut data, false).expect("shell call normalizes");
    for text in ["tool_input", "_raw_tool_input", "command"] {
        data.remove(text);
    }
    data
}

fn assert_same_as_plain(arguments: &[&str]) {
    let folder = repository();
    for arguments in arguments {
        let plain = classified(folder.path(), &format!("git {arguments}"));
        for spelling in RTK_GIT {
            let command = format!("{spelling} {arguments}");
            assert_eq!(classified(folder.path(), &command), plain, "{command}");
        }
    }
}

#[test]
fn an_operation_that_can_conflict_names_its_folder() {
    let folder = repository();
    let root = folder.path().canonicalize().expect("canonical root");
    let root = root.to_str().expect("text path");
    for operation in [
        "merge topic",
        "rebase topic",
        "cherry-pick abc1234",
        "revert abc1234",
        "pull origin topic",
    ] {
        for spelling in RTK_GIT {
            for command in [
                format!("{spelling} {operation}"),
                format!("cd {root} && {spelling} {operation}"),
            ] {
                assert_eq!(
                    classified(folder.path(), &command).get("canonical_git_operation_roots"),
                    Some(&json!([root])),
                    "{command}"
                );
            }
        }
    }
}

#[test]
fn a_history_or_remote_operation_is_a_git_mutation() {
    assert_same_as_plain(&[
        "merge topic",
        "commit -m sample",
        "push origin topic",
        "reset --hard HEAD~1",
        "stash",
        "branch -D topic",
        "worktree remove ../other",
    ]);
}

#[test]
fn a_path_operation_names_its_files() {
    assert_same_as_plain(&[
        "add tracked.rs",
        "rm tracked.rs",
        "mv tracked.rs moved.rs",
        "restore tracked.rs",
        "checkout -- tracked.rs",
        "apply change.patch",
    ]);
}

#[test]
fn a_read_stays_a_read() {
    assert_same_as_plain(&[
        "status --short",
        "log -1",
        "diff -- tracked.rs",
        "grep fixture tracked.rs",
        "show HEAD:tracked.rs",
    ]);
}

#[test]
fn a_global_git_option_still_selects_the_folder() {
    let folder = repository();
    let root = folder.path().to_str().expect("text path");
    let elsewhere = tempfile::tempdir().expect("second folder");
    let plain = classified(elsewhere.path(), &format!("git -C {root} merge topic"));
    assert!(
        plain.contains_key("canonical_git_operation_roots"),
        "the plain call names the folder"
    );
    let wrapped = classified(elsewhere.path(), &format!("rtk git -C {root} merge topic"));
    assert_eq!(wrapped, plain);
}

/// Git behind an unknown option counts where that restricts the call and proves nothing for it.
#[test]
fn an_unknown_rtk_option_marks_a_mutation_and_never_a_read() {
    let folder = repository();
    for option in ["--unknown", "--unknown value"] {
        let merge = classified(folder.path(), &format!("rtk {option} git merge topic"));
        assert_eq!(merge.get("canonical_git_mutation"), Some(&json!(true)));
        assert_eq!(merge.get("canonical_git_operation_roots"), None);
        let status = classified(folder.path(), &format!("rtk {option} git status --short"));
        assert_eq!(status.get("canonical_read_only"), Some(&json!(false)));
    }
}

fn selection(command: &str, subcommand: &str) -> CommandSelection {
    let pattern = compile(&format!(
        r"(?:^|[;&|(`\n])\s*(?:[^\s;&|]*/)?git\s+{subcommand}\b"
    ))
    .expect("fixture pattern compiles");
    command_patterns_match(
        command,
        &CommandPatterns {
            pattern: Some(&pattern),
            not_pattern: None,
            mask_quoted: false,
            resolve_uv_run: true,
        },
    )
    .expect("fixture pattern searches")
}

#[test]
fn a_rule_pattern_anchored_on_git_selects_it() {
    for spelling in RTK_GIT {
        for command in [
            format!("{spelling} push --force origin topic"),
            format!("cd /repo && {spelling} push"),
            format!("SAMPLE=1 {spelling} push"),
            format!("timeout 5 {spelling} push"),
            format!("sh -c '{spelling} push'"),
        ] {
            assert_eq!(
                selection(&command, "push"),
                CommandSelection::Selected,
                "{command}"
            );
        }
    }
}

/// An option this code does not know must not hide the Git call behind it. The option may take the
/// next word as its value, so any later `git` word counts.
#[test]
fn an_unknown_rtk_option_before_git_still_counts_as_git() {
    for command in [
        "rtk --unknown git push",
        "rtk -x git push",
        "rtk --unknown=value git push",
        "rtk -v --unknown git push",
        "rtk --unknown value git push",
        "rtk --skip-env --unknown value -v git push",
    ] {
        assert_eq!(
            selection(command, "push"),
            CommandSelection::Selected,
            "{command}"
        );
    }
}

#[test]
fn text_and_other_rtk_commands_are_not_git() {
    for command in [
        "echo rtk git push",
        "rtk grep 'git push' notes.txt",
        "rtk read git push",
        "rtk -v read git push",
        "rtk --unknown grep 'git push' notes.txt",
        "rtk",
        "rtk -v",
    ] {
        assert_eq!(
            selection(command, "push"),
            CommandSelection::Unmatched,
            "{command}"
        );
    }
}
