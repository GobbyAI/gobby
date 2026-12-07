//! Hand tests for the pair 6 segment classifiers. Every expectation was printed by the
//! Python functions these classifiers port; each refusal has a positive control.

use super::pair6::{ReplayInterpreters, ReplayNavigation, metadata_json};
use crate::normalize::archives::classify_archive_command;
use crate::normalize::commands::{
    CommandInputs, LeadingLiteralBindings, classify_base_command, literal_assignment_values,
    plain_loop_binding_reference, shell_segment_preserves_loop_binding,
    unresolved_execution_metadata, unwrap_execution_command,
};
use crate::normalize::compound::{scan_function_program, shell_function_bodies};
use crate::normalize::interpreter_segments::{
    InlineProgram, InterpreterSource, PythonExecution, PythonMutationEvidence,
};
use crate::normalize::navigation::{Navigation, ReadScope, SourceRead};
use crate::normalize::operands::file_transfer_paths;
use crate::normalize::patch::classify_patch;
use crate::normalize::perl::perl_inplace_operands;
use crate::normalize::pipeline::{
    interpreter_reads_program_from_stdin, is_neutral_echo_segment, is_read_only_pipeline_stage,
    stdin_program_interpreter,
};
use crate::normalize::sed::classify_sed_segment;
use crate::normalize::segments::{
    Confidence, SegmentKind, ShellSegmentMetadata, compound_stage_start, pipeline_read_indices,
    split_shell_segments,
};
use crate::normalize::stdin::shell_stdin_arguments;
use crate::normalize::syntax::ShellText;
use crate::normalize::{
    ShellDialect, ShellParseError, ShellToken, scan_shell_command, tokenize_shell_command,
};
use crate::seams::memory::ScriptedCheckout;
use crate::seams::{CheckoutReadError, CheckoutReads, LocalCheckout};
use gobby_core::hook_ledger::EpochScope;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::Path;

fn words(items: &[&str]) -> Vec<String> {
    items.iter().map(|&item| item.to_owned()).collect()
}

fn tokens(text: &str) -> Vec<ShellToken> {
    tokenize_shell_command(text, None).expect("literal shell input")
}

fn values(tokens: &[ShellToken]) -> Vec<String> {
    tokens.iter().map(|token| token.value.clone()).collect()
}

/// Run `body` with checkout reads rooted at `root` and the given trait inputs.
fn with_reads<T>(
    root: &str,
    navigation: &mut dyn Navigation,
    interpreters: &mut dyn InterpreterSource,
    body: impl FnOnce(&mut CommandInputs<'_, '_, ScriptedCheckout>) -> Result<T, CheckoutReadError>,
) -> T {
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::new([]);
    let mut reads = CheckoutReads::new(EpochScope::Local, root, &local, &mut backend);
    let bindings = BTreeMap::new();
    let mut inputs = CommandInputs {
        reads: &mut reads,
        navigation,
        interpreters,
        bindings: &bindings,
    };
    body(&mut inputs).expect("hub-local checkout read")
}

fn base_command(
    parts: &[&str],
    navigation: &mut dyn Navigation,
    interpreters: &mut dyn InterpreterSource,
) -> ShellSegmentMetadata {
    with_reads("/", navigation, interpreters, |inputs| {
        classify_base_command(
            &words(parts),
            Some("/repo"),
            false,
            None,
            None,
            false,
            inputs,
        )
    })
}

/// Python's metadata JSON with the temporary checkout spelled `{cwd}`.
fn python_metadata(text: &str, cwd: &Path) -> Value {
    let text = text.replace("{cwd}", &cwd.to_string_lossy());
    serde_json::from_str(&text).expect("Python metadata JSON")
}

/// A segment's token values, separator, stderr pipe and per-token quoting.
type SegmentShape = (Vec<String>, Option<String>, bool, Vec<bool>);

#[test]
fn segments_preserve_order_and_quoted_control() {
    let observed = |text: &str| -> Vec<SegmentShape> {
        split_shell_segments(&tokens(text))
            .into_iter()
            .map(|segment| {
                (
                    values(&segment.tokens),
                    segment.separator_before,
                    segment.stderr_pipe,
                    segment.tokens.iter().map(|token| token.quoted).collect(),
                )
            })
            .collect()
    };
    let segment = |items: &[&str], separator: Option<&str>, stderr, quoted: &[bool]| {
        (
            words(items),
            separator.map(str::to_owned),
            stderr,
            quoted.to_vec(),
        )
    };
    assert_eq!(
        observed("echo '|' |&\n cat &&\n printf ok"),
        [
            segment(&["echo", "|"], None, false, &[false, true]),
            segment(&["cat"], Some("|"), true, &[false]),
            segment(&["printf", "ok"], Some("&&"), false, &[false, false]),
        ]
    );
    assert_eq!(
        observed("a; b || c & d | e"),
        [
            segment(&["a"], None, false, &[false]),
            segment(&["b"], Some(";"), false, &[false]),
            segment(&["c"], Some("||"), false, &[false]),
            segment(&["d"], Some("&"), false, &[false]),
            segment(&["e"], Some("|"), false, &[false]),
        ]
    );
}

#[test]
fn binding_patterns_match_python_cases() {
    // `_BOUND_ASSIGNMENT_VALUE` (`_normalization_bindings.py:132-135`): the named
    // backreference closes only the quote it opened, under `fullmatch`.
    let bound = BTreeMap::from([
        ("ROOT".to_owned(), "/r".to_owned()),
        ("R²".to_owned(), "/u".to_owned()),
    ]);
    for (raw_value, expected) in [
        ("$ROOT/src", Some("/r/src")),
        ("\"${ROOT}/src\"", Some("/r/src")),
        ("\"$ROOT\"", Some("/r")),
        ("${R²}/src", Some("/u/src")),
        ("\"$ROOT/src", None),
        ("$ROOT/src\"", None),
        ("x$ROOT/src", None),
        ("${R\u{301}}/src", None),
        ("$ROOT/src\n", None),
    ] {
        let raw = format!("A={raw_value}");
        assert_eq!(
            literal_assignment_values(&words(&["A=value"]), &[raw], Some(&bound)),
            Some(vec![("A".to_owned(), expected.map(str::to_owned))]),
            "{raw_value:?}"
        );
    }
    // The runtime assignment pattern (`:229`) is searched, with an ASCII lookbehind and
    // the variable escaped.
    for (word, variable, preserved) in [
        ("prefix D[2]+=x", "D", false),
        ("prefixD=x", "D", true),
        ("éD=x", "D", false),
        ("D+=x", "D", false),
        ("D.x=x", "D.x", false),
        ("Dxx=x", "D.x", true),
        // `re.search` retries every start: the second `aéa` follows `é`, outside the
        // ASCII lookbehind, so the overlapping occurrence rebinds.
        ("aéaéa=/etc", "aéa", false),
    ] {
        assert_eq!(
            shell_segment_preserves_loop_binding(&words(&["echo", word]), variable, true),
            preserved,
            "{word:?}"
        );
    }
    // `_plain_loop_binding_reference` (`:196-213`) uses `fullmatch`; its suffix may hold
    // a newline because the class, not `$`, ends it.
    for (path, raw, expected) in [
        ("$ROOT/src", "\"$ROOT/src\"", Some(("ROOT", "/src"))),
        ("${ROOT}/src", "\"${ROOT}/src\"", Some(("ROOT", "/src"))),
        ("$ROOT/s\nrc", "\"$ROOT/s\nrc\"", Some(("ROOT", "/s\nrc"))),
        ("x$ROOT/src", "\"x$ROOT/src\"", None),
        ("$ROOT/src$X", "\"$ROOT/src$X\"", None),
        ("$ROOT/src", "$ROOT/src", None),
    ] {
        assert_eq!(
            plain_loop_binding_reference(path, &words(&["cat", path]), &words(&["cat", raw])),
            expected.map(|(variable, suffix)| (variable.to_owned(), suffix.to_owned())),
            "{path:?}"
        );
    }
}

#[test]
fn leading_literal_bindings_reach_only_the_first_command() {
    let run = |steps: &[(&[&str], Option<&str>, Option<&str>)]| -> Vec<BTreeMap<String, String>> {
        let mut leading = LeadingLiteralBindings::default();
        steps
            .iter()
            .map(|&(items, before, after)| {
                leading.segment(&words(items), &words(items), before, after)
            })
            .collect()
    };
    let none = BTreeMap::new;
    let bound = BTreeMap::from([
        ("ROOT".to_owned(), "/r".to_owned()),
        ("DIR".to_owned(), "/d".to_owned()),
        ("N".to_owned(), "2".to_owned()),
    ]);
    assert_eq!(
        run(&[
            (&["ROOT=/r"], None, Some("&&")),
            (&["DIR=/d", "N=2"], Some("&&"), Some("&&")),
            (&["cat", "x"], Some("&&"), Some(";")),
            (&["cat", "y"], Some(";"), None),
        ]),
        [none(), none(), bound, none()]
    );
    assert_eq!(
        run(&[
            (&["A=/a"], None, Some("|")),
            (&["cat", "x"], Some("|"), None)
        ]),
        [none(), none()]
    );
    assert_eq!(
        run(&[
            (&["A=/a"], None, Some("&&")),
            (&["cat", "x"], Some("||"), None)
        ]),
        [none(), none()]
    );
}

#[test]
fn bounded_patch_sed_and_transfer_unknown() -> std::io::Result<()> {
    let temp = tempfile::tempdir()?;
    let cwd = temp.path().canonicalize()?;
    std::fs::create_dir(cwd.join("target"))?;
    std::fs::write(
        cwd.join("input.diff"),
        b"--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old\n+new\n",
    )?;
    std::fs::write(
        cwd.join("short.diff"),
        b"--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old\n",
    )?;
    let root = cwd.to_str().expect("UTF-8 temporary directory").to_owned();
    let unknown_patch = r#"{"kind": "write", "paths": [], "write_paths": [], "extra": null, "repo_mutation": true, "confidence": "high", "neutral_setup": false, "pure_gcode_navigation": false, "read_only_pipeline_filter": false, "read_only": null, "stdin_program_interpreter": null, "unverified_write_scope": false, "cwd": null, "loop_binding_variable": null, "assignment_bindings": [], "shell_words": [], "shell_raw_words": [], "literal_path_root": null, "navigation_paths": []}"#;
    for (diff, expected) in [
        (
            "input.diff",
            r#"{"kind": "write", "paths": ["{cwd}/target"], "write_paths": ["{cwd}/target"], "extra": {"_canonical_patch_input_paths": ["{cwd}/input.diff"]}, "repo_mutation": true, "confidence": "high", "neutral_setup": false, "pure_gcode_navigation": false, "read_only_pipeline_filter": false, "read_only": null, "stdin_program_interpreter": null, "unverified_write_scope": false, "cwd": null, "loop_binding_variable": null, "assignment_bindings": [], "shell_words": [], "shell_raw_words": [], "literal_path_root": null, "navigation_paths": []}"#,
        ),
        ("missing.diff", unknown_patch),
        ("short.diff", unknown_patch),
    ] {
        let parts = words(&["patch", "-g0", "-z", ".backup", "target/x", diff]);
        let metadata = with_reads(
            &root,
            &mut ReplayNavigation,
            &mut ReplayInterpreters,
            |inputs| classify_patch(&parts, Some(&root), Some(&cwd), inputs.reads),
        );
        assert_eq!(
            metadata_json(&metadata),
            python_metadata(expected, &cwd),
            "{diff}"
        );
    }

    for (parts, expected) in [
        (
            words(&["sed", "-f", "missing.sed", "input.txt"]),
            r#"{"kind": "write", "paths": [], "write_paths": [], "extra": {"_canonical_repo_mutation_scope_unknown": true}, "repo_mutation": true, "confidence": "high", "neutral_setup": false, "pure_gcode_navigation": false, "read_only_pipeline_filter": false, "read_only": null, "stdin_program_interpreter": null, "unverified_write_scope": false, "cwd": null, "loop_binding_variable": null, "assignment_bindings": [], "shell_words": [], "shell_raw_words": [], "literal_path_root": null, "navigation_paths": []}"#,
        ),
        (
            words(&["sed", "-e", "w output.txt", "input.txt"]),
            r#"{"kind": "write", "paths": ["{cwd}/output.txt"], "write_paths": ["{cwd}/output.txt"], "extra": null, "repo_mutation": true, "confidence": "high", "neutral_setup": false, "pure_gcode_navigation": false, "read_only_pipeline_filter": false, "read_only": null, "stdin_program_interpreter": null, "unverified_write_scope": false, "cwd": null, "loop_binding_variable": null, "assignment_bindings": [], "shell_words": [], "shell_raw_words": [], "literal_path_root": null, "navigation_paths": []}"#,
        ),
        (
            words(&["sed", "-n", "p", "input.txt"]),
            r#"{"kind": "read", "paths": ["{cwd}/input.txt"], "write_paths": [], "extra": {}, "repo_mutation": false, "confidence": "high", "neutral_setup": false, "pure_gcode_navigation": false, "read_only_pipeline_filter": false, "read_only": null, "stdin_program_interpreter": null, "unverified_write_scope": false, "cwd": null, "loop_binding_variable": null, "assignment_bindings": [], "shell_words": [], "shell_raw_words": [], "literal_path_root": null, "navigation_paths": []}"#,
        ),
    ] {
        let metadata = with_reads(
            &root,
            &mut ReplayNavigation,
            &mut ReplayInterpreters,
            |inputs| classify_sed_segment(&parts, Some(&root), Some(&parts), Some(&cwd), inputs),
        );
        assert_eq!(
            metadata_json(&metadata),
            python_metadata(expected, &cwd),
            "{parts:?}"
        );
    }

    for (parts, expected) in [
        (&["cp", "source"][..], &[][..]),
        (&["cp", "-T", "source", "destination"], &["destination"]),
        (&["mv", "a", "b"], &["a", "b"]),
        (&["cp", "-t", "target", "a", "b"], &["target/a", "target/b"]),
    ] {
        let parts = words(parts);
        let paths = with_reads(
            &root,
            &mut ReplayNavigation,
            &mut ReplayInterpreters,
            |inputs| file_transfer_paths(&parts[0], &parts, Some(&root), Some(&cwd), inputs.reads),
        );
        let expected: Vec<String> = expected
            .iter()
            .map(|path| format!("{root}/{path}"))
            .collect();
        assert_eq!(paths, expected, "{parts:?}");
    }
    Ok(())
}

#[test]
fn pipeline_and_interpreter_segment_shapes() {
    for (parts, interpreter, from_stdin) in [
        (&["python3", "-"][..], Some("python3"), true),
        (&["python3"], Some("python3"), true),
        (&["python3", "-m", "some_module"], Some("python3"), false),
        (&["node", "-e", "x"], Some("node"), false),
        (&["cat"], None, false),
    ] {
        let parts = words(parts);
        assert_eq!(
            stdin_program_interpreter(&mut ReplayInterpreters, &parts).as_deref(),
            interpreter,
            "{parts:?}"
        );
        assert_eq!(
            interpreter_reads_program_from_stdin(&mut ReplayInterpreters, &parts),
            from_stdin
        );
    }
    for (text, read_only) in [
        ("head -n 2", true),
        ("sort", true),
        ("head -n 2 < in.txt", false),
        ("sort -o out.txt", false),
        ("tee out.txt", false),
    ] {
        let tokens = tokens(text);
        let stage = with_reads(
            "/",
            &mut ReplayNavigation,
            &mut ReplayInterpreters,
            |inputs| {
                is_read_only_pipeline_stage(
                    &tokens,
                    &values(&tokens),
                    None,
                    Some("/repo"),
                    None,
                    inputs,
                )
            },
        );
        assert_eq!(stage, read_only, "{text}");
    }
    for (text, neutral) in [
        ("echo ready", true),
        ("echo ready > out.txt", false),
        ("echo $(date)", false),
        ("printf ok", false),
    ] {
        let tokens = tokens(text);
        assert_eq!(
            is_neutral_echo_segment(&tokens, &values(&tokens)),
            neutral,
            "{text}"
        );
    }
}

#[test]
fn perl_inplace_operands_match_python() {
    for (parts, expected) in [
        (
            &["perl", "-pi", "-e", "s/a/b/", "--", "input.txt"][..],
            Some(&["input.txt"][..]),
        ),
        (
            &["perl", "-i.bak", "-pe", "s/a/b/", "a.txt", "b.txt"],
            Some(&["a.txt", "b.txt"]),
        ),
        (&["perl", "-ne", "print", "input.txt"], None),
        (&["perl", "-pi", "script.pl", "x.txt"], None),
    ] {
        assert_eq!(
            perl_inplace_operands(&words(parts)),
            expected.map(words),
            "{parts:?}"
        );
    }
}

#[test]
fn function_keywords_use_python_word_boundaries() -> Result<(), ShellParseError> {
    // Python's `\b` (`_normalization_compound.py`) counts only `isalnum()` and `_` as
    // word characters, so a combining mark or superscript ends the keyword.
    for command in ["f() if\u{301} x", "f() if x"] {
        let scan = scan_shell_command(command, ShellDialect::Bash)?;
        let bodies = shell_function_bodies(command, &scan)?;
        let expected = (
            command.replacen("f()", "   ", 1),
            BTreeMap::from([(4, "f".to_owned())]),
        );
        assert_eq!(bodies, Some(expected), "{command:?}");
    }
    for (command, reused) in [
        ("f() { :; }; echo esac\u{301}", None),
        (
            "f() { :; }; echo esac\u{b2}",
            Some(&["{", ":", ";", "}", ";", "echo", "esac\u{b2}"][..]),
        ),
    ] {
        let scan = scan_shell_command(command, ShellDialect::Bash)?;
        let Some((program, _)) = shell_function_bodies(command, &scan)? else {
            panic!("{command:?} defines a function");
        };
        let tokens =
            scan_function_program(command, &program, &scan).map(|scan| values(&scan.tokens));
        assert_eq!(tokens, reused.map(words), "{command:?}");
    }
    Ok(())
}

#[test]
fn inputs_python_would_raise_on_fail_closed() -> Result<(), ShellParseError> {
    // `zip(strict=True)` raises on a length mismatch; the port refuses instead.
    let path = "$ROOT/src";
    let reference =
        |raw: &[&str]| plain_loop_binding_reference(path, &words(&["cat", path]), &words(raw));
    assert_eq!(
        reference(&["cat", "\"$ROOT/src\""]),
        Some(("ROOT".to_owned(), "/src".to_owned()))
    );
    assert_eq!(reference(&["\"$ROOT/src\""]), None);

    // Python slices clamp: past the end stops at the end, and `start > end` is empty.
    let text = ShellText::new("aé\u{301}b");
    assert_eq!(text.slice(1, 9), "é\u{301}b");
    assert_eq!(text.slice(3, 1), "");
    assert_eq!(text.slice(9, 12), "");

    // Indices past the segments neither panic nor invent a pipe.
    let segments = split_shell_segments(&tokens("cat a | wc -l"));
    assert_eq!(pipeline_read_indices(&segments, 1), vec![0]);
    assert_eq!(pipeline_read_indices(&segments, 5), Vec::<usize>::new());
    assert_eq!(compound_stage_start(&segments, 1), 1);
    assert_eq!(compound_stage_start(&segments, 9), 1);

    // A stdin operand without its source position stays unproven.
    let command = "bash <<< 'echo hi'";
    let scan = scan_shell_command(command, ShellDialect::Bash)?;
    let raw = words(&["bash", "<<<", "'echo hi'"]);
    let Ok([segment]) = <[_; 1]>::try_from(split_shell_segments(&scan.tokens)) else {
        panic!("{command:?} is one segment");
    };
    let (_, proven) = shell_stdin_arguments(&segment, None, &scan, &raw);
    assert_eq!(proven, words(&["bash", "-c", "echo hi\n"]));
    let mut truncated = segment.clone();
    truncated.positions.pop();
    let (_, unproven) = shell_stdin_arguments(&truncated, None, &scan, &raw);
    assert_eq!(unproven, words(&["bash", "<<<", "echo hi"]));
    Ok(())
}

#[test]
fn archive_options_casefold_like_python() {
    // `str.casefold` folds `ſ` to `s` and `ﬀ` to `ff`; `ß` folds to `ss`, which is not `-spf`.
    for (cmd, option, unknown) in [
        ("7z", "-\u{17f}pf", true),
        ("7z", "-sp\u{fb00}", true),
        ("7z", "-spf", true),
        ("7z", "-\u{df}pf", false),
        ("unrar", "-\u{17f}pf", false),
        ("unrar", "-ep3", true),
    ] {
        let parts = words(&[cmd, "x", option, "a.7z"]);
        let Some(metadata) = classify_archive_command(cmd, &parts, Some("/r")) else {
            panic!("{cmd} {option} extracts");
        };
        assert!(metadata.repo_mutation, "{cmd} {option}");
        let mut expected = json!({
            "canonical_tree_write_paths": ["/r"],
            "canonical_tree_write_cwds": {"/r": ["/r"]},
        });
        if unknown {
            expected["_canonical_repo_mutation_scope_unknown"] = json!(true);
            expected["canonical_tree_write_scope_unknown"] = json!(true);
        }
        assert_eq!(
            metadata.extra.map(Value::Object),
            Some(expected),
            "{cmd} {option}"
        );
    }
}

/// A `Navigation` that records each call and answers from a script.
#[derive(Default)]
struct RecordingNavigation {
    calls: Vec<String>,
    reads: Vec<(Vec<String>, SourceRead)>,
    counts: (Option<u64>, Option<u64>),
}

impl Navigation for RecordingNavigation {
    fn rebase_paths(&mut self, paths: &[String], cwd: Option<&str>) -> Vec<String> {
        self.calls.push(format!("rebase_paths {paths:?} {cwd:?}"));
        paths
            .iter()
            .map(|path| format!("{}/{path}", cwd.unwrap_or("")))
            .collect()
    }
    fn sed_line_count(&mut self, parts: &[String], _positional: &[String]) -> Option<u64> {
        self.calls.push(format!("sed_line_count {parts:?}"));
        None
    }
    fn source_read(&mut self, paths: &[String], read: SourceRead) -> Map<String, Value> {
        self.calls.push(format!("source_read {paths:?}"));
        self.reads.push((paths.to_vec(), read));
        Map::from_iter([("recorded_scope".to_owned(), json!(read.read_scope.as_str()))])
    }
    fn find(&mut self, parts: &[String], _paths: &[String]) -> Map<String, Value> {
        self.calls.push(format!("find {parts:?}"));
        Map::new()
    }
    fn xargs_read(&mut self, reader: &[String], _replaced: bool) -> Map<String, Value> {
        self.calls.push(format!("xargs_read {reader:?}"));
        Map::new()
    }
    fn head_tail_counts(&mut self, parts: &[String]) -> (Option<u64>, Option<u64>) {
        self.calls.push(format!("head_tail_counts {parts:?}"));
        self.counts
    }
    fn head_tail_value_options(&mut self) -> Vec<String> {
        self.calls.push("head_tail_value_options".to_owned());
        words(&["-n", "-c"])
    }
    fn stdin_operands(&mut self) -> Vec<String> {
        self.calls.push("stdin_operands".to_owned());
        words(&["-"])
    }
}

#[test]
fn source_reads_consult_navigation_with_python_arguments() {
    let mut navigation = RecordingNavigation {
        counts: (Some(2), None),
        ..RecordingNavigation::default()
    };
    let metadata = base_command(
        &["head", "-n", "2", "-", "src/a.rs"],
        &mut navigation,
        &mut ReplayInterpreters,
    );
    assert_eq!(metadata.kind, SegmentKind::Read);
    assert_eq!(metadata.read_only, Some(true));
    assert_eq!(metadata.paths, ["/repo/src/a.rs"]);
    assert_eq!(
        metadata.extra,
        Some(Map::from_iter([(
            "recorded_scope".to_owned(),
            json!("line_range")
        )]))
    );
    assert_eq!(
        navigation.reads,
        [(
            words(&["/repo/src/a.rs"]),
            SourceRead {
                line_count: Some(2),
                byte_count: None,
                read_scope: ReadScope::LineRange,
                defer_unresolved: true,
            }
        )]
    );
    assert_eq!(
        navigation.calls,
        [
            "head_tail_value_options",
            "stdin_operands",
            "rebase_paths [\"src/a.rs\"] Some(\"/repo\")",
            "head_tail_counts [\"head\", \"-n\", \"2\", \"-\", \"src/a.rs\"]",
            "source_read [\"/repo/src/a.rs\"]",
        ]
    );

    // Positive control: without a count the same reader reads the full file.
    let mut navigation = RecordingNavigation::default();
    base_command(
        &["cat", "src/a.rs"],
        &mut navigation,
        &mut ReplayInterpreters,
    );
    assert_eq!(navigation.reads[0].1.read_scope, ReadScope::FullFile);
    assert_eq!(ReadScope::ByteRange.as_str(), "byte_range");
}

/// An `InterpreterSource` that records each call and returns a scripted verdict.
struct RecordingInterpreters {
    calls: Vec<Vec<String>>,
    verdict: (PythonExecution, Option<PythonMutationEvidence>),
}

impl InterpreterSource for RecordingInterpreters {
    fn inline_interpreter_parts(&mut self, parts: &[String]) -> Vec<String> {
        parts.to_vec()
    }
    fn python_pipeline_evidence(
        &mut self,
        parts: &[String],
    ) -> (PythonExecution, Option<PythonMutationEvidence>) {
        self.calls.push(parts.to_vec());
        self.verdict.clone()
    }
    fn inline_program(&mut self, _interpreter: &str, _arguments: &[String]) -> InlineProgram {
        InlineProgram::Indeterminate
    }
}

#[test]
fn python_verdicts_come_from_the_interpreter_source() {
    let parts = ["python3", "-c", "print(1)"];
    let classify = |verdict| {
        let mut interpreters = RecordingInterpreters {
            calls: Vec::new(),
            verdict,
        };
        let metadata = base_command(&parts, &mut ReplayNavigation, &mut interpreters);
        assert_eq!(interpreters.calls, [words(&parts)]);
        metadata
    };
    let read_only = classify((PythonExecution::ReadOnly, None));
    assert_eq!(
        (read_only.kind, read_only.read_only),
        (SegmentKind::Execute, Some(true))
    );
    let unknown = classify((PythonExecution::Indeterminate, None));
    assert_eq!(
        (unknown.read_only, unknown.confidence),
        (None, Confidence::Low)
    );
    let evidence = PythonMutationEvidence {
        targets: Some(words(&["sub/out.txt"])),
        unverified: true,
    };
    let write = classify((PythonExecution::Mutation, Some(evidence)));
    assert_eq!(write.kind, SegmentKind::Write);
    assert_eq!(write.write_paths, ["/repo/sub/out.txt"]);
    assert_eq!(write.paths, write.write_paths);
    assert!(write.repo_mutation && write.unverified_write_scope);
    // A proven write whose targets are unknown names no path, so it never reads as
    // scoped (Python: `write () () True False`).
    let evidence = PythonMutationEvidence {
        targets: None,
        unverified: false,
    };
    let unscoped = classify((PythonExecution::Mutation, Some(evidence)));
    assert_eq!(unscoped.kind, SegmentKind::Write);
    assert!(unscoped.paths.is_empty() && unscoped.write_paths.is_empty());
    assert!(unscoped.repo_mutation && !unscoped.unverified_write_scope);
}

#[test]
fn git_search_and_uv_stay_unresolved_until_pair_8() {
    // Pair 8 ports Git, ripgrep, grep and uv. Until then each fails closed: an
    // unresolved execution, never a proven read or a scoped write.
    let unresolved = unresolved_execution_metadata(
        &ShellSegmentMetadata::new(SegmentKind::Execute),
        Some("/repo"),
        &[],
        false,
    );
    assert_ne!(unresolved.read_only, Some(true));
    for parts in [
        &["git", "status"][..],
        &["git", "push", "origin"],
        &["rg", "needle", "src"],
        &["grep", "-r", "needle", "src"],
        &["uv", "run", "pytest"],
    ] {
        let metadata = base_command(parts, &mut ReplayNavigation, &mut ReplayInterpreters);
        assert_eq!(
            metadata_json(&metadata),
            metadata_json(&unresolved),
            "{parts:?}"
        );
    }
    // Positive control: a command pair 6 owns is proven read-only.
    let listing = base_command(
        &["ls", "src"],
        &mut ReplayNavigation,
        &mut ReplayInterpreters,
    );
    assert_eq!(listing.read_only, Some(true));

    for parts in [
        &["uv", "run", "ruff", "check"][..],
        &["rtk", "uv", "run", "pytest"],
    ] {
        let command = unwrap_execution_command(&words(parts), Some("/repo"));
        assert_eq!(command.parts, None, "{parts:?}");
        assert!(!command.read_only && !command.directory_proven);
        assert_eq!(command.cwd.as_deref(), Some("/repo"));
    }
    // Positive control: a node runner unwraps to its tool argv.
    let command =
        unwrap_execution_command(&words(&["npx", "prettier", "--check", "x"]), Some("/repo"));
    assert_eq!(command.parts, Some(words(&["prettier", "--check", "x"])));
    assert!(command.read_only && command.directory_proven);
}
