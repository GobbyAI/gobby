//! The `skill_reference_pointer` field normalizer on the Rust side: the shared vector file
//! (`tests/contracts/skill_reference_vectors.json`, also replayed by the Python normalizers), the
//! loader, and the driver's comparison. Every skill reference path token inside a declared string
//! becomes one fixed placeholder and the rest of the string stays pinned. Every skill name here is
//! synthetic.

use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::corpus::parse_case;
use super::differential::Observation;
use super::normalize::{Window, run_vector};
use super::{Replay, Transports, classify, contracts_dir, no_waivers, observe, open_window};
use super::{read_value, v3_case};

const NAME: &str = "skill_reference_pointer";
const CASE_FILE: &str = "comms_channel_status.json";
const POINTER: &str = "/response/body/name";
/// `POINTER` inside the response itself.
const ANSWER_POINTER: &str = "/body/name";

fn vector_file() -> Value {
    read_value(&contracts_dir().join("skill_reference_vectors.json"))
}

fn window_of(file: &Value) -> Window {
    let at = |key: &str| {
        OffsetDateTime::parse(file["window"][key].as_str().expect("bound"), &Rfc3339)
            .expect("window bound is RFC 3339")
    };
    Window {
        start: at("start"),
        end: at("end"),
    }
}

#[test]
fn skill_reference_vectors_replay_through_normalize_rs() {
    let file = vector_file();
    let window = window_of(&file);
    let mut problems = Vec::new();
    for vector in file["vectors"].as_array().expect("vectors") {
        let id = vector["id"].as_str().unwrap_or("vector");
        match (vector["expect"].as_str(), run_vector(vector, &window)) {
            (Some("pass"), Ok(normalized)) if normalized == vector["normalized"] => {}
            (Some("fail"), Err(error))
                if error
                    .to_string()
                    .contains(vector["error"].as_str().unwrap_or("\u{0}")) => {}
            (_, result) => problems.push(format!("{id}: {result:?}")),
        }
    }
    assert!(
        problems.is_empty(),
        "skill reference vectors do not hold: {problems:?}"
    );
}

/// The pilot case `CASE_FILE` whose recorded string at `POINTER` becomes `recorded`, declaring the
/// named normalizer there.
fn with_named_rule(recorded: &str) -> Value {
    let (mut value, _) = v3_case(CASE_FILE);
    *value
        .pointer_mut(POINTER)
        .expect("the pointer names a recorded string") = json!(recorded);
    value["normalizers"] = json!({POINTER: NAME});
    value
}

#[test]
fn the_loader_takes_the_skill_reference_pointer_normalizer() {
    let parsed = parse_case(&with_named_rule("Read @skill_reference@ before you plan."));
    assert!(
        parsed.is_ok(),
        "the loader refused the skill_reference_pointer normalizer: {parsed:?}"
    );
}

/// How the driver classifies `case` against an observed answer whose string at `POINTER` is
/// `answer`, the rest of the answer being the recording.
fn classified(recording: &Value, answer: &str) -> Result<Replay, String> {
    let case = parse_case(recording).map_err(|error| format!("{error:?}"))?;
    let mut response = recording["response"].clone();
    *response
        .pointer_mut(ANSWER_POINTER)
        .expect("the answer holds the string") = json!(answer);
    let observed = Observation {
        response,
        db_delta: Vec::new(),
        side_effects: Vec::new(),
    };
    classify(&case, &no_waivers(), &observed, &open_window()).map_err(|error| format!("{error:?}"))
}

#[test]
fn another_path_in_the_same_sentence_matches_and_another_sentence_does_not() {
    let recording = with_named_rule("Read @skill_reference@ before you plan.");
    let same = classified(
        &recording,
        "Read synthskill-b:references/other/deeper/y-z.md before you plan.",
    );
    let other = classified(
        &recording,
        "Skip synthskill-b:references/other/deeper/y-z.md before you plan.",
    );
    assert!(
        matches!(same, Ok(Replay::Match)),
        "another path in the same sentence does not match: {same:?}"
    );
    assert!(
        matches!(other, Ok(Replay::Diff { .. })),
        "another sentence is not a difference: {other:?}"
    );
}

#[tokio::test]
async fn a_recorded_placeholder_self_replays() {
    let recordings = [
        with_named_rule("Read @skill_reference@ before you plan."),
        with_named_rule("@skill_reference@"),
    ];
    let home = tempfile::tempdir().expect("home");
    let window = open_window();
    let mut problems = Vec::new();
    for recording in &recordings {
        let replay = match parse_case(recording) {
            Ok(case) => match observe(&case, home.path(), &window, &Transports::recorded()).await {
                Ok(observed) => classify(&case, &no_waivers(), &observed, &window)
                    .map_err(|error| format!("{error:?}")),
                Err(error) => Err(format!("{error:?}")),
            },
            Err(error) => Err(format!("{error:?}")),
        };
        if !matches!(replay, Ok(Replay::Match)) {
            problems.push(format!("{:?}: {replay:?}", recording.pointer(POINTER)));
        }
    }
    assert!(
        problems.is_empty(),
        "a recorded skill reference placeholder does not self-replay: {problems:?}"
    );
}
