use serde::Deserialize;
use serde_json::Value;
use std::path::Path;

const CAPTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/closure_capture"
);

#[derive(Deserialize)]
pub struct Manifest {
    pub cases: Vec<ManifestCase>,
    pub derived: Vec<ManifestCase>,
    pub excluded: Vec<String>,
}

#[derive(Deserialize)]
pub struct ManifestCase {
    pub case_id: String,
}

#[derive(Deserialize)]
pub struct Vector {
    pub case_id: String,
    pub snapshot: Value,
    pub agent: Value,
    pub rules: Vec<Value>,
    pub expected: Decision,
}

#[derive(Debug, Deserialize)]
pub struct Decision {
    pub allowed: bool,
    pub blockers: Vec<String>,
    pub policy_revision: String,
    pub snapshot_revision: String,
}

pub fn manifest() -> Manifest {
    serde_json::from_str(include_str!("../fixtures/closure_capture/manifest.json"))
        .expect("decode closure capture manifest")
}

pub fn vector(case_id: &str) -> Vector {
    let path = Path::new(CAPTURES).join(format!("{case_id}.json"));
    let bytes = std::fs::read(&path).unwrap_or_else(|err| panic!("read {case_id}: {err}"));
    let vector: Vector =
        serde_json::from_slice(&bytes).unwrap_or_else(|err| panic!("decode {case_id}: {err}"));
    assert_eq!(vector.case_id, case_id, "fixture identity");
    vector
}

pub trait Subject {
    fn evaluate(&self, snapshot: &Value, agent: &Value, rules: &[Value]) -> Decision;
}

struct AllowAllClosure;

impl Subject for AllowAllClosure {
    fn evaluate(&self, _: &Value, _: &Value, _: &[Value]) -> Decision {
        Decision {
            allowed: true,
            blockers: Vec::new(),
            policy_revision: String::new(),
            snapshot_revision: String::new(),
        }
    }
}

pub fn subject() -> impl Subject {
    AllowAllClosure
}
