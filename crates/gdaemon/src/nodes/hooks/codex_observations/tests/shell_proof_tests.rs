//! The pending shell workdir proof over a cached rollout prefix (Python
//! `hooks_adapter._ShellProofReader`, `_read_shell_proof` and `_match_pending_shell`,
//! hooks_adapter.py:124-281). Python proves a rollout of any size: it keeps each rollout's
//! verified prefix and parser state, re-hashes the prefix on every lookup and parses only the
//! appended records, and it names a reason for every refusal.

use std::sync::Arc;

use serde_json::json;

use super::*;

const MAX_ENTRIES: &str = "codex_hook_observations.rollout_reader_max_entries";

/// The functions.exec cell Codex writer 23442 sent at 5:38:45 PM Central on 2026-12-24
/// (lead message af4e62e2), verbatim except that `{dir}` stands for its registered worktree.
const CAPTURED_CELL: &str = r#"text(await tools.exec_command({cmd:"cd {dir} && uv sync --frozen --offline",workdir:"{dir}",yield_time_ms:1000}));"#;

fn cell_record(call_id: &str, cell: &str) -> String {
    json!({"type": "response_item", "payload": {
        "type": "custom_tool_call", "name": "exec", "call_id": call_id, "input": cell
    }})
    .to_string()
}

fn direct_record(call_id: &str, command: &str, workdir: &Path) -> String {
    json!({"type": "response_item", "payload": {
        "type": "function_call", "name": "exec_command", "call_id": call_id,
        "arguments": json!({"cmd": command, "workdir": workdir}).to_string()
    }})
    .to_string()
}

/// A record the parser keeps no state for, `bytes` long before its newline.
fn padding_record(bytes: usize) -> String {
    let fill = "x".repeat(bytes.saturating_sub(40));
    json!({"type": "fixture_padding", "payload": {"fill": fill}}).to_string()
}

fn lines(records: &[String]) -> String {
    records.iter().map(|record| format!("{record}\n")).collect()
}

/// One admitted Codex rollout below its own trusted root.
struct Rollout {
    directory: tempfile::TempDir,
    path: PathBuf,
    workdir: PathBuf,
}

impl Rollout {
    fn new(contents: &str) -> std::io::Result<Self> {
        let directory = private_directory()?;
        let path = directory.path().join("session.jsonl");
        let workdir = directory.path().canonicalize()?;
        std::fs::write(&path, contents)?;
        Ok(Self {
            directory,
            path,
            workdir,
        })
    }

    fn append(&self, contents: &str) -> std::io::Result<()> {
        std::fs::OpenOptions::new()
            .append(true)
            .open(&self.path)?
            .write_all(contents.as_bytes())
    }

    /// One delivery's observations sharing `cache`, under `limits`.
    fn observe(
        &self,
        cache: &Arc<ShellProofCache>,
        limits: CodexObservationLimits,
        command: &str,
    ) -> Option<PendingShell> {
        let roots = TranscriptRoots {
            transcript_roots: &[self.directory.path().to_path_buf()],
            archive_dir: self.directory.path(),
        };
        let row = session(&self.path);
        SessionCodexObservations::from_session(EpochScope::Local, MACHINE, Some(&row), &roots)
            .with_limits(limits)
            .with_shell_proofs(Arc::clone(cache))
            .pending_shell_call(&Map::new(), command)
    }

    fn proven(&self, outer_call_id: Option<&str>) -> Option<PendingShell> {
        Some(PendingShell::Proven {
            workdir: self.workdir.to_string_lossy().into_owned(),
            outer_call_id: outer_call_id.map(str::to_owned),
        })
    }

    fn len(&self) -> std::io::Result<u64> {
        Ok(std::fs::metadata(&self.path)?.len())
    }
}

fn no_retries() -> CodexObservationLimits {
    CodexObservationLimits::from_values(&Map::from_iter([(
        "codex_hook_observations.pending_record_retries".to_owned(),
        json!(0),
    )]))
}

#[test]
fn captured_cell_over_a_16_mib_rollout_proves_its_workdir() -> std::io::Result<()> {
    let rollout = Rollout::new("")?;
    let dir = rollout.workdir.to_string_lossy().into_owned();
    let padding: Vec<String> = (0..17).map(|_| padding_record(1024 * 1024)).collect();
    rollout.append(&lines(&padding))?;
    let cell = CAPTURED_CELL.replace("{dir}", &dir);
    rollout.append(&lines(&[cell_record("call-23442", &cell)]))?;
    assert!(
        rollout.len()? > 16 * 1024 * 1024,
        "the fixture outgrows the former 16 MiB whole-rollout cap"
    );
    let cache = Arc::new(ShellProofCache::default());
    let command = format!("cd {dir} && uv sync --frozen --offline");
    assert_eq!(
        rollout.observe(&cache, CodexObservationLimits::default(), &command),
        rollout.proven(Some("call-23442")),
        "Python proves the literal cell whatever the rollout's size"
    );
    Ok(())
}

#[test]
fn an_appended_record_is_parsed_without_re_parsing_the_prefix() -> std::io::Result<()> {
    let rollout = Rollout::new("")?;
    let first = [
        padding_record(200),
        padding_record(200),
        direct_record("call-1", "printf one", &rollout.workdir),
    ];
    rollout.append(&lines(&first))?;
    let cache = Arc::new(ShellProofCache::default());
    let limits = no_retries();
    assert_eq!(
        rollout.observe(&cache, limits, "printf one"),
        rollout.proven(None)
    );
    assert_eq!(cache.parsed_records(&rollout.path), Some(3));
    assert_eq!(cache.verified_len(&rollout.path), Some(rollout.len()?));

    let appended = [
        padding_record(200),
        direct_record("call-2", "printf two", &rollout.workdir),
    ];
    rollout.append(&lines(&appended))?;
    assert_eq!(
        rollout.observe(&cache, limits, "printf two"),
        rollout.proven(None)
    );
    assert_eq!(
        cache.parsed_records(&rollout.path),
        Some(5),
        "the second lookup parses only the two appended records"
    );
    assert_eq!(cache.verified_len(&rollout.path), Some(rollout.len()?));
    Ok(())
}

#[test]
fn a_rewritten_prefix_falls_back_to_a_full_parse() -> std::io::Result<()> {
    let rollout = Rollout::new("")?;
    let before = rollout.workdir.join("before");
    let after = rollout.workdir.join("after-the-rewrite");
    std::fs::create_dir(&before)?;
    std::fs::create_dir(&after)?;
    rollout.append(&lines(&[direct_record("call-1", "printf one", &before)]))?;
    let cache = Arc::new(ShellProofCache::default());
    let limits = no_retries();
    assert!(matches!(
        rollout.observe(&cache, limits, "printf one"),
        Some(PendingShell::Proven { .. })
    ));
    assert_eq!(cache.parsed_records(&rollout.path), Some(1));

    // A rotated or rewritten rollout: longer than the saved prefix, with different bytes in it.
    std::fs::write(
        &rollout.path,
        lines(&[
            direct_record("call-9", "printf one", &after),
            padding_record(200),
        ]),
    )?;
    assert_eq!(
        rollout.observe(&cache, limits, "printf one"),
        Some(PendingShell::Proven {
            workdir: after.canonicalize()?.to_string_lossy().into_owned(),
            outer_call_id: None,
        }),
        "a prefix whose hash no longer matches is never reused"
    );
    assert_eq!(
        cache.parsed_records(&rollout.path),
        Some(2),
        "the fallback parses the rewritten rollout from byte 0 into a fresh entry"
    );
    Ok(())
}

#[test]
fn the_cache_evicts_the_least_recent_rollout_at_its_configured_bound() -> std::io::Result<()> {
    let limits = CodexObservationLimits::from_values(&Map::from_iter([
        (MAX_ENTRIES.to_owned(), json!(2)),
        (
            "codex_hook_observations.pending_record_retries".to_owned(),
            json!(0),
        ),
    ]));
    let cache = Arc::new(ShellProofCache::default());
    let mut rollouts = Vec::new();
    for index in 0..3 {
        let rollout = Rollout::new("")?;
        let command = format!("printf {index}");
        rollout.append(&lines(&[direct_record("call", &command, &rollout.workdir)]))?;
        assert_eq!(
            rollout.observe(&cache, limits, &command),
            rollout.proven(None)
        );
        rollouts.push(rollout);
    }
    assert_eq!(
        cache.verified_len(&rollouts[0].path),
        None,
        "the third rollout evicts the least recent of a two-entry cache"
    );
    for rollout in &rollouts[1..] {
        assert_eq!(cache.verified_len(&rollout.path), Some(rollout.len()?));
    }
    Ok(())
}

#[test]
fn the_reader_bound_key_validates_as_a_positive_integer() {
    use gobby_runtime::json::parse;
    use gobby_runtime::validation::validate_value;
    let value = |text: &str| parse(text.as_bytes()).expect("json literal");
    for input in ["1", "64", "4096"] {
        assert!(
            validate_value(MAX_ENTRIES, &value(input)).is_ok(),
            "{MAX_ENTRIES} refused {input}"
        );
    }
    for input in ["0", "-1", "2.5"] {
        let error = validate_value(MAX_ENTRIES, &value(input))
            .expect_err(&format!("{MAX_ENTRIES} accepted {input}"))
            .to_string();
        assert!(
            error.contains(MAX_ENTRIES),
            "the refusal names the key: {error}"
        );
    }
}

#[test]
fn an_unreadable_rollout_names_why() -> std::io::Result<()> {
    let rollout = Rollout::new("{\"type\": \"response_item\", not json\n")?;
    let cache = Arc::new(ShellProofCache::default());
    assert_eq!(
        rollout.observe(&cache, no_retries(), "printf one"),
        Some(PendingShell::Refused {
            reason: "rollout unreadable or malformed".into()
        })
    );
    std::fs::remove_file(&rollout.path)?;
    assert_eq!(
        rollout.observe(&cache, no_retries(), "printf one"),
        Some(PendingShell::Refused {
            reason: "rollout unreadable or malformed".into()
        }),
        "a missing rollout is refused with the same reason, never a silent None"
    );
    Ok(())
}

// The matcher, over the parser's execution-chain snapshot (hooks_adapter.py:207-281).

fn snapshot(chain: Value) -> PendingSnapshot {
    let mut base = json!({
        "calls": {}, "cells": {}, "sessions": {},
        "ambiguous_cells": [], "sticky_unattributed": [], "pending_complete": true
    });
    if let (Some(base), Some(chain)) = (base.as_object_mut(), chain.as_object()) {
        base.extend(chain.clone());
    }
    serde_json::from_value(base).expect("execution-chain snapshot fixture")
}

fn direct_call(name: &str, cwd: Option<&str>) -> CallInput {
    CallInput {
        name: name.into(),
        arguments: Value::Null,
        cwd: cwd.map(str::to_owned),
    }
}

fn refused(reason: &str, retryable: bool) -> shell_proof::Answer {
    shell_proof::Answer {
        shell: PendingShell::Refused {
            reason: reason.into(),
        },
        retryable,
    }
}

#[test]
fn an_overflowed_or_ambiguous_chain_refuses() {
    let calls = HashMap::new();
    for chain in [
        json!({"pending_complete": false}),
        json!({"ambiguous_cells": ["cell-1"]}),
    ] {
        assert_eq!(
            shell_proof::match_pending(&snapshot(chain), &calls, "printf one"),
            refused("pending calls overflowed or are ambiguous", false)
        );
    }
}

#[test]
fn a_held_cell_names_the_cell_and_the_action_that_clears_it() {
    let calls = HashMap::new();
    let held = snapshot(json!({
        "calls": {"outer-1": {"outer_call_id": "outer-1", "cell_id": "cell-3"}},
        "sticky_unattributed": ["outer-1"]
    }));
    assert_eq!(
        shell_proof::match_pending(&held, &calls, "printf one"),
        refused(
            "typed input reached an unmapped session; a pending cell is unattributed \
             (held by cell cell-3): wait on cell cell-3 until it exits, or end it",
            false
        )
    );
    let unnamed = snapshot(json!({
        "cells": {"outer-1": {"outer_call_id": "outer-1"}},
        "sticky_unattributed": ["outer-1"]
    }));
    assert_eq!(
        shell_proof::match_pending(&unnamed, &calls, "printf one"),
        refused(
            "typed input reached an unmapped session; a pending cell is unattributed",
            false
        )
    );
}

#[test]
fn an_unreadable_session_launch_blocks_every_proof() {
    let chain = snapshot(json!({
        "sessions": {"801": {"outer_call_id": "outer-1", "session_id": "801"}}
    }));
    assert_eq!(
        shell_proof::match_pending(&chain, &HashMap::new(), "printf one"),
        refused("unattributed pending call blocks every proof", false)
    );
}

#[test]
fn the_match_count_is_named_and_only_zero_is_retryable() -> std::io::Result<()> {
    let directory = private_directory()?;
    let workdir = directory.path().to_string_lossy().into_owned();
    let entry = |id: &str| json!({"outer_call_id": id, "literal_command": "printf one", "workdir": workdir});
    let calls = HashMap::from([
        ("outer-1".to_owned(), direct_call("exec_command", None)),
        ("outer-2".to_owned(), direct_call("exec_command", None)),
    ]);
    let twice =
        snapshot(json!({"calls": {"outer-1": entry("outer-1"), "outer-2": entry("outer-2")}}));
    assert_eq!(
        shell_proof::match_pending(&twice, &calls, "printf one"),
        refused("2 pending calls match the command", false)
    );
    let once = snapshot(json!({"calls": {"outer-1": entry("outer-1")}}));
    assert_eq!(
        shell_proof::match_pending(&once, &calls, "printf two"),
        refused("0 pending calls match the command", true),
        "the matching record may not be flushed yet"
    );
    Ok(())
}

#[test]
fn a_match_must_be_a_validated_call_with_a_proven_cwd() {
    let entry = json!({"outer_call_id": "outer-1", "literal_command": "printf one"});
    let chain = snapshot(json!({"calls": {"outer-1": entry}}));
    assert_eq!(
        shell_proof::match_pending(&chain, &HashMap::new(), "printf one"),
        refused("matched call is not a validated shell call", false),
        "a pending call with no recorded invocation is not validated"
    );
    let calls = HashMap::from([("outer-1".to_owned(), direct_call("exec_command", None))]);
    assert_eq!(
        shell_proof::match_pending(&chain, &calls, "printf one"),
        refused("matched call has no proven cwd", false),
        "neither a workdir nor a session cwd proves the directory"
    );
}

#[test]
fn an_unvalidated_call_that_does_not_match_leaves_the_proof_alone() -> std::io::Result<()> {
    let directory = private_directory()?;
    let workdir = directory.path().canonicalize()?;
    let chain = snapshot(json!({"calls": {
        "outer-1": {"outer_call_id": "outer-1", "literal_command": "printf one", "workdir": workdir},
        "outer-2": {"outer_call_id": "outer-2", "literal_command": "printf other"}
    }}));
    let calls = HashMap::from([("outer-1".to_owned(), direct_call("exec_command", None))]);
    assert_eq!(
        shell_proof::match_pending(&chain, &calls, "printf one"),
        shell_proof::Answer {
            shell: PendingShell::Proven {
                workdir: workdir.to_string_lossy().into_owned(),
                outer_call_id: None,
            },
            retryable: false,
        },
        "Python refuses only when the matched call is unvalidated"
    );
    Ok(())
}
