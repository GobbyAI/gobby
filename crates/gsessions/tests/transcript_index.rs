use std::fs::{self, File, FileTimes, OpenOptions};
#[cfg(unix)]
use std::io::Read;
use std::io::Write;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Stdio;
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use gobby_sessions::transcripts::index::{
    TranscriptIndex, build_index, get_or_build_index, get_or_build_index_with_clock,
};
use gobby_sessions::transcripts::index_sidecar::load_index_sidecar;
use gobby_sessions::transcripts::parser::CliFormat;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[path = "support/transcript_clock.rs"]
mod transcript_clock;
use transcript_clock::fixed_clock;

const SESSION: &str = "synthetic-session";
const RAW: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/sessions_transcripts/fixtures/claude-golden-path.jsonl"
));
const EVIDENCE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/sessions_transcripts/cases/index.json"
));
const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/sessions_transcripts/fixtures"
);

struct TestHome(PathBuf);

impl TestHome {
    fn new() -> Result<Self> {
        let home = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&home)?;
        Ok(Self(home.canonicalize()?))
    }
}

impl Drop for TestHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn assert_index(index: &TranscriptIndex, expected: &Value) {
    assert_eq!(json!(index.raw_record_count), expected["raw_record_count"]);
    assert_eq!(
        json!(index.parsed_message_count),
        expected["parsed_message_count"]
    );
    assert_eq!(json!(index.total_groups), expected["total_groups"]);
    assert_eq!(json!(index.next_raw_line_no), expected["next_raw_line_no"]);
    assert_eq!(
        json!(index.next_parser_index),
        expected["next_parser_index"]
    );
}

fn normalize_sidecar(path: &Path, expected_path: &Value) -> Result<Value> {
    let mut payload: Value = serde_json::from_slice(&fs::read(path)?)?;
    for key in ["generation", "source_device", "source_inode"] {
        payload[key] = json!(format!("<{key}>"));
    }
    payload["source_path"] = expected_path.clone();
    Ok(payload)
}

#[track_caller]
fn available<T: std::fmt::Debug>(result: std::io::Result<T>) -> Result<T> {
    assert!(
        result.is_ok(),
        "expected available index operation: {result:?}"
    );
    Ok(result?)
}

fn python(home: &Path, script: &str, path: &Path) -> Command {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut command = Command::new("uv");
    command
        .current_dir(&root)
        .env("UV_PROJECT_ENVIRONMENT", root.join(".venv"))
        .env("UV_OFFLINE", "1")
        .env("HOME", home)
        .env("GOBBY_HOME", home.join(".gobby"))
        .env("GOBBY_LOGGING_DIR", home.join(".gobby/logs"))
        .env("GOBBY_TEST_PROTECT", "1")
        .env(
            "DATABASE_URL",
            "postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test",
        )
        .args(["run", "--no-sync", "python", "-c", script])
        .arg(path);
    command
}

fn python_count(output: Output) -> Result<Value> {
    assert!(
        output.status.success(),
        "Python index probe: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

#[cfg(unix)]
fn assert_concurrent_publish(home: &Path, path: &Path, cache: &Path) -> Result<()> {
    let key = format!("{:x}", Sha256::digest(path.to_string_lossy().as_bytes()));
    let lock = cache.join(format!("{key}.gobby-index.json.lock"));
    let guard = gobby_core::durable_file::exclusive_lock_file(&lock)?;
    let mut child = python(home, PYTHON_APPEND_INDEX, path)
        .arg(&lock)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut acknowledgement = [0; b"would_block\n".len()];
    let read = child
        .stdout
        .as_mut()
        .context("Python stdout")?
        .read_exact(&mut acknowledgement);
    drop(guard);
    let mut input = child.stdin.take().context("Python stdin")?;
    let ready = read.is_ok() && &acknowledgement == b"would_block\n";
    let signal = if ready {
        input.write_all(b"publish\n")
    } else {
        Ok(())
    };
    drop(input);
    let native = if ready && signal.is_ok() {
        Some(get_or_build_index(path, cache, CliFormat::Claude, SESSION))
    } else {
        None
    };
    let output = child.wait_with_output()?;
    assert!(
        ready,
        "Python did not acknowledge the held lock ({read:?}): {}",
        String::from_utf8_lossy(&output.stderr)
    );
    signal?;
    let python = python_count(output)?;
    let built = available(native.context("Rust writer started")?)?;
    let full = available(build_index(path, CliFormat::Claude, SESSION))?;
    assert_eq!(built, full);
    assert_eq!(
        python,
        json!([full.raw_record_count, full.parsed_message_count])
    );
    assert_eq!(
        available(load_index_sidecar(path, cache, CliFormat::Claude, SESSION))?,
        Some(full)
    );
    Ok(())
}

const PYTHON_LOAD: &str = r#"
import json
import os
import sys
from gobby.sessions.transcript_index_sidecar import load_index_sidecar
path = sys.argv[1]
stat = os.stat(path)
index = load_index_sidecar(path, "claude", "synthetic-session",
                           seek_mode="byte", mtime_ns=stat.st_mtime_ns, size=stat.st_size)
print(json.dumps(None if index is None else [index.raw_record_count, index.parsed_message_count]))
"#;

const PYTHON_APPEND_INDEX: &str = r#"
import asyncio
import json
import os
import sys
from gobby.sessions.transcript_index import get_or_build_index
path = sys.argv[1]
if len(sys.argv) == 3:
    import fcntl

    with open(sys.argv[2], "a") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            print("would_block", flush=True)
        else:
            raise RuntimeError("Python acquired the lock held by Rust")
    if sys.stdin.readline() != "publish\n":
        raise RuntimeError("Rust did not release the writer")
stat = os.stat(path)
index = asyncio.run(get_or_build_index(path, "claude", "synthetic-session",
                                       mtime_ns=stat.st_mtime_ns, size=stat.st_size))
print(json.dumps([index.raw_record_count, index.parsed_message_count]))
"#;

const PYTHON_EXCHANGE_INDEX: &str = r#"
import asyncio
import json
import os
import sys
from gobby.sessions.transcript_index import build_index_from_file, get_or_build_index
from gobby.sessions.transcript_index_sidecar import _encode_adjustment_value, load_index_sidecar

sys.path.insert(0, "tests/contracts")
from sessions_transcripts_recorder import frozen_parser_clock
from sessions_transcripts_support import to_json

path, source, session, operation = sys.argv[1:]
stat = os.stat(path)
snapshot = dict(mtime_ns=stat.st_mtime_ns, size=stat.st_size)
with frozen_parser_clock():
    rebuilt = build_index_from_file(path, source, session, **snapshot)
    if operation == "load":
        index = load_index_sidecar(path, source, session, seek_mode="byte", **snapshot)
    elif operation == "publish":
        index = asyncio.run(get_or_build_index(path, source, session, **snapshot))
    else:
        raise ValueError(operation)
assert index is not None, f"{source}: Python could not load the native sidecar"
assert index == rebuilt, f"{source}: {operation} differs from a Python full rebuild"
# The sidecar tags TokenUsage values. The generic recorder dump leaves the tag out.
payload = to_json(rebuilt)
for item, adjustment in zip(payload["post_pass_adjustments"], rebuilt.post_pass_adjustments):
    item["value"] = _encode_adjustment_value(adjustment.value)
print(json.dumps(payload))
"#;

fn python_exchange(home: &Path, path: &Path, source: &str, operation: &str) -> Result<Value> {
    python_count(
        python(home, PYTHON_EXCHANGE_INDEX, path)
            .args([source, SESSION, operation])
            .output()?,
    )
    .with_context(|| format!("{source} {operation}: {}", path.display()))
}

#[test]
fn provider_sidecars_exchange_with_python_after_an_append() -> Result<()> {
    for (source, format, fixture) in [
        ("codex", CliFormat::Codex, "codex-golden-path"),
        ("droid", CliFormat::Droid, "droid-golden-path"),
        ("grok", CliFormat::Grok, "grok-golden-path"),
        ("agy", CliFormat::Agy, "agy-print-tool-calls"),
    ] {
        let home = TestHome::new()?;
        let cache = home.0.join(".gobby/cache/transcript-indexes");
        let name = format!("{fixture}.jsonl");
        let text = fs::read_to_string(Path::new(FIXTURES).join(&name))?;
        let prefix = text.trim_end_matches('\n');
        let (prefix, last) = prefix.rsplit_once('\n').context("fixture tail")?;
        let settings = format!("{fixture}.settings.json");
        for (writer, native_first) in [("rust", true), ("python", false)] {
            let dir = home.0.join(writer);
            fs::create_dir(&dir)?;
            let path = dir.join(&name);
            fs::write(&path, format!("{prefix}\n"))?;
            if format == CliFormat::Droid {
                fs::copy(Path::new(FIXTURES).join(&settings), dir.join(&settings))?;
            }

            let native =
                || get_or_build_index_with_clock(&path, &cache, format, SESSION, fixed_clock);
            let load = || load_index_sidecar(&path, &cache, format, SESSION);
            let expected = if native_first {
                let initial = native()?;
                let oracle = python_exchange(&home.0, &path, source, "load")?;
                assert_eq!(
                    serde_json::to_value(initial)?,
                    oracle,
                    "{source} initial Rust"
                );
                oracle
            } else {
                python_exchange(&home.0, &path, source, "publish")?
            };
            let exchanged = load()?.context("native loads the exchanged index")?;
            assert_eq!(
                serde_json::to_value(exchanged)?,
                expected,
                "{source} prefix"
            );
            let key = format!("{:x}", Sha256::digest(path.to_string_lossy().as_bytes()));
            let journal = cache.join(format!("{key}.gobby-index.json.journal"));
            assert_eq!(fs::metadata(&journal)?.len(), 0, "{source} initial journal");

            writeln!(OpenOptions::new().append(true).open(&path)?, "{last}")?;
            let oracle = if native_first {
                python_exchange(&home.0, &path, source, "publish")?
            } else {
                native()?;
                python_exchange(&home.0, &path, source, "load")?
            };
            // Droid rebuilds after append so its final settings adjustment can move.
            assert_eq!(
                fs::metadata(&journal)?.len() > 0,
                format != CliFormat::Droid,
                "{source} append publication after {writer} write"
            );
            let exchanged = load()?.context("native loads the index after append")?;
            let rebuilt = get_or_build_index_with_clock(
                &path,
                &dir.join("rebuild"),
                format,
                SESSION,
                fixed_clock,
            )?;
            assert_eq!(
                exchanged, rebuilt,
                "{source} native rebuild after {writer} append"
            );
            assert_eq!(
                serde_json::to_value(exchanged)?,
                oracle,
                "{source} after {writer} append"
            );
        }
    }
    Ok(())
}

#[test]
fn sidecars_and_resume_are_shared_with_python() -> Result<()> {
    // tests/contracts/sessions_transcripts_replay_files.py:279–347
    // tests/sessions/test_transcript_index_journal.py:168–187
    let evidence: Value = serde_json::from_str(EVIDENCE)?;
    let cases = evidence["cases"].as_array().context("index cases")?;
    let snapshot = cases
        .iter()
        .find(|case| case["id"] == "index_sidecar_layout")
        .context("sidecar oracle")?;
    let resume = cases
        .iter()
        .find(|case| case["id"] == "index_resume_equals_rebuild")
        .context("resume oracle")?;
    let home = TestHome::new()?;
    let cache = home.0.join(".gobby/cache/transcript-indexes");
    fs::create_dir_all(&cache)?;
    let path = home.0.join("sidecar.jsonl");
    fs::write(&path, RAW)?;
    let exact = snapshot["expect"]["sidecar"]["mtime_ns"]
        .as_u64()
        .context("oracle mtime")?;
    File::options().write(true).open(&path)?.set_times(
        FileTimes::new().set_modified(SystemTime::UNIX_EPOCH + Duration::from_nanos(exact)),
    )?;
    let built =
        get_or_build_index_with_clock(&path, &cache, CliFormat::Claude, SESSION, fixed_clock);
    assert_eq!(
        built
            .as_ref()
            .map(|index| json!(index.raw_record_count))
            .map_err(std::io::Error::kind),
        Ok(snapshot["expect"]["index"]["raw_record_count"].clone()),
        "persisted v6 index raw count"
    );
    let built = built?;
    assert_index(&built, &snapshot["expect"]["index"]);
    let key = format!("{:x}", Sha256::digest(path.to_string_lossy().as_bytes()));
    let sidecar = cache.join(format!("{key}.gobby-index.json"));
    let checkpoint = cache.join(format!("{key}.gobby-index.json.checkpoint"));
    let lock = cache.join(format!("{key}.gobby-index.json.lock"));
    let journal = cache.join(format!("{key}.gobby-index.json.journal"));
    for (kind, file) in [("sidecar", &sidecar), ("checkpoint", &checkpoint)] {
        let expected = &snapshot["expect"][kind];
        assert_eq!(
            normalize_sidecar(file, &expected["source_path"])?,
            *expected,
            "{kind}"
        );
    }
    assert_eq!(
        available(load_index_sidecar(
            &path,
            &cache,
            CliFormat::Claude,
            SESSION
        ))?
        .as_ref(),
        Some(&built),
    );
    let python_snapshot = python_count(python(&home.0, PYTHON_LOAD, &path).output()?)?;
    assert_eq!(
        python_snapshot,
        json!([built.raw_record_count, built.parsed_message_count])
    );
    assert!(lock.is_file());

    let resume_path = home.0.join("resume.jsonl");
    fs::write(
        &resume_path,
        resume["text"].as_str().context("resume prefix")?,
    )?;
    available(get_or_build_index(
        &resume_path,
        &cache,
        CliFormat::Claude,
        SESSION,
    ))?;
    OpenOptions::new()
        .append(true)
        .open(&resume_path)?
        .write_all(
            resume["appended_text"]
                .as_str()
                .context("resume append")?
                .as_bytes(),
        )?;
    assert!(matches!(
        load_index_sidecar(&resume_path, &cache, CliFormat::Claude, SESSION),
        Ok(None)
    ));
    let python_extended =
        python_count(python(&home.0, PYTHON_APPEND_INDEX, &resume_path).output()?)?;
    let from_python = available(load_index_sidecar(
        &resume_path,
        &cache,
        CliFormat::Claude,
        SESSION,
    ))?;
    assert!(
        from_python.is_some(),
        "Rust loads Python's acknowledged append"
    );
    let from_python = from_python.context("verified Python sidecar")?;
    assert_index(&from_python, &resume["expect"]["rebuilt"]);
    assert_eq!(
        python_extended,
        json!([
            from_python.raw_record_count,
            from_python.parsed_message_count
        ])
    );
    assert_eq!(
        from_python,
        available(build_index(&resume_path, CliFormat::Claude, SESSION))?
    );

    #[cfg(unix)]
    {
        let contended = home.0.join("contended.jsonl");
        fs::write(
            &contended,
            resume["text"].as_str().context("resume prefix")?,
        )?;
        available(get_or_build_index(
            &contended,
            &cache,
            CliFormat::Claude,
            SESSION,
        ))?;
        OpenOptions::new()
            .append(true)
            .open(&contended)?
            .write_all(
                resume["appended_text"]
                    .as_str()
                    .context("resume append")?
                    .as_bytes(),
            )?;
        assert_concurrent_publish(&home.0, &contended, &cache)?;
    }

    OpenOptions::new()
        .append(true)
        .open(&journal)?
        .write_all(br#"{"generation":"#)?;
    assert!(matches!(
        load_index_sidecar(&path, &cache, CliFormat::Claude, SESSION),
        Ok(None)
    ));
    let before = fs::read(&path)?;
    assert_eq!(
        available(get_or_build_index_with_clock(
            &path,
            &cache,
            CliFormat::Claude,
            SESSION,
            fixed_clock,
        ))?,
        built
    );
    assert_eq!(fs::read(&journal)?, b"");
    assert_eq!(fs::read(&path)?, before);
    Ok(())
}

/// An index saved right after a hidden system prompt remembers that the group before it is
/// closed, so extending it finds the same groups as reading the whole transcript.
#[test]
fn index_extended_after_a_hidden_system_prompt_starts_a_new_group() -> Result<()> {
    let folder = tempfile::TempDir::new()?;
    let path = folder.path().join("claude.jsonl");
    let cache = folder.path().join("cache");
    let index = || {
        available(get_or_build_index(
            &path,
            &cache,
            CliFormat::Claude,
            SESSION,
        ))
    };
    let assistant = |id: &str| {
        json!({"type": "assistant", "timestamp": "2026-01-02T03:04:05Z", "message": {
            "id": id, "role": "assistant", "content": [{"type": "text", "text": id}]}})
    };
    let hidden = json!({"type": "user", "isMeta": true, "promptSource": "system",
        "timestamp": "2026-01-02T03:04:05Z",
        "message": {"role": "user", "content": "Hidden text"}});
    fs::write(&path, format!("{}\n{hidden}\n", assistant("first")))?;
    assert_eq!(index()?.total_groups, 1);

    writeln!(
        OpenOptions::new().append(true).open(&path)?,
        "{}",
        assistant("second")
    )?;
    let whole = available(build_index(&path, CliFormat::Claude, SESSION))?;
    assert_eq!(whole.total_groups, 2, "whole transcript");
    assert_eq!(
        whole.parsed_message_count, 2,
        "a hidden prompt is no message"
    );
    assert_eq!(index()?, whole, "extended from the saved index");
    Ok(())
}
