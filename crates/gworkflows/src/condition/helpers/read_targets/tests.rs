//! Values come from the Python functions run on the same synthetic inputs on the hub, under an
//! environment holding only `HOME=/synthetic/home/` and `SYN_DIR=/synthetic/dir`. No
//! `/synthetic` path exists, so every hub `cd` probe answers not enterable.

use std::path::{Path, PathBuf};

use gobby_core::hook_ledger::EpochScope;
use serde_json::json;

use super::mask::mask_data_operands;
use super::shell_words::{
    lenient_tokens, literal_path_words, shell_tokens, split_heredoc_bodies, wrapped_commands,
};
use super::*;
use crate::seams::LocalCheckout;
use crate::seams::memory::ScriptedCheckout;

fn environment() -> HostEnvironment {
    HostEnvironment::new([
        ("HOME".to_owned(), "/synthetic/home/".to_owned()),
        ("SYN_DIR".to_owned(), "/synthetic/dir".to_owned()),
    ])
}

fn owned(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

/// Runs `body` over hub reads whose node is never asked.
fn on_hub<R>(body: impl FnOnce(&mut CheckoutReads<'_, ScriptedCheckout>) -> R) -> R {
    let local = LocalCheckout::default();
    let mut node = ScriptedCheckout::new([]);
    let mut reads = CheckoutReads::new(EpochScope::Local, "/synthetic/project", &local, &mut node);
    body(&mut reads)
}

#[test]
fn heredoc_bodies_split_with_the_element_that_reads_them() {
    for (command, text, bodies) in [
        (
            "cat <<'EOF' > out\nline /a\nEOF\necho done",
            "cat <<'EOF' > out\necho done",
            &[("line /a", "cat <<'EOF' > out")][..],
        ),
        (
            "bash <<-\"X\" && ls\n\tcd /t\n\tX\n",
            "bash <<-\"X\" && ls\n",
            &[("\tcd /t", "bash <<-\"X\" &")],
        ),
        (
            "a | b <<\\T; c\nbody\nT",
            "a | b <<\\T; c\n",
            &[("body", "a | b <<\\T;")],
        ),
        ("echo '<<' x", "echo '<<' x", &[]),
        (
            "x=$'a\\'b' <<'E'\nq\nE",
            "x=$'a\\'b' <<'E'\n",
            &[("q", "x=$'a\\'b' <<'E'")],
        ),
        ("# <<'C'\ncat", "# <<'C'\ncat", &[]),
        (
            "echo a#<<'D'\nkeep\nD",
            "echo a#<<'D'\n",
            &[("keep", "echo a#<<'D'")],
        ),
        (
            "a & b <<'E' | c\nz\nE",
            "a & b <<'E' | c\n",
            &[("z", " b <<'E' | c")],
        ),
    ] {
        let split = split_heredoc_bodies(command);
        assert_eq!(split.text, text, "{command:?}");
        let expected: Vec<(String, String)> = bodies
            .iter()
            .map(|(body, segment)| ((*body).to_owned(), (*segment).to_owned()))
            .collect();
        assert_eq!(split.bodies, expected, "{command:?}");
    }
}

#[test]
fn shell_tokens_split_operator_runs_by_text() {
    for (command, expected) in [
        (
            "a&&b||c|&d;(e)>f",
            Some(
                &[
                    "a", "&&", "b", "||", "c", "|&", "d", ";", "(", "e", ")", ">", "f",
                ][..],
            ),
        ),
        ("echo ';' x", Some(&["echo", ";", "x"])),
        ("cmd \\\n arg", Some(&["cmd", "arg"])),
        ("echo \"a b\"'c'", Some(&["echo", "a bc"])),
        ("x '' y", Some(&["x", "", "y"])),
        ("a\nb", Some(&["a", "\n", "b"])),
        ("echo \"q\\\"r\\s\"", Some(&["echo", "q\"r\\s"])),
        ("echo 'unterminated", None),
        ("echo x\\", None),
    ] {
        assert_eq!(
            shell_tokens(command).ok(),
            expected.map(owned),
            "{command:?}"
        );
    }
    assert_eq!(
        lenient_tokens("echo 'unterminated a|b"),
        owned(&["echo", "'unterminated", "a", "b"])
    );
    assert_eq!(lenient_tokens("echo x\\"), owned(&["echo", "x\\"]));
}

#[test]
fn data_operands_are_blanked_and_programs_name_their_paths() {
    for (command, expected) in [
        ("grep -e 'a/b' file.txt", "grep -e       file.txt"),
        ("grep 'x/y' /p/f", "grep       /p/f"),
        ("rg -n 'p/q' src", "rg -n       src"),
        ("sed 's/a\\/b/c/g' /f", "sed              /f"),
        ("sed -i 's/a/b/' /f", "sed -i          /f"),
        ("sed 'y/a/b/' /f", "sed 'y/a/b/' /f"),
        ("jq '.a/b' /f.json", "jq        /f.json"),
        ("jq --arg n 'v/w' '.x' /f", "jq --arg n            /f"),
        ("jq --rawfile n /r '.x' /f", "jq --rawfile n /r      /f"),
        ("python -c 'open(\"/etc/x\")' arg", "python -c /etc/x arg"),
        (
            "uv run python3 -c \"print('~/y z/w')\"",
            "uv run python3 -c '~/y z/w' '~/y'",
        ),
        ("grep -efoo /f", "grep -efoo /f"),
        ("grep 'a' | cat /z", "grep     | cat /z"),
        ("echo 'unterminated", "echo 'unterminated"),
        ("grep '\u{e9}/x' \u{e9}/f", "grep       \u{e9}/f"),
    ] {
        assert_eq!(
            mask_data_operands(command),
            Some(expected.to_owned()),
            "{command:?}"
        );
    }
}

#[test]
fn literal_words_and_wrapped_commands() {
    assert_eq!(
        literal_path_words(
            "open('/a/b'); x = \"rel/p\"; `~/c` ./d ../e (f/g) * item / 'two words ./h'"
        ),
        owned(&["/a/b", "rel/p", "~/c", "./h", "./d", "../e"]),
    );
    for (tokens, expected) in [
        (&["bash", "-x", "-c", "cat /a"][..], &["cat /a"][..]),
        (&["eval", "cat", "/b"], &["cat /b"]),
        (&["/bin/sh", "-ec", "ls"], &["ls"]),
        (&["zsh", "x"], &[]),
        (&["eval"], &[""]),
    ] {
        assert_eq!(
            wrapped_commands(&environment(), &owned(tokens)),
            owned(expected),
            "{tokens:?}"
        );
    }
}

#[test]
fn shell_words_follow_every_place_the_shell_may_be_in() {
    let unknown = UNKNOWN_CWD;
    for (command, expected) in [
        ("cat docs/a.md /abs/b", &["/abs/b", "docs/a.md"][..]),
        (
            "cd /synthetic/other && cat rel.txt",
            &[
                "/synthetic/other",
                "/synthetic/other/cat",
                "/synthetic/other/rel.txt",
            ],
        ),
        (
            "cd sub; cat x/y",
            &[
                "/synthetic/project/sub/cat",
                "/synthetic/project/sub/x/y",
                "x/y",
            ],
        ),
        (
            "(cd /t && cat q/r) && cat s/t",
            &["/t", "/t/cat", "/t/q/r", "q/r", "s/t"],
        ),
        ("bash -c 'cat ./in/x'", &["./in/x"]),
        ("eval cat ./e/x", &[unknown, "./e/x"]),
        ("cat <<'EOF'\n/data/x\nEOF", &[]),
        ("python3 <<'EOF'\nopen('/py/x')\nEOF", &["/py/x"]),
        ("bash <<'EOF'\ncat ./sh/x\nEOF", &["./sh/x"]),
        ("ls @(a|b)/c", &["/c", "@(a|b)/c"]),
        ("cd $X && cat a/b", &[unknown, "a/b"]),
        ("pushd /p; cat k/l", &["/p", "/p/cat", "/p/k/l", "k/l"]),
        ("grep 'a/b' c/d", &["c/d"]),
        ("cd old new; cat z/w", &[unknown, "z/w"]),
        ("setopt autocd; foo; cat m/n", &[unknown, "m/n"]),
        ("X=1 sub/dir; cat o/p", &["o/p", "sub/dir"]),
        ("cat 2>err/x in/y", &["err/x", "in/y"]),
        ("cd; cat h/i", &[unknown, "h/i", "~"]),
        ("cd /a & cat j/k", &["/a", "/a/cat", "/a/j/k", "j/k"]),
        ("{ cd /b; } ; cat u/v", &["/b", "/b/cat", "/b/u/v", "u/v"]),
        (
            "$SYN_DIR/tool x/y",
            &[unknown, "/synthetic/dir/tool", "x/y"],
        ),
        (". ./env.sh", &[unknown, "./env.sh"]),
    ] {
        let words = on_hub(|reads| {
            let environment = environment();
            let mut shell = Shell {
                reads,
                environment: &environment,
                bodies: 0,
                depth: 0,
                scan_failure: None,
            };
            shell.shell_path_words(command, Some(Path::new("/synthetic/project")), false)
        });
        let Ok(mut words) = words else {
            panic!("{command:?} failed");
        };
        words.sort();
        words.dedup();
        assert_eq!(words, owned(expected), "{command:?}");
    }
}

#[test]
fn the_budget_judges_its_last_body_and_refuses_past_it() {
    // Seeded counters stand at each bound, so no input is built that reaches one.
    let walk = |bodies: usize, depth: usize| {
        on_hub(|reads| {
            let environment = environment();
            let mut shell = Shell {
                reads,
                environment: &environment,
                bodies,
                depth,
                scan_failure: None,
            };
            shell.shell_path_words("cat /x", None, false)
        })
        .unwrap_or_else(|_| panic!("a literal word"))
    };
    let unknown = vec![UNKNOWN_CWD.to_owned()];
    assert_eq!(walk(SHELL_BODY_LIMIT - 1, 0), ["/x"]);
    assert_eq!(walk(SHELL_BODY_LIMIT, 0), unknown);
    assert_eq!(walk(0, SHELL_DEPTH_LIMIT - 1), ["/x"]);
    assert_eq!(walk(0, SHELL_DEPTH_LIMIT), unknown);
}

#[test]
fn an_unrepresentable_scan_is_unknown_and_a_rejected_one_is_unmasked() {
    let walk = |failure: ShellParseError| {
        on_hub(|reads| {
            let environment = environment();
            let mut shell = Shell {
                reads,
                environment: &environment,
                bodies: 0,
                depth: 0,
                scan_failure: Some(failure),
            };
            shell.shell_path_words("cat /x", None, false)
        })
        .unwrap_or_else(|_| panic!("a judged body"))
    };
    let unknown = vec![UNKNOWN_CWD.to_owned()];
    assert_eq!(walk(ShellParseError::UnrepresentableAnsiScalar), unknown);
    assert_eq!(walk(ShellParseError::PatternRuntime), unknown);
    assert_eq!(walk(ShellParseError::InvalidAnsiEscape), unknown);
    assert_eq!(walk(ShellParseError::UnclosedQuoteOrEscape), ["/x"]);
    assert_eq!(walk(ShellParseError::NestingLimit), ["/x"]);
}

fn targets(
    event: serde_json::Value,
    tool: serde_json::Value,
    lexical: bool,
) -> Option<Vec<(String, Option<usize>)>> {
    let host = PathHost {
        environment: environment(),
        ..PathHost::default()
    };
    let event = Value::from_json(&event).expect("shallow event");
    let tool = Value::from_json(&tool).expect("shallow tool input");
    on_hub(|reads| tool_read_targets(reads, &host, &event, &tool, lexical))
        .expect("no read fails on the hub")
        .map(|found| {
            found
                .into_iter()
                .map(|(path, start)| (path.to_string_lossy().into_owned(), start))
                .collect()
        })
}

fn expected(rows: &[(&str, Option<usize>)]) -> Option<Vec<(String, Option<usize>)>> {
    Some(
        rows.iter()
            .map(|(path, start)| ((*path).to_owned(), *start))
            .collect(),
    )
}

#[test]
fn tool_read_targets_match_python_on_the_hub() {
    let project = "/synthetic/project";
    let bash = |command: &str| {
        (
            json!({"tool_name": "Bash", "cwd": project}),
            json!({"command": command}),
        )
    };
    for (name, (event, tool), rows) in [
        (
            "read_rel",
            (
                json!({"tool_name": "Read", "cwd": project}),
                json!({"file_path": "docs/note.md"}),
            ),
            expected(&[("/synthetic/project/docs/note.md", None)]),
        ),
        (
            "bash_abs",
            bash("cat /synthetic/project/docs/note.md"),
            expected(&[("/synthetic/project/docs/note.md", None)]),
        ),
        (
            "bash_brace",
            bash("cat docs/{a,b}.md"),
            expected(&[
                ("/synthetic/project/docs/{a,b}.md", None),
                ("/synthetic/project/docs/b.md", None),
                ("/synthetic/project/docs/a.md", None),
            ]),
        ),
        (
            "glob",
            (
                json!({"tool_name": "Glob", "cwd": project}),
                json!({"pattern": "*.md", "path": "src"}),
            ),
            expected(&[
                ("/synthetic/project/src", None),
                ("/synthetic/project/src/*.md", None),
                ("/synthetic/project/src/*.md", Some(4)),
            ]),
        ),
        ("unknown", bash("cd $X && cat a/b"), None),
        (
            "lists",
            (
                json!({"tool_name": "Edit", "cwd": project, "file_paths": ["a", 3, ""]}),
                json!({"canonical_file_paths": ["/c"], "path": "p"}),
            ),
            expected(&[
                ("/synthetic/project/p", None),
                ("/synthetic/project/a", None),
                ("/c", None),
            ]),
        ),
        (
            "dot",
            bash("cat .*"),
            expected(&[
                ("/synthetic/project/.*", None),
                ("/synthetic/project/.*", Some(3)),
                ("/synthetic/project", None),
                ("/synthetic", None),
            ]),
        ),
        (
            "no_event",
            (json!(null), json!({"file_path": "/synthetic/abs"})),
            expected(&[("/synthetic/abs", None)]),
        ),
        (
            "not_dict",
            (json!({"tool_name": "Read"}), json!("text")),
            expected(&[]),
        ),
        ("extglob", bash("cat +(a/b)"), None),
    ] {
        assert_eq!(targets(event, tool, false), rows, "{name}");
    }
    let (event, tool) = bash("cat $SYN_DIR/x/../y*");
    assert_eq!(
        targets(event, tool, true),
        expected(&[("/synthetic/dir/y*", None), ("/synthetic/dir/y*", Some(3))]),
    );
}

#[test]
fn an_enterable_hub_directory_narrows_a_leading_cd() -> std::io::Result<()> {
    let root = tempfile::tempdir()?;
    let entered = root.path().join("entered");
    std::fs::create_dir(&entered)?;
    let entered = entered.canonicalize()?;
    let command = format!("cd {} && cat rel/x", entered.display());
    let words = on_hub(|reads| {
        let environment = environment();
        let mut shell = Shell {
            reads,
            environment: &environment,
            bodies: 0,
            depth: 0,
            scan_failure: None,
        };
        shell.shell_path_words(&command, Some(Path::new("/synthetic/project")), false)
    });
    let Ok(words) = words else {
        panic!("hub reads never fail");
    };
    let anchored: PathBuf = entered.join("rel/x");
    assert!(
        words.contains(&anchored.to_string_lossy().into_owned()),
        "{words:?}"
    );
    assert!(!words.iter().any(|word| word == "rel/x"), "{words:?}");
    Ok(())
}

/// A message fed to `rtk [options] git commit` is data, as for plain Git. Python does not read
/// that form; operator decision, #27661.
#[test]
fn a_commit_through_rtk_reads_its_heredoc_as_data() {
    let environment = environment();
    let consumer = |command: &str| data_consumer(&environment, &lenient_tokens(command));
    for command in [
        "git commit -F -",
        "rtk git commit -F -",
        "/opt/tools/rtk --skip-env -vv git commit -F -",
    ] {
        assert!(consumer(command), "{command}");
    }
    for command in ["rtk git push", "rtk grep git commit", "rtk git commit | sh"] {
        assert!(!consumer(command), "{command}");
    }
}
