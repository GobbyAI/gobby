use std::fs::{self, File, FileTimes};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, ensure};
use gobby_sessions::transcripts::{archive, gzip_seek, paths, source};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const CORPUS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/sessions_transcripts"
);

struct TestHome(PathBuf);

impl TestHome {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&path)?;
        Ok(Self(path.canonicalize()?))
    }
}

impl Drop for TestHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn required_text(value: &Value) -> Result<&str> {
    value.as_str().context("expected fixture text")
}

fn fixture_path(home: &Path, value: &str) -> PathBuf {
    if let Some(path) = value.strip_prefix("~/") {
        home.join(path)
    } else {
        home.join(value)
    }
}

fn normalized_path(home: &Path, path: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(relative) => format!("<home>/{}", relative.display()),
        Err(_) => path.display().to_string(),
    }
}

#[cfg(unix)]
fn symlink(target: &Path, path: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, path)
}

#[cfg(windows)]
fn symlink(target: &Path, path: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_file(target, path)
}

fn install_files(home: &Path, case: &Value) -> Result<()> {
    for spec in case["files"].as_array().into_iter().flatten() {
        let path = fixture_path(home, required_text(&spec["path"])?);
        fs::create_dir_all(path.parent().context("fixture file has parent")?)?;
        if let Some(target) = spec["symlink_to"].as_str() {
            symlink(&fixture_path(home, target), &path)?;
        } else {
            fs::write(&path, required_text(&spec["text"])?)?;
            let age = spec["age_days"].as_f64().unwrap_or_default();
            File::options().write(true).open(&path)?.set_times(
                FileTimes::new()
                    .set_modified(SystemTime::now() - Duration::from_secs_f64(age * 86_400.0)),
            )?;
        }
    }
    Ok(())
}

#[test]
fn provider_paths_match_corpus() -> Result<()> {
    // tests/contracts/sessions_transcripts_replay_files.py:92–155
    // src/gobby/sessions/transcript_paths.py:99–168,304–348
    let vectors: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/contracts/sessions_transcripts/cases/path.json"
    )))?;
    for case in vectors["cases"].as_array().context("path cases")? {
        let home = TestHome::new()?;
        install_files(&home.0, case)?;
        match required_text(&case["operation"])? {
            "detect" => {
                for expected in case["expect"]["detected"]
                    .as_array()
                    .context("detection rows")?
                {
                    let path = fixture_path(&home.0, required_text(&expected[0])?);
                    assert_eq!(
                        source::detect_source_from_path(&path),
                        expected[1].as_str(),
                        "{path:?}"
                    );
                }
            }
            "find" => {
                for row in case["expect"]["answers"].as_array().context("find rows")? {
                    let query = &row["query"];
                    // Green 6 covers the foreign/absent owner refusals in fixed state.
                    // Red 5 sessions_transcripts::admission_and_owner_fail_before_io
                    // includes a synthetic matching-owner positive control.
                    if query.get("owner_machine_id").is_some() {
                        continue;
                    }
                    let options = paths::DiscoveryOptions {
                        context: if query["caller_context"] == "hook" {
                            paths::DiscoveryContext::Hook
                        } else {
                            paths::DiscoveryContext::Recovery
                        },
                        cwd: query["cwd"].as_str().map(Path::new),
                        max_age_days: query["max_days"]
                            .as_u64()
                            .map(u32::try_from)
                            .transpose()?
                            .unwrap_or(90),
                    };
                    let found = paths::find_transcript_on_disk(
                        &paths::TranscriptFolders::new(&home.0, None),
                        required_text(&query["source"])?,
                        required_text(&query["external_id"])?,
                        options,
                    );
                    if row["found"].is_object() {
                        assert!(
                            matches!(found, Err(error) if error.kind() == std::io::ErrorKind::InvalidInput)
                        );
                    } else {
                        assert_eq!(
                            found
                                .map(|path| path
                                    .as_deref()
                                    .map(|path| normalized_path(&home.0, path)))
                                .map_err(|error| error.kind()),
                            Ok(row["found"].as_str().map(str::to_owned)),
                            "{query}"
                        );
                    }
                }
            }
            "supplemental" => {
                for row in case["expect"]["answers"]
                    .as_array()
                    .context("supplemental rows")?
                {
                    let query = &row["query"];
                    let primary = fixture_path(&home.0, required_text(&query["transcript"])?);
                    let found: Vec<_> = paths::find_supplemental_transcripts(
                        required_text(&query["source"])?,
                        &primary,
                    )
                    .iter()
                    .map(|path| normalized_path(&home.0, path))
                    .collect();
                    assert_eq!(json!(found), row["supplemental"], "{query}");
                }
            }
            "effective_source" => {
                for row in case["expect"]["answers"]
                    .as_array()
                    .context("source rows")?
                {
                    let query = &row["query"];
                    let path = query["transcript_path"]
                        .as_str()
                        .map(|p| fixture_path(&home.0, p));
                    let lines = query["lines"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(required_text)
                        .collect::<Result<Vec<_>>>()?;
                    let resolved = source::resolve_effective_source(
                        query["session_source"].as_str(),
                        path.as_deref(),
                        &lines,
                    );
                    assert_eq!(
                        resolved.as_ref().map(|source| source.effective.as_str()),
                        row["effective"].as_str()
                    );
                    assert_eq!(
                        resolved
                            .as_ref()
                            .and_then(|source| source.detected.as_deref()),
                        row["detected"].as_str()
                    );
                }
            }
            operation => anyhow::bail!("unknown path vector operation {operation}"),
        }
    }
    let home = TestHome::new()?;
    for index in 0..258 {
        let mut start = json!({"type": "session_start", "id": format!("epoch-{index}")});
        if index != 0 {
            start["parent"] = json!(format!("epoch-{}", index - 1));
        }
        fs::write(
            home.0.join(format!("epoch-{index}.jsonl")),
            format!("{start}\n"),
        )?;
    }
    let ancestry = paths::find_supplemental_transcripts("droid", &home.0.join("epoch-257.jsonl"));
    assert_eq!(ancestry.len(), 256);
    assert_eq!(ancestry.first(), Some(&home.0.join("epoch-1.jsonl")));
    assert_eq!(ancestry.last(), Some(&home.0.join("epoch-256.jsonl")));
    assert_droid_parent_ids()?;
    Ok(())
}

fn assert_droid_parent_ids() -> Result<()> {
    // red3_oracle_supplement_receipt.json, droid_id_guards
    let home = TestHome::new()?;
    let epochs = home.0.join("epochs");
    fs::create_dir_all(epochs.join("sub"))?;
    for (candidate, identity) in [
        (epochs.join("parent.jsonl"), "parent"),
        (epochs.join("...jsonl"), ".."),
        (home.0.join("parent.jsonl"), "parent"),
        (epochs.join("sub/parent.jsonl"), "parent"),
        (epochs.join("a.b.jsonl"), "a.b"),
    ] {
        let start = json!({"type": "session_start", "id": identity});
        fs::write(candidate, format!("{start}\n"))?;
    }
    let absolute = epochs.join("parent");
    for (label, identity, expected) in [
        ("valid", "parent", vec![epochs.join("parent.jsonl")]),
        ("dotdot", "../parent", vec![]),
        ("bare-dotdot", "..", vec![]),
        ("separator", "sub/parent", vec![]),
        ("invalid-character", "a.b", vec![]),
        (
            "absolute",
            absolute.to_str().context("absolute parent ID")?,
            vec![],
        ),
    ] {
        let candidate = epochs.join(format!("{identity}.jsonl"));
        assert!(candidate.is_file(), "{label} candidate {candidate:?}");
        let start: Value = serde_json::from_str(&fs::read_to_string(candidate)?)?;
        assert_eq!(start["type"], "session_start", "{label}");

        let primary = epochs.join(format!("current-{label}.jsonl"));
        let start =
            json!({"type": "session_start", "id": format!("current-{label}"), "parent": identity});
        fs::write(&primary, format!("{start}\n"))?;
        assert_eq!(
            paths::find_supplemental_transcripts("droid", &primary),
            expected,
            "{label}"
        );
    }
    Ok(())
}

fn decode_hex(text: &str) -> Result<Vec<u8>> {
    ensure!(
        text.is_ascii() && text.len().is_multiple_of(2),
        "invalid fixture hex"
    );
    (0..text.len())
        .step_by(2)
        .map(|start| Ok(u8::from_str_radix(&text[start..start + 2], 16)?))
        .collect()
}

fn python(home: &Path, script: &str) -> Command {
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
        .args(["run", "--no-sync", "python", "-c", script]);
    command
}

fn python_decompress(home: &Path, path: &Path) -> Result<Vec<u8>> {
    let output = python(
        home,
        "import gzip, sys; sys.stdout.buffer.write(gzip.open(sys.argv[1], 'rb').read())",
    )
    .arg(path)
    .output()?;
    assert!(
        output.status.success(),
        "Python gzip read failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

fn python_seek(home: &Path, path: &Path, offset: u64, line: usize) -> Result<Value> {
    const SCRIPT: &str = r#"
from dataclasses import asdict
import json
import sys
from gobby.sessions.gzip_seek_index import iter_gzip_block_raw_lines, load_gzip_block_index

path, offset, line = sys.argv[1:]
index = load_gzip_block_index(path)
if index is None:
    raise ValueError("Missing or invalid v1 gzip sidecar")
lines = [
    {"byte_offset": row.byte_offset, "raw_line_no": row.raw_line_no, "text": row.text}
    for row in iter_gzip_block_raw_lines(path, index, int(offset), int(line))
]
print(json.dumps({"blocks": [asdict(block) for block in index.blocks], "lines": lines}))
"#;
    let output = python(home, SCRIPT)
        .arg(path)
        .arg(offset.to_string())
        .arg(line.to_string())
        .output()?;
    assert!(
        output.status.success(),
        "Python gzip seek failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

#[track_caller]
fn available<T: std::fmt::Debug>(result: std::io::Result<T>) -> Result<T> {
    assert!(
        result.is_ok(),
        "expected available gzip operation: {result:?}"
    );
    Ok(result?)
}

#[test]
fn archives_and_seeks_are_shared_with_python() -> Result<()> {
    // src/gobby/sessions/gzip_seek_index.py:88–114,135–170,173–248,269–368
    // Receipt produced by Red 3 oracle on 4c11abb2f3, SHA256 af3659ac…9504.
    let evidence: Value = serde_json::from_str(PYTHON_ARCHIVES)?;
    let home = TestHome::new()?;
    for (name, fixture) in evidence["by_fixture"]
        .as_object()
        .context("gzip fixtures")?
    {
        let data = fs::read(Path::new(CORPUS).join("fixtures").join(name))?;
        let archive_path = home.0.join(format!("{name}.gz"));
        let python_bytes = decode_hex(required_text(&fixture["archive_hex"])?)?;
        assert_eq!(
            format!("{:x}", Sha256::digest(&python_bytes)),
            fixture["archive_sha256"]
        );
        fs::write(&archive_path, &python_bytes)?;
        let mut restored = Vec::new();
        let result = archive::decompress_archive(&mut File::open(&archive_path)?, &mut restored);
        assert_eq!(
            result
                .map(|_| restored.as_slice())
                .map_err(|error| error.kind()),
            Ok(data.as_slice()),
            "Python archive must decode in Rust for {name}"
        );
        assert_eq!(
            format!("{:x}", Sha256::digest(&restored)),
            fixture["uncompressed_sha256"]
        );

        let mtime_ns = fs::metadata(&archive_path)?
            .modified()?
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_nanos();
        let sidecar_path = archive_path.with_extension("gz.gobby-gzip-index.json");
        let mut sidecar = json!({
            "schema_version": 1,
            "source_path": archive_path,
            "mtime_ns": u64::try_from(mtime_ns)?,
            "size": python_bytes.len(),
            "uncompressed_size": data.len(),
            "raw_line_count": fixture["raw_line_count"],
            "block_size": fixture["block_size"],
            "blocks": fixture["members"],
        });
        for block in sidecar["blocks"]
            .as_array_mut()
            .context("gzip member rows")?
        {
            let fields = block.as_object_mut().context("gzip member fields")?;
            fields.remove("header");
            fields.remove("data_sha256");
        }
        fs::write(&sidecar_path, serde_json::to_vec(&sidecar)?)?;
        let loaded = available(gzip_seek::load_gzip_block_index(&archive_path))?;
        assert!(loaded.is_some(), "Python v1 sidecar must load");
        let index = gzip_seek::GzipBlockIndex {
            source_path: archive_path.clone(),
            mtime_ns: u64::try_from(mtime_ns)?,
            size: u64::try_from(python_bytes.len())?,
            block_size: usize::try_from(
                fixture["block_size"].as_u64().context("gzip block size")?,
            )?,
            uncompressed_size: u64::try_from(data.len())?,
            raw_line_count: usize::try_from(
                fixture["raw_line_count"].as_u64().context("raw lines")?,
            )?,
            blocks: serde_json::from_value(sidecar["blocks"].clone())?,
        };
        assert_eq!(loaded.map(|value| value.blocks), Some(index.blocks.clone()));
        let range = fixture["ranged_first_position"]
            .as_array()
            .context("range position")?;
        let offset = range[0].as_u64().context("range offset")?;
        let number = usize::try_from(range[1].as_u64().context("range line")?)?;
        let count = usize::try_from(fixture["ranged_count"].as_u64().context("range count")?)?;
        let read = available(gzip_seek::read_gzip_block_lines(
            &archive_path,
            &index,
            offset,
            number,
            count,
        ))?;
        assert_eq!(read.len(), count);
        assert_eq!(
            read.first()
                .map(|line| (line.byte_offset, line.raw_line_no)),
            Some((offset, number))
        );
        assert_eq!(
            read.iter()
                .map(|line| line.text.as_str())
                .collect::<String>()
                .as_bytes(),
            &data[usize::try_from(offset)?..]
        );

        let destination = home.0.join(format!("{name}.native.gz"));
        let block_size =
            usize::try_from(fixture["block_size"].as_u64().context("gzip block size")?)?;
        let native = available(gzip_seek::write_blocked_gzip(
            &mut Cursor::new(&data),
            &destination,
            block_size,
        ))?;
        assert_eq!(python_decompress(&home.0, &destination)?, data);
        let python = python_seek(&home.0, &destination, offset, number)?;
        assert_eq!(python["blocks"], serde_json::to_value(&native.blocks)?);
        assert_eq!(python["lines"], serde_json::to_value(&read)?);
        let native_bytes = fs::read(&destination)?;
        let members = fixture["members"].as_array().context("member list")?;
        assert_eq!(native.blocks.len(), members.len());
        for (block, expected) in native.blocks.iter().zip(members) {
            let header_start = usize::try_from(block.compressed_start)?;
            let header = decode_hex(required_text(&expected["header"])?)?;
            assert_eq!(
                native_bytes.get(header_start..header_start + 9),
                header.get(..9)
            );
            assert_eq!(
                json!(block.uncompressed_start),
                expected["uncompressed_start"]
            );
            assert_eq!(json!(block.uncompressed_end), expected["uncompressed_end"]);
            assert_eq!(json!(block.raw_line_start), expected["raw_line_start"]);
            assert_eq!(json!(block.raw_line_end), expected["raw_line_end"]);
        }
        sidecar["mtime_ns"] = json!(0);
        fs::write(&sidecar_path, serde_json::to_vec(&sidecar)?)?;
        assert!(matches!(
            gzip_seek::load_gzip_block_index(&archive_path),
            Ok(None)
        ));
        fs::write(&sidecar_path, b"corrupt sidecar")?;
        let rebuilt = available(gzip_seek::ensure_gzip_block_index(
            &archive_path,
            block_size,
        ))?;
        assert_eq!(rebuilt.raw_line_count, index.raw_line_count);
        assert_eq!(python_decompress(&home.0, &archive_path)?, data);
    }

    let legacy = home.0.join("legacy.gz");
    let legacy_bytes = decode_hex(required_text(&evidence["legacy"]["input_hex"])?)?;
    assert_eq!(
        format!("{:x}", Sha256::digest(&legacy_bytes)),
        evidence["legacy"]["input_sha256"]
    );
    fs::write(&legacy, legacy_bytes)?;
    let reblocked = available(gzip_seek::ensure_gzip_block_index(&legacy, 6))?;
    let starts: Vec<_> = reblocked
        .blocks
        .iter()
        .map(|block| block.uncompressed_start)
        .collect();
    assert_eq!(json!(starts), evidence["legacy"]["member_starts"]);
    assert_eq!(
        python_decompress(&home.0, &legacy)?,
        required_text(&evidence["legacy"]["decompressed"])?.as_bytes()
    );

    let truncated = home.0.join("truncated.gz");
    let truncated_bytes = decode_hex(required_text(&evidence["truncated"]["input_hex"])?)?;
    assert_eq!(
        format!("{:x}", Sha256::digest(&truncated_bytes)),
        evidence["truncated"]["input_sha256"]
    );
    fs::write(&truncated, &truncated_bytes)?;
    assert!(gzip_seek::ensure_gzip_block_index(&truncated, 6).is_err());
    assert_eq!(fs::read(&truncated)?, truncated_bytes);

    let invalid = home.0.join("invalid.gz");
    let invalid_bytes = decode_hex(required_text(&evidence["utf8"]["archive_hex"])?)?;
    assert_eq!(
        format!("{:x}", Sha256::digest(&invalid_bytes)),
        evidence["utf8"]["archive_sha256"]
    );
    fs::write(&invalid, invalid_bytes)?;
    let index = available(gzip_seek::ensure_gzip_block_index(&invalid, 1))?;
    let rows: Vec<_> = available(gzip_seek::read_gzip_block_lines(&invalid, &index, 0, 0, 10))?
        .into_iter()
        .map(|line| line.text)
        .collect();
    assert_eq!(json!(rows), evidence["utf8"]["raw"]);
    Ok(())
}

#[cfg(unix)]
#[test]
fn archives_are_published_readable_only_by_their_owner() -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let home = TestHome::new()?;
    let mode =
        |path: &Path| -> Result<u32> { Ok(fs::metadata(path)?.permissions().mode() & 0o777) };
    let path = home.0.join("private.jsonl.gz");
    let mut lines = Cursor::new(b"{\"type\":\"user\"}\n".as_slice());
    gzip_seek::write_blocked_gzip(&mut lines, &path, 65536)?;
    let created = mode(&path)?;

    // An archive with no seek index beside it is rewritten in place.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    fs::remove_file(home.0.join("private.jsonl.gz.gobby-gzip-index.json"))?;
    gzip_seek::ensure_gzip_block_index(&path, 65536)?;
    let rewritten = mode(&path)?;

    assert_eq!((created, rewritten), (0o600, 0o600));
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_linked_seek_index_is_ignored() -> Result<()> {
    use gobby_sessions::transcripts::index::build_index;
    use gobby_sessions::transcripts::parser::CliFormat;

    let home = TestHome::new()?;
    let path = home.0.join("archive.jsonl.gz");
    let mut lines = Cursor::new("{\"type\":\"user\"}\n".repeat(2).into_bytes());
    gzip_seek::write_blocked_gzip(&mut lines, &path, 65536)?;
    assert!(gzip_seek::load_gzip_block_index(&path)?.is_some());

    let sidecar = home.0.join("archive.jsonl.gz.gobby-gzip-index.json");
    let target = home.0.join("elsewhere.json");
    fs::rename(&sidecar, &target)?;
    std::os::unix::fs::symlink(&target, &sidecar)?;
    assert!(gzip_seek::load_gzip_block_index(&path)?.is_none());

    let counted = build_index(&path, CliFormat::Claude, "synthetic-session")
        .map(|index| index.raw_record_count)
        .map_err(|error| error.kind());
    assert_eq!(counted, Ok(2));
    assert!(fs::symlink_metadata(&sidecar)?.is_symlink());
    Ok(())
}

const PYTHON_ARCHIVES: &str = r#"
{
  "by_fixture": {
    "agy-print-tool-calls.jsonl": {
      "archive_hex": "1f8b08000000000002ffb5925b6bc2401085dffb2bca3e2bc4a88586228464aaa9c9266457e885b26ce356436322c9a6ad04ff7b37c5566db537eae39c39cc7c9c990a1552cc599c8ec53332b4062ab2328f0432d08840c8e032701dcba1a881e462fe2e3b3818d55a21b92c0ba5da3e065547b9e0528c19974ad335fda4a99d36b50ed5ba46ab6be8da75edc95229d2da7016826d5a146c1684be17d01e5a1e555b3cad0d1e724528788cd8c3350c0403f020345de60121661ffe9169b56f35f8339bfe0ddb418272f0057c99587b83caf36d70d740816b62ac984220818fc91fb26ad758721aa70f713ad9e2a203070f1ddcefd5862c4b58c493440dbea950ca67f5f6c7583cb1fb3811cac1f389ea55c8bc2bb2a49422e072bafd0f261dbc8d32231967a96a87828f8fe3b49079f92a152b032967339e2f763a96cbdb8f0975f627d407958f63fd3e98cebe7b9d3b2e30cbc714f08e63750fffde9d9fbff70b213df3a40b0400001f8b08000000000002ffb5925d6bc2301486eff72b24d70af5735686506cd0623fa4e92ee61821d6508b3695341d13f1bf2fa915ad226cb25de6bcef39e725e7d9834cd02d8ed9927e8141af0eb234e721050380de50001d8ccc29a803b1dbaa1a9c4da0037dc3c60e44c81843296582883c93a2e9b9ea1d724a045d622264ada5b57a0d4d6f689d40eb0e9add41ab33579e9409ca94e1c587a6310aa089cb7de5e021383ced2bd99e2fb2399e09ed73ac996db82ef4b10fd1cc73d103a9fa2a9558c56c1db3a8122b9858eed472c7436548d30d0ec9662307bfef012389daae0a3809b758c9d2457824f53d40947f52ee1e4d51ba58eca418488f7bd157f6183cca13f923456356346276d1d9c8d6b15a5b66384954e042386e3d4f28f58bcf9d5ab62dfff4701c6084224e9974d82959d64e239482f224217c57950e878feb6bf4ef5f630ce52dacd1ef8fa0df4323f03c5b1df7d50e6eb9d0ff9f59fd51669bda3f42db6ecfff9c49455431310b5734213f219344855a259332995a0998e7ec8ace1b082d966d69286a82f2246644556b65ee2a92778d05a0dfe440e896cb0400001f8b08000000000002ffad914f6b843010c5effb29969c57d0fd0795529075d8966a14630f6d2921eb0659d0b8c458ba88dfbd894a6b697b293dcebcf726bf99b4a856fc4c4fe2c8df90eb380b54578dcc38725118f910a0055297b329f78021b9dbe946ad986a6addf2230cbace24678a1f2953bab7b4975bcbbeb2ec756a6f5c67e3aed64fc65309c585315c27e07bbb147c9a46514013200f417a83ba59fb15653941218f24859012fffe9307e25b0821f1021a0221de1efe916c7c6f1cfc03dceaf73bc58187f5a5cc627184c91fb0b6064b5555413356143af7dc22c14a33dc3468999da991b58bc95ceb2d225cbe728907535e1d0e172da6da8327b931e3c9bc29f5c67db0ee83544c9216cb7b756418252e34af11a86cc4f0f2c794ae1bbc5ea64e95307f238ef3de3c1fcc46244d593279f9a676dd4b377b07865ef25787020000",
      "archive_sha256": "6339cb642ae5e9134fc3d5fbd071412701eb2742813f4e358b196b7f9c4e125d",
      "block_size": 969,
      "members": [
        {
          "compressed_end": 361,
          "compressed_start": 0,
          "data_sha256": "2d48db20265a2fa60fbf544baf0a37992118eb804aaa1746bd2676b70d9575ba",
          "header": "1f8b08000000000002ff",
          "raw_line_end": 6,
          "raw_line_start": 0,
          "uncompressed_end": 1035,
          "uncompressed_start": 0
        },
        {
          "compressed_end": 780,
          "compressed_start": 361,
          "data_sha256": "c6e7df7ef92ecdd6b5436e2867317fb7eee76d137f60a8d1142eda0f0410777f",
          "header": "1f8b08000000000002ff",
          "raw_line_end": 11,
          "raw_line_start": 6,
          "uncompressed_end": 2262,
          "uncompressed_start": 1035
        },
        {
          "compressed_end": 1105,
          "compressed_start": 780,
          "data_sha256": "735b0e17b960509ec6563eecf9996c7d8b14e2df04f8aafcb371f99a8f9fe4a7",
          "header": "1f8b08000000000002ff",
          "raw_line_end": 14,
          "raw_line_start": 11,
          "uncompressed_end": 2909,
          "uncompressed_start": 2262
        }
      ],
      "ranged_count": 3,
      "ranged_first_position": [
        2262,
        11
      ],
      "ranged_sha256": "73b91704e5f243cea18cc654125dbc5c4162f4e2db8821df7e448bf9f2684e7c",
      "raw_line_count": 14,
      "uncompressed_sha256": "c82c88163b8cbe473456b04c1e2912d51be7baf2d5bdd9ea92a2eeab054307b5"
    },
    "claude-golden-path.jsonl": {
      "archive_hex": "1f8b08000000000002ffad543d6fdb3010ddfb2b0866b52cb42960c05b8b78e890a56b121067f14c13e68740524e0cc3ff3d7792936868100e9d28debb7bf7ee89e45996538f722d878c492ea4c79cc150e02c537433a08ba1602814f8e37b879ebe45d9a378b6da6011263a8d41f450f64b79b97c3bbff142ce3617a0ca7f91cfd1f70e0fefc52546a74800a156d3be7330686c505b2e08e0396933ed6ce887c2d43beb50b110c272eadafe60da49e5b23f51222955b9241b0c25f0660299109f3f10de5c91cb65f195a4fe5430cf44fd86bc9f8beaa2f710b860388a3490536381680ea2be092dd67ff4f05daf9489dbed49a90e9c535c366f4a7fee88495dd3c7cca6403e644a1a5b5c9191573142002433f0dfcdccc031354ab859ad56a4b142244d6aab9c30b688295b345e3cca874921777a123b84b2be7af328ebdc8963ecffbb43bc35ee2ce4348dca7be0b3bdedbeffb8fd5965da0ee8d0eaa6832ae3284db421067ca1cb4362de8eb78ba6c6a884a06bdbfcddfcbabbdf2cbdaeba0418345f9e0aee42038b6627da23a496747f3a02beb025e3b2967734333d2f4ff4c0bc0242365a18b90400001f8b08000000000002ffad53cb4ec33010bcf31596b9362de5a14ab921e801090a82f6d456966b6f8385635bb6038da2fc3b9bb495520487489cfcd89dd9d9f1baa2b17440535a04f07440730881677851516f752720ac8960224d97d51112add5cc432874c484f684c94c498c09cd0b09094815bb60ba70924790247831721fd9e84bc90ce2d095b41ef421766584704a3d268e8700b227132e2a3f21aa56341442a0132b9a465f40dd97d2e6f98fbe9717c39be105e11b31bebcba5e936566379b32399f4c266bb2051e53b2b7a2b77a1be07fd56fb9d22013c14f3b108dc691b106762a3477c7b7d3364bc9cc12acfa4eb68825d613a93c88687d891c2a30f0defa839c5e623c707922e36d3a9b3fcca68fc9ebf4f6fe699a3c2fe62f8b39add7757d56f51e66dce58e0b74bd83c629c20eb989bf5274a37f7d8aa27d931f23d1d61950c3f3262f178eb1760818135c6bd6001b9071456ccaa1d24ff0ec90be1f97806a9435e1e8d62178206701f41643dc67458eb202d2d475d76fd8b546374b4aeff62865b2e1debe6f67a4fcbe0c0400001f8b08000000000002ff4d8d410a84400c04ef3ea3cffa81f9ca2a32c4200ba39149729061febe4158f0d8dd557483dd1723c1952b461cac9af7281aaa94d740721a9f86f4697fc544ca5a59bd58004f0a78fd6eb151c9bef144725c99eceda3cd50278aa319c9aa73475f7a1f7e251c04078b000000",
      "archive_sha256": "79b629d25406b47d1faa53873a3541e4b02856a02ec6c716d173ff8d1c69367e",
      "block_size": 794,
      "members": [
        {
          "compressed_end": 428,
          "compressed_start": 0,
          "data_sha256": "ad4b0a6aaafe9bbbec2305207053902781f6ab0ee66c96953fb1e0df361e32cc",
          "header": "1f8b08000000000002ff",
          "raw_line_end": 2,
          "raw_line_start": 0,
          "uncompressed_end": 1209,
          "uncompressed_start": 0
        },
        {
          "compressed_end": 832,
          "compressed_start": 428,
          "data_sha256": "7be8c4fd078a73e92ad1f3790944e142d12079113b7d1080d821a2fc8e093c76",
          "header": "1f8b08000000000002ff",
          "raw_line_end": 5,
          "raw_line_start": 2,
          "uncompressed_end": 2245,
          "uncompressed_start": 1209
        },
        {
          "compressed_end": 950,
          "compressed_start": 832,
          "data_sha256": "be91e9da45c346ae7e48a6ab0a39de2768751febd0e23cfdaaeee4b6a9eefc0f",
          "header": "1f8b08000000000002ff",
          "raw_line_end": 6,
          "raw_line_start": 5,
          "uncompressed_end": 2384,
          "uncompressed_start": 2245
        }
      ],
      "ranged_count": 1,
      "ranged_first_position": [
        2245,
        5
      ],
      "ranged_sha256": "29b26f3368114ec1aac770a2cc3c15073ea4bcbfe0542f6e4cf66c9083de5b48",
      "raw_line_count": 6,
      "uncompressed_sha256": "13d057f1096d469afd39f7887756c21e0d633f2e784719d5d687836b828dac53"
    },
    "codex-golden-path.jsonl": {
      "archive_hex": "1f8b08000000000002ffb5544d8bdb3010bdf75788e965978d93e614f0520884167ae8adb775308a3471446c4958a34dd2e0ffde919c34fd60a1a55b5f6ccfbc19bf99f7e433d0c92394d063f0ce06ac0d610713f0f2d43aa9a13c5f111d86201be45cefda1488017b7e53ce125a82f2e93bd4581fa9263c12e7f3ad844f9d6fb163a0a01d8a83d10d92685cabd10a2f693785613d0c6fce7f4e28256ae5525f42cd908cbce53f9a16573b693367c395804754056a9368a99c09091f7a35f3fb6636929afad30f4da2d792528368cdd6a0aeb5d96e39be5c8a622e1ee662b9ac6cc163d46375651f2c1e2e2f30a4eb6f66523190eb6a72aead956c5b0659d9e1857ba2cdc13a0fa39cc663e14f84818a432fbdcf72e4dde7b40d247af15ec88334bc756e19a6a94bda5927adbe3b57a03a5d4159417c167d6421723751ec2f025530dc3f8aa4e05d7fff08afabcf6aa4f181294532cefea4d2c824db2ba3d85e30db183bfb1a761c2ddab48c1758c37a028124c590f7702380474375da1b94ef26209ba6c786d5d5b58b346e6dce5e0c81c1c3ebcefa59f92f2cc06a94f436a66aa5491df9283db37c25346eb339a553c3e8c43ec99d9f996fdfc4748046cfe682fa628e5c55900cfb70a9bd66f207ea94f9b5438a8d4e7abb582c78e01796c6c3c796f237a352fc138092fa88ffddd94978f3efce6e1831b6124527aaaa82a7715b69eab5d8a2a4f2ea764efeeef86f9462af49230500001f8b08000000000002ffbd944d8bdb301086effd1542bdec42eca45f04bcf450b63e14ba6969b3a73818459e38a69265a4719334f8bfef488edbdd85b404422fc6ccbcf3f568a403c77d033ce1165c636a077985a0f9883762af8c2878721814de914ba31b0508054982f28fffd6682dea22dd816cb132b557503c07324414a72b2493ec553c59f0f1aaaac7bfdc86ac9192f42d2b64bd90459a657c519ad56a1fbd9c4ea74bb6068109db5645099871be1c7187025b47151e3705bb0aa9cb823a9a7849615a24c96212bf8b274cace4abd76fde2ed9c9d4bcebba1787cb51b993cddc18752b947a0a4419076471607f82256b68880c486a3f1305e4e17fc4852d5b0d353a9fb70fc86ba161888a50b81fee183b784281dc7b9e67f0b63c74e2c73f9e0951731b41b62322e270823031691586565a29c1911f6d0bdd7f02b71695822292022f45cf6d20d4784ccfb6753eaceab314bf3798aa201bd7a6a69d7348ee71bf42b132e559f8d64239a0d5b5d6d83e6d722a6fc2668651e086ad0903339615950589c6eef9b927205b8746074cb9ec311fa7f7a0fd5e788a81bcbf50bbc88228a2ad154d43cce94cea26dc2d49659059f69e89ada0bbeb13bad8e718105e1d322e7591f1240bd0bea51f3edea5b1b774d7370c618757f6fa865f7683fefa20f959fef11c3de9f4dc07e77b3a9b7f9aa59fa33e43f4e57efef57e1e5e9707948b9818740500001f8b08000000000002ffc552bb6ec3300cdcfb1506a7048893dd41a776edd6ad2e0c45620c017a181695070cff7b49c76e81a0438b0e9d4c8b47de91c701e8da2154d063ea6248d858420f1be8d4d54565a01a1684ce89a26f2846d768e51c8382f292c10b6afe93c7c61a81468397b2c3606c684b5256c0367499a6644854f4c563a1ceca52210dd3567a343a7aaf82590d35686f6aa86a90e2a23c16bb93ea772eb6bbb3352dd296c31ac6f5be20bcd0aa5fef611c1f869f4fe33125d522e7fae8e441a56413a94032490c841c556f9ff89889e537c2c680e953c1730cb885f1fd8fd43961ff3debb4b33b525e52a734fd9a5612b2e1ce21a1114304f9957fd1dd2b5bf174b376f2514c2917be0db0cc132bada08d87c35514315e1489f153bc01d5b7d9f314493adf0a9af94ca6aa32f1f49695cee54b72666912bae35d9b71646a5294d38c5b06e099b3a389286bcd7da1a23ee338fec3293cddf4f3bdcf07f101577a0e9b5a030000",
      "archive_sha256": "bfba922fbed3df5c3761923ad0b6d294caa006154808a333a21f6d4ba2b34237",
      "block_size": 1189,
      "members": [
        {
          "compressed_end": 536,
          "compressed_start": 0,
          "data_sha256": "fc2de2ebd93f9f8d0aa5a62a4eb4022197c65b0325484028c4c3f654f08e03f8",
          "header": "1f8b08000000000002ff",
          "raw_line_end": 6,
          "raw_line_start": 0,
          "uncompressed_end": 1315,
          "uncompressed_start": 0
        },
        {
          "compressed_end": 1058,
          "compressed_start": 536,
          "data_sha256": "205271d030ca1f3e63f2be4bf62f61a01148f960b18fe69822abdd4e4b80179b",
          "header": "1f8b08000000000002ff",
          "raw_line_end": 11,
          "raw_line_start": 6,
          "uncompressed_end": 2711,
          "uncompressed_start": 1315
        },
        {
          "compressed_end": 1421,
          "compressed_start": 1058,
          "data_sha256": "57ace8bc6361f8f61e2fe122ae0c41cfc766ee16a4ef013658ec077c9a367657",
          "header": "1f8b08000000000002ff",
          "raw_line_end": 16,
          "raw_line_start": 11,
          "uncompressed_end": 3569,
          "uncompressed_start": 2711
        }
      ],
      "ranged_count": 5,
      "ranged_first_position": [
        2711,
        11
      ],
      "ranged_sha256": "67752500b5fc36ed09d0f99844faadf18fe850c2746aee3d80ee1e351ab38147",
      "raw_line_count": 16,
      "uncompressed_sha256": "fe6373306a2501ad92de54f3793d2b195d67f131eea130245a2c583dbda26cd5"
    },
    "droid-golden-path.jsonl": {
      "archive_hex": "1f8b08000000000002ffad544d6be33010bdf75708f56ac789b7348b6f0bcda187bd2c7bea0742b1278e882519494e1382ff7b67ec244da1255a583098f1bc79f3de68e4030ffb1678c13d78afac113e481778c2b7e028e6459e9c73aa42606d9b0a4c5a398b61c283d28035bac5543ecdefd3e9cf349fff9de5c5748acf13ef6f0ea71e88f4b206ac1a98068ab4f3e0d2d955a6d913424e04c5813bdb10255563a2b4268009bc783e370bb0231fc3abe08fba6d4023848535b03755d510d86885b532ac27bc7fedaf4995380654684284defc6bbd678a6f445bdb08f4f4b92f548af0466ac22cc64899b60bc4bc520d08f240a7e8caacddd4d96870d2ee118826f1549d32350228189344086f1f190a8e99be4fae286af701bd5f68da41d905b894555aada5a1926ecb5c87631e6a58ba61d16dca462afdd1a5b6cbe55e0851caa6115471d90f170177565c42d320fdc6d35111fb3133700aca6042babaa3adf0c440dfc61dbf9dcfe728efba3ef4a862c750abc0c602966af6c29f478dd4eb95ad4086e23898171e351a3b7cfabfa341ce98d1247c3422fc5ad2522fcb59fee32e66622b89db8aea65ecd410c932630decf0dea09cd36a37b68e98920359fd43a33f8b5f0fbf17135dc55c013015dd9c38f680be59ba62d956ba0cb57f6be3d35feb017d1fff4cefd2819952a90500001f8b08000000000002ffbd53b14ec33014dcf90acbac759ba485206f4864408282205d68abcab55f8345125bb6231a45f9771c4a45592059982cdbefddbd3bbd6bb0ab35608a0bb096658047580a7f154649410cd82a779684fed9495fe258a1fd6f14449724b822519c86110d021a4c5f7cc9118336d8a8bc43ad2c18ffc155e9a074982e9b239f532adf1cf03bf0eee68b3727e420a43bedfd6e85fd674f7750bcd0823910c81a3ed16fd9e45d8a0cdc58d7b86d4703e874edbcbe1e8421d2cc5a1003f179ce64d103be59615b71eead5c61ea4c05ed50225514bd9c5b06e38b7180d89687d174b646cb4c6db735398fe3788d76c01c450733072b5516fe43e98ec91c3c1feba396777a26a52a612f6d5779dc945c6514cd15f2b3bca29d4744ca20210d70a78cdf229f08bb016394f99a72c8880698e831dc73324f6fe7c91d794aae6fee13f2b0481f17a9b763ddb667cdaf19ed2246a23f033a1b1cd09feea94233ee37a11be803e1a0ecd6350400001f8b08000000000002ff8d50cd4e032110befb18732e06495a0d575fc193b62194c50d090b1b068c0de1dd1dda6e35a6369e96cdf73b5f857c982d48982ca21e2dacc00df43ba4e806a6111d661d3213046447a4aca79970c1c586f127261e5f1e84e45cf2f52b511617592145df7d2f16849a18b2a5977cab4b6c8ed1ab82bf724d9c666dba24e8a9d3c6b8df1f9452467bafbaa6f3c35c724f429b3e6c523fa90ca9888b017bed1e7106cfc60aad7f2748a7b14cd408c9a6b5b6faae653f7bfaf123e1f9a47261bc87b66bedaede5c2d592c3ee33f36db5cdf8cf64837e63af92f9711595d9dee22ffe3aaba052cc650fa16644ec53668c7ebbe0082c41e7914020000",
      "archive_sha256": "2e744a765ad8f4d055d962c1fa5a05f299c3d7df633ebd1118ddfb28cffab87e",
      "block_size": 1019,
      "members": [
        {
          "compressed_end": 497,
          "compressed_start": 0,
          "data_sha256": "c61e6e0f4abff96284b59559f2e3a8bb8694060a2b19597319dabcd78ce3551f",
          "header": "1f8b08000000000002ff",
          "raw_line_end": 3,
          "raw_line_start": 0,
          "uncompressed_end": 1449,
          "uncompressed_start": 0
        },
        {
          "compressed_end": 867,
          "compressed_start": 497,
          "data_sha256": "cc8c2dc1f46e78bd5adc944b7b5ea4221aeecaf463ff67081b9619da89dd5108",
          "header": "1f8b08000000000002ff",
          "raw_line_end": 5,
          "raw_line_start": 3,
          "uncompressed_end": 2526,
          "uncompressed_start": 1449
        },
        {
          "compressed_end": 1127,
          "compressed_start": 867,
          "data_sha256": "370a121dc1a97f6016284dcd18b691fa375843dc2475fc3ef454c39e6a545ee2",
          "header": "1f8b08000000000002ff",
          "raw_line_end": 7,
          "raw_line_start": 5,
          "uncompressed_end": 3058,
          "uncompressed_start": 2526
        }
      ],
      "ranged_count": 2,
      "ranged_first_position": [
        2526,
        5
      ],
      "ranged_sha256": "3068f9925e67d174040cc26011007747f63fb538c1e209607dc5102c5cd14fc4",
      "raw_line_count": 7,
      "uncompressed_sha256": "b52e8b2398282b2b202b43d55f973340902547d949debc7741596df94b1deb61"
    },
    "grok-golden-path.jsonl": {
      "archive_hex": "1f8b08000000000002ffd5544b6f133110bef32b2c736513e01269af9cf203381164b9dea9d7c42fd9e3a651d4ffcecc3e5a545a09f500612f2bcff779c6dfbc2ef2474db164237bf979f3517e9001704c031dd5fd46bb6d855a5d8adb96078d4078d645872afb8b5ca03d936df203c4ce967424ce427ee27c5d0cb255282a90515b50666c91e926458488ccc773661ac23d1230fd7ab90fd9432086c011c4c90d1650cc1145d6386ee4037def2e7f590ba6e495d1def34b1d7ab655d0c58caa40f6da7008267d21ceec995c763038d656f4691f739b54df3a0f8a95b08762b6f968b7b3cc4d3e13971ea42a16172d11f830838444383d217c58907f9b10f5e8f055f91535368a44c5e7ea220c7fd00873a441fc9ea3ab6980d2a24228c1454d580a41c7e1c53ce433427dde08eb051a943b41aec4cc12dd515c7d611f05bda9b49f68926b25ead55492569562fb8b628dd72e3c2bdee424eac097a764fd725bb995450bf08e76e0c2b3e9e6e6dca1aec7ba32570f1c413142802eb6f1029c04b24d397ecafbdd6e3725ec5a7b624dd39b5ae27290b51943710fb2c7d2e0e13f1c73c6dceb636e1d8a9922ba200ef2dbdc105cd8efe21634f6cbe01fe42cfe27f1eb4012b10700001f8b08000000000002ffd5544d6f133110bdf32b2c736537a18022ed0d410e912020484e6db59ad8938da9d75ed9b33451d4ff8e673f0a546d857a69d8cb6adf3c3f7bde1bef51fe88de8546c9429ee553f94ad6483bafd367b9cfc14c22c668bc9bb48d06c2546f20401d6571944369c1e4ca5b8d2eab82bf4a9c81fc9bb31e0049dedb5281b5e5ad20431f12d2eb24814cf9ba36944a9180dab4974c4863915027507947e888d5e9d074a2b86776f72ae4f9347f974f056cd4ebb3376f2fc579e5379b43f672369b5d8a2d0215e2dae80a49dea4e7c5f1b91ce0131bb28cb5114bc6ef77c3fac8db06b85eb8a6ed1b671107352feedcfc6375694656c4f013c3c8eb6d20885771648e0abc43c995548050b575f2b76b90b1d2f051d8bece7c8ea68c3b48d86071e7e3733af9e82c0dee3d69948e1732b64aa57d2f6441a1c59bd39999d0ba9230d4c641aaa558c0e97b1dd882b1a83305746788c6453c422426ce3bdc9bc8864cfa0b925b5fc9d38df6afc66ef3edd17f0857f19fe081ae0bb1f42245bf13dba4267c10da0454e4c3e13f9c8080a01fcdfedbfcfdc7cff3bcd6279cf6d0c493eef1f7f972b558ce3f657da3d997f5eaeb7ad537fb0b0b296dcd020700001f8b08000000000002ffd554bb6ec3300cdcfb1581e6da2e3a7a4d977c40b70202632b8a5a8932242a0f18fef752b1dd0710b4e852b75e2cf38e27f24ca917cfd163e81a518bfbf24edc0aa768ef5bfe94a7124c15558cc66395ba164831de41001745dd8b09da64b2f6b65558e8e05f983391df398f534090f75636602db3c890cdb19050920ace2030e69d036c33ccd43533477d162e3a85ad41cd5880e306bb44798b3983c5c1d855b15b55070895f5ba3a9a562b2a7929067e6efa5fee16b442928ea3bc92cd3e61e6371e89e33981ceddc51575a2dc717ed5e2c1a32a97299852c0fc0b3aab48b56289125254e1c796e592a1a1854cbb32d3dc85ccf1ab733c57fb798e2f32082ea767b58ff9d2cc2c76e7c0064d3cedb7db7331151467f22c326e23a3b23b8620e8e4d8c4dce7302ceb947c13fcca9d4840294e9d8c13f9fd28f44f22a6a6e19d9f444d21a9e13f9dfdf5d83cdf727fe70678059cb280b924060000",
      "archive_sha256": "5c668d10278d2091cebc4e1241e16ba46ae23c159714c8bd9fe8aec1c35f0e79",
      "block_size": 1778,
      "members": [
        {
          "compressed_end": 456,
          "compressed_start": 0,
          "data_sha256": "54709014375ca5aa76fdf7120e667174fc2a8eb91433a3992ff0b03525a292d8",
          "header": "1f8b08000000000002ff",
          "raw_line_end": 8,
          "raw_line_start": 0,
          "uncompressed_end": 1969,
          "uncompressed_start": 0
        },
        {
          "compressed_end": 909,
          "compressed_start": 456,
          "data_sha256": "94d9fe8644522db1116db88fffc75dc590e203e26616d146e62b3b10dcef32bb",
          "header": "1f8b08000000000002ff",
          "raw_line_end": 15,
          "raw_line_start": 8,
          "uncompressed_end": 3763,
          "uncompressed_start": 1969
        },
        {
          "compressed_end": 1266,
          "compressed_start": 909,
          "data_sha256": "3a0639739e3473a405d396aabf07219a1759fbaeac281223c5215f6438b02fa2",
          "header": "1f8b08000000000002ff",
          "raw_line_end": 23,
          "raw_line_start": 15,
          "uncompressed_end": 5335,
          "uncompressed_start": 3763
        }
      ],
      "ranged_count": 8,
      "ranged_first_position": [
        3763,
        15
      ],
      "ranged_sha256": "7a98fc672dcf7c6f1ba154f583e5531de0878d01646124cc9ad770ac6db28876",
      "raw_line_count": 23,
      "uncompressed_sha256": "6080ddd1a4255d7d8490b50ca9bc9b2e760232ed105e6292dcc12d492de3584d"
    }
  },
  "legacy": {
    "decompressed": "first\nsecond\nlast",
    "input_hex": "1f8b08000000000002ff4bcb2c2a2ee12a4e4dcecf4be1ca492c2e01006b71420411000000",
    "input_sha256": "9dfb2d73d0d9dc2f14473585d68c1d2b55e2c0e0b395da6e8619f9090a2e76e5",
    "member_starts": [
      0,
      6,
      13
    ]
  },
  "truncated": {
    "error": "DecompressionError",
    "input_hex": "1f8b08000000000002ff4bcb2c2a2ee12a4e4dcecf4be1ca492c2e01006b714204110000",
    "input_sha256": "e2b20382b7b4735cb58a5deb626eded914a9ddc4a2ae32975232bcbec7f78fa9",
    "source_unchanged": true
  },
  "utf8": {
    "archive_hex": "1f8b08000000000002ffab562aa92c4855b252502a2d4e2d52d201d2a5992960be01885792999b5a5c92985b001232323032d335b0d035320f3134b2323000a2289022a092e2c4749029d54a45f93928c625e7e795a4e6958084ca12738046d7d6720100e917944b750000001f8b08000000000002ffab562aa92c4855b252502a2d4e2d52d201d2a5992960be21885792999b5a5c92985b001232323032d335b0d035320f3134b2323000a2289022a092e2c4749029d54a45f93928c625e7e795a4e695808432f3ca1273325374ff2bd5d6720100d5e54b2079000000",
    "archive_sha256": "e0a812e32fd919613b3a9fae9ed86d7eabfc015cf29cf417d27aca399891c1cd",
    "raw": [
      "{\"type\": \"user\", \"uuid\": \"u0\", \"timestamp\": \"2026-08-27T12:00:00Z\", \"message\": {\"role\": \"user\", \"content\": \"valid\"}}\n",
      "{\"type\": \"user\", \"uuid\": \"u1\", \"timestamp\": \"2026-08-27T12:00:00Z\", \"message\": {\"role\": \"user\", \"content\": \"invalid-�\"}}\n"
    ]
  }
}
"#;
