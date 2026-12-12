use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use gobby_sessions::transcripts::gzip_seek::ensure_gzip_block_index;
use gobby_sessions::transcripts::message_stats::compute_message_stats;
use gobby_sessions::transcripts::normalize::normalize_transcript_records;
use gobby_sessions::transcripts::observations::collect_observations;
use gobby_sessions::transcripts::parser::{CliFormat, TranscriptParser};
use gobby_sessions::transcripts::protocol::{ParsedMessage, TranscriptRecord};
use gobby_sessions::transcripts::reader::{read_flat, read_summary, strict_live_counts};
use gobby_sessions::transcripts::render::{RenderState, render_transcript};
use gobby_sessions::transcripts::search::search_messages;
use gobby_sessions::transcripts::window::{
    WindowOrder, WindowRequest, render_window, render_window_with_clock,
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

#[path = "support/transcript_clock.rs"]
mod transcript_clock;
use transcript_clock::fixed_clock;

const CORPUS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/sessions_transcripts"
);
const SESSION: &str = "synthetic-session";

struct TestHome(PathBuf);

impl TestHome {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for TestHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn cases(kind: &str) -> Result<Vec<Value>> {
    let mut document: Value = serde_json::from_slice(&fs::read(
        Path::new(CORPUS).join("cases").join(format!("{kind}.json")),
    )?)?;
    match document["cases"].take() {
        Value::Array(values) => Ok(values),
        _ => anyhow::bail!("corpus cases missing in {kind}"),
    }
}

fn manifest() -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(
        Path::new(CORPUS).join("manifest.json"),
    )?)?)
}

fn case_input(home: &Path, manifest: &Value, case: &Value) -> Result<(PathBuf, CliFormat, String)> {
    let (path, source, content) = if let Some(fixture) = case["fixture"].as_str() {
        let spec = &manifest["fixtures"][fixture];
        let fixture_path = Path::new(CORPUS).join(spec["path"].as_str().context("fixture path")?);
        let path = home.join(fixture_path.file_name().context("fixture basename")?);
        fs::copy(&fixture_path, &path)?;
        let settings_path = fixture_path.with_extension("settings.json");
        if settings_path.is_file() {
            fs::copy(settings_path, path.with_extension("settings.json"))?;
        }
        let content = fs::read_to_string(&path)?;
        (
            path,
            spec["cli_format"].as_str().context("fixture source")?,
            content,
        )
    } else {
        let id = case["id"].as_str().context("case ID")?;
        let path = home.join(format!("{id}.jsonl"));
        let content = case["text"].as_str().context("case text")?.to_owned();
        fs::write(&path, &content)?;
        (
            path,
            case["cli_format"].as_str().context("case source")?,
            content,
        )
    };
    let format = match source {
        "claude" => CliFormat::Claude,
        "codex" => CliFormat::Codex,
        "droid" => CliFormat::Droid,
        "grok" => CliFormat::Grok,
        "agy" => CliFormat::Agy,
        _ => anyhow::bail!("unknown fixture source {source}"),
    };
    Ok((path, format, content))
}

fn parse(format: CliFormat, path: &Path, content: &str) -> Vec<TranscriptRecord> {
    TranscriptParser::new(format, Some(SESSION), Some(path), fixed_clock).parse_lines(content, 0)
}

fn number(value: &Value) -> Result<usize> {
    Ok(usize::try_from(
        value.as_u64().context("fixture unsigned number")?,
    )?)
}

fn decode_hex(value: &Value) -> Result<Vec<u8>> {
    let text = value.as_str().context("fixture hex")?;
    ensure!(
        text.is_ascii() && text.len().is_multiple_of(2),
        "invalid fixture hex"
    );
    (0..text.len())
        .step_by(2)
        .map(|start| Ok(u8::from_str_radix(&text[start..start + 2], 16)?))
        .collect()
}

#[track_caller]
fn available<T: std::fmt::Debug>(result: std::io::Result<T>) -> Result<T> {
    assert!(
        result.is_ok(),
        "expected available transcript reader: {result:?}"
    );
    Ok(result?)
}

#[test]
fn windows_render_and_stats_match_python() -> Result<()> {
    // tests/contracts/sessions_transcripts_replay_records.py:68–91
    // tests/contracts/sessions_transcripts_replay_windows.py:158–237,251–362
    let home = TestHome::new()?;
    let manifest = manifest()?;
    for case in cases("normalize")? {
        let (path, format, content) = case_input(&home.0, &manifest, &case)?;
        let records = normalize_transcript_records(format, parse(format, &path, &content));
        let expected = case["expect"]["records"]
            .as_array()
            .context("expected records")?;
        assert_eq!(
            records.len(),
            expected.len(),
            "{} normalized count",
            case["id"]
        );
        assert_eq!(
            serde_json::to_value(records)?,
            case["expect"]["records"],
            "{}",
            case["id"]
        );
    }
    for case in cases("statistics")? {
        let (path, format, content) = case_input(&home.0, &manifest, &case)?;
        let records = parse(format, &path, &content);
        assert_eq!(
            serde_json::to_value(compute_message_stats(format, &records))?,
            case["expect"]["stats"],
            "{}",
            case["id"]
        );
    }
    for case in cases("window")? {
        let operation = case["operation"].as_str().context("window operation")?;
        match operation {
            "reader_limit" => {
                // Red 5 sessions_transcripts::row_backed_reader_clamps_rendered_windows
                // replays the nine clamp queries. admission_and_owner_fail_before_io
                // replays the missing and foreign rows.
                continue;
            }
            "gzip" => {
                assert_gzip_windows(&home.0, &manifest, &case)?;
                continue;
            }
            "head" | "tail" | "incremental" | "budget" => {}
            operation => anyhow::bail!("unknown window operation {operation}"),
        }
        let (path, format, content) = case_input(&home.0, &manifest, &case)?;
        if operation == "incremental" {
            let records = parse(format, &path, &content);
            let expected = &case["expect"]["full_render"];
            assert_eq!(
                serde_json::to_value(render_transcript(format, SESSION, &records))?,
                *expected
            );
            for size in case["batch_sizes"]
                .as_array()
                .context("incremental sizes")?
            {
                let mut state = RenderState::default();
                let mut rendered = Vec::new();
                for batch in records.chunks(number(size)?) {
                    rendered.extend(state.append(format, SESSION, batch));
                }
                rendered.extend(state.finish());
                assert_eq!(
                    serde_json::to_value(rendered)?,
                    *expected,
                    "chunk size {size}"
                );
            }
            continue;
        }

        let limit = number(&case["limit"])?;
        if operation == "budget" {
            for (request, expected) in case["windows"]
                .as_array()
                .context("budget requests")?
                .iter()
                .zip(
                    case["expect"]["windows"]
                        .as_array()
                        .context("budget results")?,
                )
            {
                let order = if request["order"] == "head" {
                    WindowOrder::Head
                } else {
                    WindowOrder::Tail
                };
                let result = available(render_window_with_clock(
                    &path,
                    format,
                    SESSION,
                    WindowRequest {
                        order,
                        offset: request["offset"]
                            .as_u64()
                            .map(usize::try_from)
                            .transpose()?
                            .unwrap_or_default(),
                        limit: request["limit"]
                            .as_u64()
                            .map(usize::try_from)
                            .transpose()?
                            .unwrap_or(limit),
                        max_span: request["max_span"].as_u64().or(case["max_span"].as_u64()),
                    },
                    Some(&home.0.join("cache")),
                    fixed_clock,
                ))?;
                let mut actual = serde_json::to_value(result)?;
                actual["query"] = request.clone();
                assert_eq!(actual, *expected, "{} request {request}", case["id"]);
            }
        } else {
            for page in case["expect"]["pages"].as_array().context("window pages")? {
                let offset = number(&page["offset"])?;
                let result = available(render_window_with_clock(
                    &path,
                    format,
                    SESSION,
                    WindowRequest {
                        limit,
                        offset,
                        max_span: None,
                        order: if operation == "head" {
                            WindowOrder::Head
                        } else {
                            WindowOrder::Tail
                        },
                    },
                    Some(&home.0.join("cache")),
                    fixed_clock,
                ))?;
                let mut actual = serde_json::to_value(result)?;
                actual["offset"] = json!(offset);
                assert_eq!(actual, *page, "{} offset {offset}", case["id"]);
            }
        }
    }
    for case in cases("search")? {
        let (path, format, content) = case_input(&home.0, &manifest, &case)?;
        let records = parse(format, &path, &content);
        for row in case["expect"]["answers"]
            .as_array()
            .context("search answers")?
        {
            let query = &row["query"];
            let hits = search_messages(
                format,
                SESSION,
                &records,
                query["query"].as_str().context("search query")?,
                query["limit"]
                    .as_u64()
                    .map(usize::try_from)
                    .transpose()?
                    .unwrap_or_default(),
                query["full_content"].as_bool().unwrap_or_default(),
            );
            assert_eq!(serde_json::to_value(hits)?, row["results"]);
        }
    }

    // Python strict and replacement policies are separate reader paths.
    let evidence: Value = serde_json::from_str(PYTHON_SUPPLEMENTAL)?;
    let invalid = &evidence["utf8"];
    let live = home.0.join("invalid.jsonl");
    fs::write(&live, decode_hex(&invalid["live_hex"])?)?;
    let format = CliFormat::Claude;
    let window = available(render_window(
        &live,
        format,
        SESSION,
        WindowRequest {
            limit: 10,
            offset: 0,
            order: WindowOrder::Tail,
            max_span: None,
        },
        Some(&home.0.join("cache")),
    ))?;
    let mut expected_window = invalid["window"].clone();
    expected_window
        .as_object_mut()
        .context("window projection")?
        .remove("boundaries_used");
    assert_eq!(serde_json::to_value(window)?, expected_window);
    assert!(
        matches!(read_flat(&live, format, SESSION, 10), Err(error) if error.kind() == std::io::ErrorKind::InvalidData)
    );
    let counts = strict_live_counts(&live, Some("claude"), SESSION);
    assert_eq!(
        json!([
            counts.raw_record_count,
            counts.parsed_message_count,
            counts.detected_source,
            counts.unparseable
        ]),
        invalid["status_counts"]
    );

    let compressed = decode_hex(&invalid["archive_hex"])?;
    assert_eq!(
        format!("{:x}", Sha256::digest(&compressed)),
        invalid["archive_sha256"]
    );
    let archive = home.0.join("invalid.jsonl.gz");
    fs::write(&archive, compressed)?;
    assert_eq!(
        json!(available(read_flat(&archive, format, SESSION, 10))?),
        invalid["flat_archive"]
    );

    let summary_path = home.0.join("summary.jsonl");
    let mut summary = String::new();
    for index in 0..5 {
        let line = json!({
            "type": "user", "uuid": format!("u{index}"), "timestamp": "2026-08-27T12:00:00Z",
            "message": {"role": "user", "content": format!("summary-{index}")},
        });
        summary.push_str(&line.to_string());
        summary.push('\n');
    }
    fs::write(&summary_path, summary)?;
    assert_eq!(
        serde_json::to_value(available(read_summary(&summary_path, 2))?)?,
        evidence["summary"]
    );
    Ok(())
}

fn assert_gzip_windows(home: &Path, manifest: &Value, case: &Value) -> Result<()> {
    let receipt: Value = serde_json::from_str(PYTHON_GZIP_WINDOW)?;
    assert_eq!(case["id"], receipt["id"]);
    assert_eq!(case["block_size"], receipt["block_size"]);
    let (live, format, content) = case_input(home, manifest, case)?;
    let bytes = decode_hex(&receipt["archive_hex"])?;
    assert_eq!(
        format!("{:x}", Sha256::digest(&bytes)),
        receipt["archive_sha256"]
    );
    assert_eq!(
        format!("{:x}", Sha256::digest(content.as_bytes())),
        receipt["source_sha256"]
    );
    let archive = live.with_extension("jsonl.gz");
    fs::write(&archive, bytes)?;

    let expected = &case["expect"];
    let block_size = number(&case["block_size"])?;
    let blocks = available(ensure_gzip_block_index(&archive, block_size))?;
    assert_eq!(receipt["block_count"], expected["blocks"]);
    assert_eq!(json!(blocks.blocks.len()), expected["blocks"]);
    let limit = number(&case["limit"])?;
    let mut offset = 0;
    let mut newest_first = Vec::new();
    for page in expected["pages"].as_array().context("archive tail pages")? {
        let result = available(render_window_with_clock(
            &archive,
            format,
            SESSION,
            WindowRequest {
                limit,
                offset,
                order: WindowOrder::Tail,
                max_span: None,
            },
            Some(&home.join("cache")),
            fixed_clock,
        ))?;
        let mut actual = serde_json::to_value(&result)?;
        actual["offset"] = json!(offset);
        assert_eq!(actual, *page, "archive tail offset {offset}");
        assert_eq!(json!(result.total_groups), expected["total_groups"]);
        offset += result.returned_count;
        newest_first.extend(result.groups.into_iter().rev());
    }
    assert_eq!(json!(offset), expected["total_groups"]);
    newest_first.reverse();
    let full = render_transcript(format, SESSION, &parse(format, &live, &content));
    assert_eq!(
        json!(newest_first == full),
        expected["pages_equal_full_render"]
    );

    for row in expected["reader_windows"]
        .as_array()
        .context("archive reader windows")?
    {
        let query = &row["query"];
        let result = available(render_window_with_clock(
            &archive,
            format,
            SESSION,
            WindowRequest {
                limit: number(&query["limit"])?,
                offset: number(&query["offset"])?,
                order: if query["order"] == "head" {
                    WindowOrder::Head
                } else {
                    WindowOrder::Tail
                },
                max_span: None,
            },
            Some(&home.join("cache")),
            fixed_clock,
        ))?;
        let mut actual = serde_json::to_value(result)?;
        actual["query"] = query.clone();
        assert_eq!(actual, *row, "archive reader request {query}");
    }
    Ok(())
}

// red3_gzip_window_receipt.json, SHA256 fbf237f15cc0a837ea4cebfa9fbd3bf6b9419fea5addaf5e23c18fb48fa84a5a.
const PYTHON_GZIP_WINDOW: &str = r#"
{
  "archive_hex": "1f8b08000000000002ff9591cf6a843010c6ef7d8a90735d628476f1d827e8a1a72e65091a54307fc84c288becbb77226ad5426d21874c66beccef9b1938debce6258fa0037fe43176758a04ddb1331a50194f0f52c8a74c9c33f9fc96cb52083aef544205a01ad20f3cb87ef54fe52c6a8bf4f01a9cf1c844c942b4ecb3ab1b8d0c507b264efc7e7f18660205d0513b122d18ea1823df618c3a034d96a413d3fae705ecb23446e7fa2b71537654a778945b6552fe45419b72d6474c2d2a678cb2a95257ad9bbc90958fb59bed3cc3b111f9b779eeb08386d8275fb389ebd6c2f71e66cc5f2863714859fc6febf9cfade7e3d6bf009552cba4780200001f8b08000000000002ffa551cb4ec33010bcf315d69e1be41a70918ffd020e9c40a8b2522b8d143fe45dab4251fe1d3b24052a4a40dcd6bb3bb3339e1ee8351850a0115b24ed08569052bb2fad9b5c536b4deedb901b820b59f1fb4a6c1ed74271aef8ed535ec90ba89b4cd2c388b3d854051a7d77ce5c7b472657eab99f0f93f7dd2ea1c9d3115dde23dc695be65b8d873273215139517b6bb52b9ba63e788664025bc330bc0cc3d58934f3c50f2371d9c8dd999149fbc47349763498bae26b36b1fb6ae1848359e60f2a935c54297fa7121ea2b78198502c26c78eedbe31f4fe53e21a3e2bf82ef565199b4ba9cbffa52eff96ba98527f03819e97c2c40200001f8b08000000000002ffad914d6bc3300c86effb1546e766380e648d8ffb053bf4d4318a494d1a883fb065ca08f9ef93d396867d6587dd2c4bafde47d208f8ee3548485107d8404afd91a250d31b7ba3232ae3e9437051177c5b88a75d2924e7926ff75442055175a41f21b861d1a77516b54590afe3cd019d1b0e41c734606e9e232a3ecc7e392aeaa50e226acf044c6fd3f4307e4f999a55cae66f94f0129cf1c82ac942b2ecdc1f3b8d6c46a81e6149a062ecc9cee21d43ad6294fc13c6ac33b12bb2f4cab4ecfcd3fa889bb2f79565b95526e79f553ce59cf509b345eb8c513657eaf6e4aeb3d028bfec33ac0f52fefbd59baf57af2e57ff0056c97ddc9c020000",
  "archive_sha256": "0f8bbcb6b34e8019fd37c55840e170f7bf1564af8ba4ea5ddc0acc9640ca3573",
  "block_count": 3,
  "block_size": 600,
  "expect_sha256": "0412655768c614955e62cfad8f0820cd54f546859a54e5b0d9f4f01c28f30fa4",
  "id": "window_gzip_archive_equals_full_render",
  "source_sha256": "b9ab05a53e10cfc05abd94dd76538b10b752dbc44f46ea05566ae7f99e492c65"
}
"#;

fn observation_records(sample: &Map<String, Value>) -> Vec<TranscriptRecord> {
    [
        "",
        "unknown",
        "unknown_result",
        "observed_custom",
        "observed_custom",
    ]
    .into_iter()
    .map(|name| {
        TranscriptRecord::Message(ParsedMessage {
            index: 7,
            role: "assistant".into(),
            content: json!(""),
            content_type: "tool_use".into(),
            timestamp: "2026-08-27T12:00:00+00:00".into(),
            tool_name: Some(name.into()),
            tool_input: Some(sample.clone()),
            ..ParsedMessage::default()
        })
    })
    .collect()
}

#[test]
fn observations_are_bounded_and_redacted() -> Result<()> {
    // src/gobby/sessions/observation_tracker.py:20,44–167
    // src/gobby/storage/unmodeled_observations.py:103–119,620–697
    let home = TestHome::new()?;
    let manifest = manifest()?;
    for case in cases("observation")? {
        let (path, format, content) = case_input(&home.0, &manifest, &case)?;
        let records = parse(format, &path, &content);
        let observed = collect_observations(Some(SESSION), "claude", &records);
        let expected = case["expect"]["observations"]
            .as_array()
            .context("observation rows")?;
        let actual: Vec<_> = observed
            .iter()
            .map(|row| json!([row.kind, row.name, row.source_line]))
            .collect();
        let identities: Vec<_> = expected
            .iter()
            .map(|row| {
                let event = &row["args"][0];
                json!([event["kind"], event["name"], event["source_line"]])
            })
            .collect();
        assert_eq!(actual, identities, "unknown record observations");
    }
    let evidence: Value = serde_json::from_str(PYTHON_SUPPLEMENTAL)?;
    let secret = "never-persist-sentinel";
    let mut sample = Map::from_iter([
        ("API_TOKEN".to_owned(), json!(secret)),
        (
            "nested".to_owned(),
            json!({"password": secret, "safe": "x".repeat(260), "depth": {"a": {"b": [secret]}}}),
        ),
        ("list".to_owned(), json!((0..12).collect::<Vec<_>>())),
        (
            "wide".to_owned(),
            json!(
                (0..24)
                    .map(|i| (format!("key-{i:03}"), json!(i)))
                    .collect::<Map<_, _>>()
            ),
        ),
    ]);
    for field in 0..52 {
        sample.insert(format!("field-{field:03}"), json!(field));
    }
    let actual = serde_json::to_value(collect_observations(
        Some(SESSION),
        "claude",
        &observation_records(&sample),
    ))?;
    assert_eq!(actual, evidence["observations"]);
    assert!(!actual.to_string().contains(secret));

    // red3_oracle_supplement_receipt.json, nested_observations
    let secret = "never-persist-nested-sentinel";
    let sample = Map::from_iter([
        ("API_TOKEN".into(), json!(secret)),
        (
            "branch".into(),
            json!({"level_two": {"level_three": {"leaf": secret}}, "password": secret}),
        ),
        ("list".into(), json!((0..12).collect::<Vec<_>>())),
        ("string".into(), json!("x".repeat(260))),
        (
            "wide".into(),
            json!(
                (0..24)
                    .map(|i| (format!("key-{i:03}"), json!(i)))
                    .collect::<Map<_, _>>()
            ),
        ),
    ]);
    let record = observation_records(&sample)
        .into_iter()
        .nth(3)
        .context("custom tool record")?;
    let actual = serde_json::to_value(collect_observations(Some(SESSION), "claude", &[record]))?;
    let mut wide = (0..20)
        .map(|i| (format!("key-{i:03}"), json!(i)))
        .collect::<Map<_, _>>();
    wide.insert("...".into(), json!("4 more keys"));
    let expected = json!([{
        "kind": "tool_name",
        "name": "observed_custom",
        "sample": {
            "API_TOKEN": "[redacted]",
            "branch": {"level_two": {"level_three": "<dict:1>"}, "password": "[redacted]"},
            "list": [0, 1, 2, 3, 4, 5, 6, 7, "... 4 more items"],
            "string": format!("{}...<truncated:260>", "x".repeat(240)),
            "wide": wide,
        },
        "sample_hash": "f410cbbf9730f4722e45f7cde970c4a9a2336dad78322aea8894a39bb0fb18f3",
        "sample_keys": ["API_TOKEN", "branch", "list", "string", "wide"],
        "server_name": "",
        "source": "claude",
        "source_line": 7,
        "source_ref": "7",
        "tool_type": "unknown",
    }]);
    assert_eq!(actual, expected);
    assert!(!actual.to_string().contains(secret));
    Ok(())
}

/// Operator ruling, 2026-12-11: a transcript path whose last component is a symbolic link
/// is refused. Python follows it.
#[cfg(unix)]
#[test]
fn readers_refuse_linked_transcripts_and_archives() -> Result<()> {
    use gobby_sessions::transcripts::gzip_seek::write_blocked_gzip;

    let home = TestHome::new()?;
    let live = home.0.join("live.jsonl");
    let text = "{\"type\":\"user\"}\n";
    fs::write(&live, text)?;
    let archive = home.0.join("archive.jsonl.gz");
    write_blocked_gzip(&mut text.as_bytes(), &archive, 65536)?;

    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (name, target) in [("linked.jsonl", &live), ("linked.jsonl.gz", &archive)] {
        let path = home.0.join(name);
        std::os::unix::fs::symlink(target, &path)?;
        let request = WindowRequest {
            order: WindowOrder::Head,
            offset: 0,
            limit: 10,
            max_span: None,
        };
        // The archive window runs last: it may rewrite an archive that has no seek index.
        let outcomes = [
            (
                "flat",
                read_flat(&path, CliFormat::Claude, SESSION, 10).map(|_| ()),
            ),
            ("summary", read_summary(&path, 10).map(|_| ())),
            (
                "window",
                render_window(&path, CliFormat::Claude, SESSION, request, None).map(|_| ()),
            ),
        ];
        for (reader, outcome) in outcomes {
            actual.push((name, reader, outcome.map_err(|error| error.kind())));
            expected.push((name, reader, Err::<(), _>(std::io::ErrorKind::InvalidInput)));
        }
    }
    assert_eq!(actual, expected);
    Ok(())
}

const PYTHON_SUPPLEMENTAL: &str = r#"
{
  "utf8": {
    "archive_hex": "1f8b08000000000002ffab562aa92c4855b252502a2d4e2d52d201d2a5992960be01885792999b5a5c92985b001232323032d335b0d035320f3134b2323000a2289022a092e2c4749029d54a45f93928c625e7e795a4e6958084ca12738046d7d6720100e917944b750000001f8b08000000000002ffab562aa92c4855b252502a2d4e2d52d201d2a5992960be21885792999b5a5c92985b001232323032d335b0d035320f3134b2323000a2289022a092e2c4749029d54a45f93928c625e7e795a4e695808432f3ca1273325374ff2bd5d6720100d5e54b2079000000",
    "archive_sha256": "e0a812e32fd919613b3a9fae9ed86d7eabfc015cf29cf417d27aca399891c1cd",
    "flat_archive": [
      {
        "content": "valid",
        "content_type": "text",
        "message_index": 0,
        "raw_json": {
          "message": {
            "content": "valid",
            "role": "user"
          },
          "timestamp": "2026-08-27T12:00:00Z",
          "type": "user",
          "uuid": "u0"
        },
        "role": "user",
        "session_id": "synthetic-session",
        "timestamp": "2026-08-27T12:00:00+00:00",
        "tool_input": null,
        "tool_name": null,
        "tool_result": null,
        "tool_use_id": null
      },
      {
        "content": "invalid-�",
        "content_type": "text",
        "message_index": 1,
        "raw_json": {
          "message": {
            "content": "invalid-�",
            "role": "user"
          },
          "timestamp": "2026-08-27T12:00:00Z",
          "type": "user",
          "uuid": "u1"
        },
        "role": "user",
        "session_id": "synthetic-session",
        "timestamp": "2026-08-27T12:00:00+00:00",
        "tool_input": null,
        "tool_name": null,
        "tool_result": null,
        "tool_use_id": null
      }
    ],
    "gzip_raw_lines": [
      "{\"type\": \"user\", \"uuid\": \"u0\", \"timestamp\": \"2026-08-27T12:00:00Z\", \"message\": {\"role\": \"user\", \"content\": \"valid\"}}\n",
      "{\"type\": \"user\", \"uuid\": \"u1\", \"timestamp\": \"2026-08-27T12:00:00Z\", \"message\": {\"role\": \"user\", \"content\": \"invalid-�\"}}\n"
    ],
    "live_hex": "7b2274797065223a202275736572222c202275756964223a20227530222c202274696d657374616d70223a2022323032362d30382d32375431323a30303a30305a222c20226d657373616765223a207b22726f6c65223a202275736572222c2022636f6e74656e74223a202276616c6964227d7d0a7b2274797065223a202275736572222c202275756964223a20227531222c202274696d657374616d70223a2022323032362d30382d32375431323a30303a30305a222c20226d657373616765223a207b22726f6c65223a202275736572222c2022636f6e74656e74223a2022696e76616c69642dff227d7d0a",
    "status_counts": [
      0,
      0,
      null,
      true
    ],
    "strict_flat_error": "UnicodeDecodeError",
    "window": {
      "boundaries_used": 0,
      "degraded": false,
      "degraded_reason": null,
      "groups": [
        {
          "content": "valid",
          "content_blocks": [
            {
              "block_type": null,
              "content": "valid",
              "raw": null,
              "server_name": null,
              "source": null,
              "source_line": 0,
              "tool_calls": null,
              "tool_name": null,
              "type": "text"
            }
          ],
          "id": "synthetic-session-user-0",
          "model": null,
          "role": "user",
          "timestamp": "2026-08-27T12:00:00+00:00",
          "usage": null
        },
        {
          "content": "invalid-�",
          "content_blocks": [
            {
              "block_type": null,
              "content": "invalid-�",
              "raw": null,
              "server_name": null,
              "source": null,
              "source_line": 1,
              "tool_calls": null,
              "tool_name": null,
              "type": "text"
            }
          ],
          "id": "synthetic-session-user-1",
          "model": null,
          "role": "user",
          "timestamp": "2026-08-27T12:00:00+00:00",
          "usage": null
        }
      ],
      "parsed_message_count": 2,
      "returned_count": 2,
      "total_groups": 2
    }
  },
  "summary": {
    "partial": false,
    "records": [
      {
        "message": {
          "content": "summary-3",
          "role": "user"
        },
        "timestamp": "2026-08-27T12:00:00Z",
        "type": "user",
        "uuid": "u3"
      },
      {
        "message": {
          "content": "summary-4",
          "role": "user"
        },
        "timestamp": "2026-08-27T12:00:00Z",
        "type": "user",
        "uuid": "u4"
      }
    ],
    "truncated": true
  },
  "observations": [
    {
      "kind": "tool_name",
      "name": "observed_custom",
      "sample": {
        "...": "36 more keys",
        "API_TOKEN": "[redacted]",
        "field-000": 0,
        "field-001": 1,
        "field-002": 2,
        "field-003": 3,
        "field-004": 4,
        "field-005": 5,
        "field-006": 6,
        "field-007": 7,
        "field-008": 8,
        "field-009": 9,
        "field-010": 10,
        "field-011": 11,
        "field-012": 12,
        "field-013": 13,
        "field-014": 14,
        "field-015": 15,
        "field-016": 16,
        "field-017": 17,
        "field-018": 18
      },
      "sample_hash": "597ed9ec40e6f81facf9c90365a00f57ba8413b40e11d99ab8f556b2ac5d7be4",
      "sample_keys": [
        "API_TOKEN",
        "field-000",
        "field-001",
        "field-002",
        "field-003",
        "field-004",
        "field-005",
        "field-006",
        "field-007",
        "field-008",
        "field-009",
        "field-010",
        "field-011",
        "field-012",
        "field-013",
        "field-014",
        "field-015",
        "field-016",
        "field-017",
        "field-018",
        "field-019",
        "field-020",
        "field-021",
        "field-022",
        "field-023",
        "field-024",
        "field-025",
        "field-026",
        "field-027",
        "field-028",
        "field-029",
        "field-030",
        "field-031",
        "field-032",
        "field-033",
        "field-034",
        "field-035",
        "field-036",
        "field-037",
        "field-038",
        "field-039",
        "field-040",
        "field-041",
        "field-042",
        "field-043",
        "field-044",
        "field-045",
        "field-046",
        "field-047",
        "field-048"
      ],
      "server_name": "",
      "source": "claude",
      "source_line": 7,
      "source_ref": "7",
      "tool_type": "unknown"
    }
  ]
}
"#;
