//! A synthetic cited cli case over a fixture waiver manifest, replayed through the Rust loader,
//! pinned against the Python replay (`tests/contracts/test_corpus_cli_cited.py`).
//!
//! The fixture corpus carries one cli case that cites a waiver from the fixture waiver manifest
//! beside it, never from the embedded manifest. Its self-replay is Waived with the entry's id, and
//! the Python answer it recorded is a diff against the native answer it asserts. An unknown waiver
//! or a foreign surface refuses the replay, and the same case without its citation matches its
//! recording.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::cited_fixture::{fixture_dir, self_replay_corpus};
use super::corpus::parse_case;
use super::differential::Observation;
use super::{DriverError, Replay, classify, open_window, read_value};
use gobby_daemon::front_door::waivers::WaiverManifest;

const CASE: &str = "cli_cited_schema_help";
const WAIVER: &str = "probe.cli-schema.native-help";
const SURFACE: &str = "CLI gobby schema";
const FOREIGN_SURFACE: &str = "CLI gobby schema apply";

fn fixture_corpus() -> PathBuf {
    fixture_dir().join("corpus")
}

fn fixture_waivers() -> PathBuf {
    fixture_dir().join("parity-waivers.json")
}

fn fixture_case() -> Value {
    read_value(&fixture_corpus().join(format!("{CASE}.json")))
}

fn native_answer() -> Value {
    json!({
        "exit": 0,
        "stdout": concat!(
            "Usage: gobby schema [OPTIONS] COMMAND [ARGS]...\n\n",
            "  Inspect or apply the hub schema migration chain.\n\n",
            "Options:\n  --help  Show this message and exit.\n\n",
            "Commands:\n  apply  Apply every pending migration.\n",
            "  plan   Print the pending migration plan.\n",
        ),
        "stderr": "",
    })
}

/// A waiver manifest at `path` holding `entries`.
fn waivers_file(path: &Path, entries: Vec<Value>) -> PathBuf {
    let text = json!({"schema_version": 1, "waivers": entries}).to_string();
    std::fs::write(path, text).expect("write waiver manifest");
    path.to_path_buf()
}

/// The fixture manifest's one entry with its surface replaced.
fn fixture_entry_for(surface: &str) -> Value {
    let mut entry = read_value(&fixture_waivers())["waivers"][0].clone();
    entry["surface"] = json!(surface);
    entry
}

/// A copy of the fixture corpus under `root` whose one case is `case`; returns its manifest path.
fn corpus_copy(root: &Path, case: &Value) -> PathBuf {
    std::fs::create_dir_all(root).expect("corpus dir");
    let manifest = root.join("manifest.json");
    std::fs::copy(fixture_corpus().join("manifest.json"), &manifest).expect("copy manifest");
    std::fs::write(root.join(format!("{CASE}.json")), case.to_string()).expect("write case");
    manifest
}

#[tokio::test]
async fn the_fixture_cited_cli_case_self_replays_waived_over_the_fixture_manifest() {
    let replayed = self_replay_corpus(&fixture_corpus().join("manifest.json"), &fixture_waivers())
        .await
        .expect("the fixture corpus replays");
    assert_eq!(
        replayed,
        vec![(
            CASE.to_owned(),
            Replay::Waived {
                waiver: WAIVER.to_owned()
            }
        )],
        "the fixture corpus does not self-replay as one Waived citation of {WAIVER}"
    );
    let value = fixture_case();
    assert_eq!(
        value["native_response"],
        native_answer(),
        "the fixture case asserts another answer"
    );
    let case = parse_case(&value).expect("the fixture case parses");
    let text = std::fs::read_to_string(fixture_waivers()).expect("read fixture waivers");
    let waivers = WaiverManifest::parse(&text).expect("the fixture waiver manifest parses");
    let python_leg = Observation {
        response: value["response"].clone(),
        db_delta: Vec::new(),
        side_effects: Vec::new(),
    };
    assert_eq!(
        classify(&case, &waivers, &python_leg, &open_window()).expect("classify"),
        Replay::Diff {
            pointer: "/response/stdout".to_owned()
        },
        "the recorded Python answer is not a diff against the native answer"
    );
}

#[tokio::test]
async fn a_cited_self_replay_refuses_a_waiver_the_manifest_does_not_hold() {
    let dir = tempfile::tempdir().expect("tempdir");
    let waivers = waivers_file(&dir.path().join("parity-waivers.json"), Vec::new());
    let result = self_replay_corpus(&fixture_corpus().join("manifest.json"), &waivers).await;
    assert!(
        matches!(&result, Err(DriverError::Waiver(detail)) if detail.contains(WAIVER)),
        "a citation of {WAIVER} over an empty waiver manifest is not refused: {result:?}"
    );
}

#[tokio::test]
async fn a_cited_self_replay_refuses_a_waiver_for_another_surface() {
    let dir = tempfile::tempdir().expect("tempdir");
    let entry = fixture_entry_for(FOREIGN_SURFACE);
    let waivers = waivers_file(&dir.path().join("parity-waivers.json"), vec![entry]);
    let result = self_replay_corpus(&fixture_corpus().join("manifest.json"), &waivers).await;
    assert!(
        matches!(
            &result,
            Err(DriverError::Waiver(detail))
                if detail.contains(FOREIGN_SURFACE) && detail.contains(SURFACE)
        ),
        "a citation of {WAIVER} whose entry names {FOREIGN_SURFACE:?} is not refused: {result:?}"
    );
}

#[tokio::test]
async fn the_fixture_case_without_its_citation_matches_its_recording() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut uncited = fixture_case();
    let object = uncited.as_object_mut().expect("case object");
    object.shift_remove("waiver");
    object.shift_remove("native_response");
    let manifest = corpus_copy(&dir.path().join("corpus"), &uncited);
    let replayed = self_replay_corpus(&manifest, &fixture_waivers())
        .await
        .expect("the uncited copy replays");
    assert_eq!(
        replayed,
        vec![(CASE.to_owned(), Replay::Match)],
        "the fixture case without its citation does not match its recording"
    );
}
