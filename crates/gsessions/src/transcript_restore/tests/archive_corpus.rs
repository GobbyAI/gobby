use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use flate2::{Compression, write::GzEncoder};
use gobby_core::family::ConfigEpoch;
use serde_json::{Value, json};

use super::tempdir;
use crate::transcript_restore::{
    RestoreError, StdPublishOps, backup_transcript, restore_transcript,
};
use crate::transcript_service::archive_root;
use crate::transcripts::archive::decompress_archive;
use crate::transcripts::gzip_seek::load_gzip_block_index;

const ARCHIVES: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/sessions_transcripts/cases/archive.json"
));
const DEFAULT_ARCHIVE: &str = ".gobby/session_transcripts";

fn archive_case(operation: &str) -> Result<Value> {
    let corpus: Value = serde_json::from_str(ARCHIVES)?;
    corpus["cases"]
        .as_array()
        .context("archive cases")?
        .iter()
        .find(|case| case["operation"] == operation)
        .cloned()
        .with_context(|| format!("archive operation {operation}"))
}

fn fixture_files(home: &Path, case: &Value) -> Result<()> {
    for file in case["files"].as_array().context("archive fixtures")? {
        let path = home.join(file["path"].as_str().context("fixture path")?);
        fs::create_dir_all(path.parent().context("fixture parent")?)?;
        if let Some(text) = file["text"].as_str().or_else(|| file["raw_text"].as_str()) {
            fs::write(path, text)?;
        } else {
            let truncated = file["truncated_gzip_text"].as_str();
            let text = truncated
                .or_else(|| file["gzip_text"].as_str())
                .context("gzip text")?;
            let mut writer = GzEncoder::new(Vec::new(), Compression::default());
            writer.write_all(text.as_bytes())?;
            let mut bytes = writer.finish()?;
            if truncated.is_some() {
                bytes.truncate(bytes.len() - 5);
            }
            fs::write(path, bytes)?;
        }
    }
    Ok(())
}

fn archive_path(home: &Path, entry: &Value) -> Result<PathBuf> {
    let root = home.join(entry["archive_dir"].as_str().unwrap_or(DEFAULT_ARCHIVE));
    let id = entry["external_id"]
        .as_str()
        .context("archive external id")?;
    Ok(root.join(format!("{id}.jsonl.gz")))
}

fn recorded_path(home: &Path, path: &Path) -> Result<String> {
    let path = path.strip_prefix(home)?.to_string_lossy();
    Ok(format!(
        "<home>/{}",
        path.replace(std::path::MAIN_SEPARATOR, "/")
    ))
}

fn file_tree(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            out.extend(file_tree(&entry.path())?);
        } else {
            out.push(entry.path());
        }
    }
    out.sort();
    Ok(out)
}

fn assert_home_files(home: &Path, expected: &Value) -> Result<()> {
    let paths = file_tree(home)?;
    let mut paths = paths
        .iter()
        .map(|path| {
            path.strip_prefix(home).map(|path| {
                path.to_string_lossy()
                    .replace(std::path::MAIN_SEPARATOR, "/")
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    paths.sort();
    assert_eq!(json!(paths), *expected);
    Ok(())
}

#[test]
fn archive_backup_replays_publication_and_seek_index() -> Result<()> {
    let case = archive_case("backup")?;
    let home = tempdir();
    let home = home.path();
    fixture_files(home, &case)?;
    let backups = case["backups"].as_array().context("backup entries")?;
    let answers = case["expect"]["answers"]
        .as_array()
        .context("backup answers")?;
    assert_eq!(backups.len(), answers.len());
    for (backup, expected) in backups.iter().zip(answers) {
        assert_eq!(*backup, expected["backup"]);
        let source = home.join(backup["transcript"].as_str().context("backup transcript")?);
        let dest = archive_path(home, backup)?;
        let external_id = backup["external_id"]
            .as_str()
            .context("backup external id")?;
        let root = dest.parent().context("backup destination parent")?;
        if let Some(text) = backup["text"].as_str() {
            fs::write(&source, text)?;
        }
        let published = backup_transcript(external_id, &source, root);
        if expected["dest"].is_null() {
            assert_eq!(published, None);
            assert!(!source.try_exists()?);
            assert!(!dest.try_exists()?);
            continue;
        }
        assert_eq!(published.as_deref(), Some(dest.as_path()));
        let expected_index = &expected["block_index"];
        assert_eq!(json!(recorded_path(home, &dest)?), expected["dest"]);
        let mut decompressed = Vec::new();
        decompress_archive(&mut File::open(&dest)?, &mut decompressed)?;
        assert_eq!(
            json!(decompressed == fs::read(source)?),
            expected["decompressed_equals_source"]
        );

        let loaded = load_gzip_block_index(&dest)?.context("published gzip seek index")?;
        assert_eq!(json!(loaded.block_size), expected_index["block_size"]);
        let sidecar = dest.with_extension("gz.gobby-gzip-index.json");
        let mut payload: Value = serde_json::from_slice(&fs::read(sidecar)?)?;
        let schema = payload
            .as_object_mut()
            .context("seek index payload")?
            .remove("schema_version")
            .context("seek index schema version")?;
        assert_eq!(payload, json!(loaded));
        assert_eq!(loaded.source_path, dest);
        assert_eq!(loaded.size, fs::metadata(&dest)?.len());
        assert_eq!(
            loaded
                .blocks
                .first()
                .context("first gzip block")?
                .compressed_start,
            0
        );
        assert_eq!(
            loaded
                .blocks
                .last()
                .context("last gzip block")?
                .compressed_end,
            loaded.size
        );

        payload["schema_version"] = schema;
        payload["source_path"] = json!(recorded_path(home, &dest)?);
        for key in ["mtime_ns", "size"] {
            payload[key] = json!(format!("<{key}>"));
        }
        for block in payload["blocks"].as_array_mut().context("gzip blocks")? {
            for key in ["compressed_start", "compressed_end"] {
                block[key] = json!(format!("<{key}>"));
            }
        }
        assert_eq!(payload, *expected_index);
    }
    assert_home_files(home, &case["expect"]["home_files"])
}

#[test]
fn archive_backup_missing_source_does_not_create_the_archive_root() -> Result<()> {
    let home = tempdir();
    let source = home.path().join("missing.jsonl");
    let root = home.path().join("archives");
    assert_eq!(backup_transcript("session", &source, &root), None);
    assert!(!root.try_exists()?);
    Ok(())
}

#[cfg(unix)]
#[test]
fn archive_backup_ignores_a_linked_source() -> Result<()> {
    let home = tempdir();
    let source = home.path().join("session.jsonl");
    let link = home.path().join("linked.jsonl");
    fs::write(&source, super::TEXT)?;
    std::os::unix::fs::symlink(&source, &link)?;
    let root = home.path().join("archives");
    assert_eq!(backup_transcript("session", &link, &root), None);
    assert!(!root.try_exists()?);
    Ok(())
}

#[test]
fn archive_backup_writer_failure_cleans_up_staging() -> Result<()> {
    let home = tempdir();
    let source = home.path().join("session.jsonl");
    fs::write(&source, super::TEXT)?;
    let root = home.path().join("archives");
    let destination = root.join("session.jsonl.gz");
    // An existing directory prevents the staged gzip file from replacing the destination.
    fs::create_dir_all(&destination)?;

    assert_eq!(backup_transcript("session", &source, &root), None);
    let remaining = fs::read_dir(&root)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<Vec<_>>>()?;
    assert_eq!(remaining, std::slice::from_ref(&destination));
    assert!(destination.is_dir());
    assert!(fs::read_dir(destination)?.next().is_none());
    Ok(())
}

#[test]
fn archive_backup_refuses_an_invalid_id() -> Result<()> {
    let home = tempdir();
    let source = home.path().join("session.jsonl");
    fs::write(&source, super::TEXT)?;
    let root = home.path().join("archives");
    assert_eq!(backup_transcript("", &source, &root), None);
    assert!(!root.try_exists()?);
    assert_home_files(home.path(), &json!(["session.jsonl"]))
}

#[test]
fn archive_restore_outcomes_match_the_recorded_oracle() -> Result<()> {
    let case = archive_case("restore")?;
    let home = tempdir();
    let home = home.path();
    fixture_files(home, &case)?;
    let restores = case["restores"].as_array().context("restore entries")?;
    let answers = case["expect"]["answers"]
        .as_array()
        .context("restore answers")?;
    assert_eq!(restores.len(), answers.len());
    for (restore, expected) in restores.iter().zip(answers) {
        assert_eq!(*restore, expected["restore"]);
        let archive = archive_path(home, restore)?;
        let target = home.join(restore["target"].as_str().context("restore target")?);
        let read_target = || match fs::read_to_string(&target) {
            Ok(text) => Ok(Some(text)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        };
        let before = read_target()?;
        let result = restore_transcript(&archive, &target, &StdPublishOps);
        match (
            before.is_some(),
            archive.try_exists()?,
            expected["restored"].as_bool(),
        ) {
            (true, _, Some(false)) => {
                assert!(matches!(result, Err(RestoreError::DestinationExists)))
            }
            (false, false, Some(false)) => {
                assert!(matches!(result, Err(RestoreError::ArchiveMissing)))
            }
            (false, true, Some(false)) => {
                assert!(matches!(result, Err(RestoreError::CorruptArchive)))
            }
            (_, _, Some(true)) => assert!(result.is_ok(), "{result:?}"),
            _ => anyhow::bail!("unexpected restore oracle for {restore}"),
        }
        let after = read_target()?;
        assert_eq!(json!(result.is_ok()), expected["restored"]);
        assert_eq!(json!(after), expected["target_text"]);
        assert_eq!(json!(before == after), expected["target_unchanged"]);
    }
    assert_home_files(home, &case["expect"]["home_files"])
}

#[test]
fn archive_directory_resolution_matches_the_recorded_paths() -> Result<()> {
    const CHILD_HOME: &str = "GOBBY_ARCHIVE_ORACLE_CHILD_HOME";
    let Some(home) = std::env::var_os(CHILD_HOME) else {
        let home = tempdir();
        let name = format!(
            "{}::archive_directory_resolution_matches_the_recorded_paths",
            module_path!().split_once("::").context("test module")?.1
        );
        let output = Command::new(std::env::current_exe()?)
            .args(["--exact", &name, "--nocapture"])
            .env(CHILD_HOME, home.path())
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .output()?;
        ensure!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "isolated archive resolution: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    };
    let home = PathBuf::from(home);
    let case = archive_case("archive_dir")?;
    let overrides = case["overrides"].as_array().context("archive overrides")?;
    let answers = case["expect"]["answers"]
        .as_array()
        .context("archive answers")?;
    assert_eq!(overrides.len(), answers.len());
    for (override_value, expected) in overrides.iter().zip(answers) {
        assert_eq!(*override_value, expected["override"]);
        let mut config = ConfigEpoch::unpublished();
        if !override_value.is_null() {
            Arc::make_mut(&mut config.active_values).insert(
                "session_lifecycle.transcript_archive_dir".into(),
                override_value.clone(),
            );
        }
        let dir = archive_root(&home.join(".gobby"), Some(&config));
        assert_eq!(json!(recorded_path(&home, &dir)?), expected["dir"]);
        // Python creates the directory on read. The native resolver leaves it absent.
        assert_eq!(expected["is_dir"], json!(true));
        assert!(!dir.try_exists()?);
    }
    assert_home_files(&home, &case["expect"]["home_files"])
}
