use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use gobby_core::route_family::BoxFut;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{FactReads, is_foreign_landing_merge, session_dirty_file_set_for_checkout};
use crate::engine::observers::Read;

type Lookup = (String, String, String);

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Case {
    Checkout(CheckoutCase),
    Landing(LandingCase),
}

#[derive(Deserialize)]
struct CheckoutCase {
    name: String,
    variables: Map<String, Value>,
    project_path: String,
    paths: BTreeSet<String>,
    root_reads: Vec<Option<String>>,
}

#[derive(Deserialize)]
struct LandingCase {
    name: String,
    command: Value,
    project_id: String,
    session_id: String,
    worktrees: BTreeMap<String, BranchRow>,
    clones: BTreeMap<String, BranchRow>,
    foreign_landing: bool,
    lookups: Vec<Lookup>,
}

#[derive(Deserialize)]
struct BranchRow {
    owner: Option<String>,
    #[serde(default)]
    error: bool,
}

#[derive(Default)]
struct FakeReads {
    worktrees: BTreeMap<String, BranchRow>,
    clones: BTreeMap<String, BranchRow>,
    root_reads: Mutex<Vec<Option<String>>>,
    lookups: Mutex<Vec<Lookup>>,
}

impl FakeReads {
    fn branch_owner(
        &self,
        kind: &str,
        rows: &BTreeMap<String, BranchRow>,
        project_id: &str,
        branch: &str,
    ) -> Read<Option<String>> {
        self.lookups
            .lock()
            .unwrap()
            .push((kind.into(), project_id.into(), branch.into()));
        match rows.get(branch) {
            Some(row) if row.error => Read::Unavailable,
            Some(row) => Read::Available(row.owner.clone()),
            None => Read::Missing,
        }
    }
}

impl FactReads for FakeReads {
    fn checkout_root<'a>(&'a self, raw: &'a str) -> BoxFut<'a, Read<String>> {
        Box::pin(async move {
            let result: Read<String> = match raw {
                "/checkouts/link" => Read::Available("/checkouts/main".into()),
                "/checkouts/unavailable" => Read::Unavailable,
                root if root.starts_with('/') => Read::Available(root.into()),
                _ => Read::Missing,
            };
            let resolved = match &result {
                Read::Available(root) => Some(root.clone()),
                Read::Missing | Read::Unavailable => None,
            };
            self.root_reads.lock().unwrap().push(resolved);
            result
        })
    }

    fn worktree_branch_owner<'a>(
        &'a self,
        project_id: &'a str,
        branch: &'a str,
    ) -> BoxFut<'a, Read<Option<String>>> {
        Box::pin(async move { self.branch_owner("worktree", &self.worktrees, project_id, branch) })
    }

    fn clone_branch_owner<'a>(
        &'a self,
        project_id: &'a str,
        branch: &'a str,
    ) -> BoxFut<'a, Read<Option<String>>> {
        Box::pin(async move { self.branch_owner("clone", &self.clones, project_id, branch) })
    }
}

fn cases() -> impl Iterator<Item = Case> {
    include_str!("../../../tests/fixtures/rule_1h_facts/checkout_and_landing.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid checkout or landing row"))
}

#[tokio::test]
async fn session_dirty_file_set_for_checkout_matches_python() {
    let mut compared = 0;
    for case in cases() {
        let Case::Checkout(case) = case else { continue };
        let reads = FakeReads::default();
        let paths =
            session_dirty_file_set_for_checkout(&reads, &case.variables, &case.project_path).await;
        assert_eq!(
            (paths, reads.root_reads.into_inner().unwrap()),
            (Some(case.paths), case.root_reads),
            "{}",
            case.name
        );
        compared += 1;
    }
    assert_eq!(compared, 9);
}

#[tokio::test]
async fn is_foreign_landing_merge_matches_python() {
    let mut compared = 0;
    for case in cases() {
        let Case::Landing(case) = case else { continue };
        let reads = FakeReads {
            worktrees: case.worktrees,
            clones: case.clones,
            ..FakeReads::default()
        };
        let foreign =
            is_foreign_landing_merge(&reads, &case.command, &case.session_id, &case.project_id)
                .await;
        assert_eq!(
            (foreign, reads.lookups.into_inner().unwrap()),
            (case.foreign_landing, case.lookups),
            "{}",
            case.name
        );
        compared += 1;
    }
    assert_eq!(compared, 35);
}

#[tokio::test]
async fn session_dirty_file_set_for_checkout_returns_none_on_read_error() {
    let reads = FakeReads::default();
    let variables = Map::from_iter([
        ("session_dirty_files".into(), json!(["src/main.rs"])),
        (
            "session_dirty_file_checkouts".into(),
            json!({"/checkouts/main": ["src/main.rs"]}),
        ),
    ]);
    let paths =
        session_dirty_file_set_for_checkout(&reads, &variables, "/checkouts/unavailable").await;
    assert_eq!(
        (paths, reads.root_reads.into_inner().unwrap()),
        (None, vec![None]),
        "unavailable_checkout"
    );
}
