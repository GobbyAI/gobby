//! A reparse of an unchanged content version leaves that version's fact rows in place.

use std::collections::BTreeMap;
use std::path::PathBuf;

use super::super::file::{index_file, write_parsed_file_facts};
use super::super::selector_blob::HeadBlobs;
use super::super::sink::PostgresCodeFactSink;
use super::super::types::IndexTarget;
use super::serial_db::{
    SummaryPreservationCleanup, cleanup_summary_preservation_project,
    connect_summary_preservation_test_db, seed_primary_checkout, test_uuid_param, unique_test_uuid,
};
use crate::index::{api, hasher, parser};
use crate::node::ParsedFacts;

const SOURCE: &str = "import os
from pkg import util


class Base:
    def run(self):
        return helper()


class Child(Base):
    def run(self):
        helper()
        return os.getcwd()


def helper():
    return util.value()
";

/// Each child fact table with its stable row identity (the table's unique key, rendered as a
/// row so a NULL stays distinct from an empty string) and a label naming the row in a failure.
const CHILD_FACT_TABLES: [FactTable; 4] = [
    CALL_TABLE,
    FactTable {
        name: "code_imports",
        identity: "row(source_file, content_hash, target_module)::text",
        label: "target_module",
    },
    FactTable {
        name: "code_inheritance",
        identity: "row(file_path, content_hash, source_symbol_id, source_name, source_kind, \
                   source_external_module, target_symbol_id, target_name, target_kind, \
                   target_external_module, heritage_kind, line)::text",
        label: "source_name || '->' || target_name",
    },
    FactTable {
        name: "code_content_chunks",
        identity: "row(file_path, content_hash, chunk_index)::text",
        label: "chunk_index::text",
    },
];

const CALL_TABLE: FactTable = FactTable {
    name: "code_calls",
    identity: "row(file_path, content_hash, caller_symbol_id, callee_symbol_id, callee_name, \
               callee_target_kind, callee_external_module, line)::text",
    label: "callee_name || ':' || line",
};

const SYMBOL_TABLE: FactTable = FactTable {
    name: "code_symbols",
    identity: "id::text",
    label: "qualified_name",
};

#[derive(Clone, Copy)]
struct FactTable {
    name: &'static str,
    identity: &'static str,
    label: &'static str,
}

/// One stored fact row: its table and stable identity.
type FactKey = (&'static str, String);

/// A stored fact row's physical version (`xmin`) and its readable label.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RowVersion {
    xmin: String,
    label: String,
}

/// Every stored row of the snapshotted tables, keyed by stable fact identity, so a row deleted
/// and reinserted with equal values shows as the same key with a new `xmin`.
type Snapshot = BTreeMap<FactKey, RowVersion>;

/// A primary checkout holding `pkg/mod.py`, its cleanup guard and the file's path.
struct Checkout {
    conn: postgres::Client,
    project_id: String,
    root: tempfile::TempDir,
    path: PathBuf,
    _cleanup: SummaryPreservationCleanup,
}

impl Checkout {
    fn new(prefix: &str) -> Self {
        let (mut conn, database_url) = connect_summary_preservation_test_db();
        let root = tempfile::tempdir().expect("create project root");
        let project_id = unique_test_uuid(prefix);
        let path = root.path().join("pkg/mod.py");
        std::fs::create_dir_all(path.parent().expect("file parent"))
            .expect("create source directory");
        std::fs::write(&path, SOURCE).expect("write source file");
        cleanup_summary_preservation_project(&mut conn, &project_id).expect("pre-clean rows");
        let cleanup = SummaryPreservationCleanup {
            database_url,
            project_id: project_id.clone(),
        };
        seed_primary_checkout(&mut conn, &project_id, root.path()).expect("seed checkout");
        Self {
            conn,
            project_id,
            root,
            path,
            _cleanup: cleanup,
        }
    }

    /// Parses and writes the file, as a reparse of a version that is not adoptable does.
    fn index(&mut self) {
        let import_context = parser::build_import_resolution_context(
            self.root.path(),
            std::slice::from_ref(&self.path),
        );
        index_file(
            &mut self.conn,
            &self.path,
            IndexTarget {
                project_id: &self.project_id,
                root_path: self.root.path(),
                mode: api::IndexWriteMode::Primary,
                head_blobs: &HeadBlobs::default(),
                machine_id: &gobby_core::machine::read_local_machine_id().expect("read machine id"),
            },
            &Vec::<String>::new(),
            &import_context,
            None,
        )
        .expect("index source file")
        .expect("source is indexable");
    }

    fn parsed_facts(&self) -> ParsedFacts {
        let import_context = parser::build_import_resolution_context(
            self.root.path(),
            std::slice::from_ref(&self.path),
        );
        parser::parse_file_with_semantic(
            &self.path,
            &self.project_id,
            self.root.path(),
            &Vec::<String>::new(),
            &import_context,
            None,
        )
        .expect("parse source file")
        .expect("source is parseable")
        .parsed_facts(
            "pkg/mod.py",
            &self.project_id,
            &self.content_hash(),
            "python",
        )
    }

    fn content_hash(&self) -> String {
        hasher::content_hash(SOURCE.as_bytes())
    }

    /// Writes `facts` as the file's current version through the PostgreSQL sink.
    fn write_facts(&mut self, facts: &ParsedFacts) {
        let content_hash = self.content_hash();
        let machine_id = gobby_core::machine::read_local_machine_id().expect("read machine id");
        let mut tx = self.conn.transaction().expect("start parsed write");
        let mut sink = PostgresCodeFactSink::new(
            &mut tx,
            &self.project_id,
            self.root.path(),
            api::IndexWriteMode::Primary,
            &machine_id,
        )
        .expect("seed project row");
        write_parsed_file_facts(
            &mut sink,
            &self.project_id,
            "pkg/mod.py",
            "python",
            &content_hash,
            SOURCE.len(),
            facts,
        )
        .expect("write parsed facts");
        tx.commit().expect("commit parsed write");
    }

    /// One combined snapshot of the project's rows in `tables`.
    fn snapshot(&mut self, tables: &[FactTable]) -> Snapshot {
        let mut snapshot = Snapshot::new();
        for table in tables {
            let rows = self
                .conn
                .query(
                    &format!(
                        "SELECT {identity}, xmin::text, {label} FROM {name} WHERE project_id = $1",
                        identity = table.identity,
                        label = table.label,
                        name = table.name,
                    ),
                    &[&test_uuid_param(&self.project_id)],
                )
                .expect("read fact row versions");
            for row in rows {
                let key = (table.name, row.get::<_, String>(0));
                let version = RowVersion {
                    xmin: row.get(1),
                    label: row.get(2),
                };
                assert!(
                    snapshot.insert(key.clone(), version).is_none(),
                    "fact identity {key:?} is unique"
                );
            }
        }
        snapshot
    }
}

/// Asserts that `snapshot` holds at least one row of every table in `tables`.
fn assert_every_table_written(snapshot: &Snapshot, tables: &[FactTable]) {
    for table in tables {
        assert!(
            snapshot.keys().any(|(name, _)| *name == table.name),
            "the fixture writes {} rows",
            table.name
        );
    }
}

/// Labels of the rows whose identity is in `snapshot` but not in `other`.
fn labels_missing_from(snapshot: &Snapshot, other: &Snapshot) -> Vec<String> {
    snapshot
        .iter()
        .filter(|(key, _)| !other.contains_key(*key))
        .map(|(_, version)| version.label.clone())
        .collect()
}

#[test]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires a PostgreSQL test database URL"
)]
#[serial_test::serial(serial_db)]
fn unchanged_reparse_keeps_child_fact_rows() {
    let mut checkout = Checkout::new("gcode-reparse-children");
    checkout.index();
    let before = checkout.snapshot(&CHILD_FACT_TABLES);
    assert_every_table_written(&before, &CHILD_FACT_TABLES);

    checkout.index();

    assert_eq!(
        checkout.snapshot(&CHILD_FACT_TABLES),
        before,
        "an unchanged reparse leaves every child fact row in place with its row version"
    );
}

#[test]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires a PostgreSQL test database URL"
)]
#[serial_test::serial(serial_db)]
fn unchanged_reparse_keeps_symbol_rows() {
    let mut checkout = Checkout::new("gcode-reparse-symbols");
    checkout.index();
    let before = checkout.snapshot(&[SYMBOL_TABLE]);
    assert_every_table_written(&before, &[SYMBOL_TABLE]);

    checkout.index();

    assert_eq!(
        checkout.snapshot(&[SYMBOL_TABLE]),
        before,
        "an unchanged reparse leaves every code_symbols row in place with its row version"
    );
}

#[test]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires a PostgreSQL test database URL"
)]
#[serial_test::serial(serial_db)]
fn changed_calls_at_one_version_rewrite_only_those_rows() {
    let mut checkout = Checkout::new("gcode-reparse-calls");
    let facts = checkout.parsed_facts();
    assert!(facts.calls.len() >= 2, "the fixture parses several calls");
    checkout.write_facts(&facts);
    let before = checkout.snapshot(&[CALL_TABLE]);
    assert!(before.len() >= 2, "the fixture stores several calls");

    // The same version parsed differently, as after a parser change: the last call is gone
    // and one new call appears.
    let mut changed = facts.clone();
    let removed = changed.calls.pop().expect("a call to remove");
    let mut added = removed.clone();
    added.callee_name = "added_callee".to_string();
    added.line += 100;
    changed.calls.push(added.clone());
    checkout.write_facts(&changed);
    let after = checkout.snapshot(&[CALL_TABLE]);

    let label = |call: &crate::models::CallRelation| format!("{}:{}", call.callee_name, call.line);
    assert_eq!(
        labels_missing_from(&before, &after),
        vec![label(&removed)],
        "exactly the removed call is retired"
    );
    assert_eq!(
        labels_missing_from(&after, &before),
        vec![label(&added)],
        "exactly the added call is inserted"
    );
    let retained = before
        .iter()
        .filter(|(key, _)| after.contains_key(*key))
        .collect::<Vec<_>>();
    assert_eq!(
        retained.len(),
        before.len() - 1,
        "every other call is retained"
    );
    for (key, version) in retained {
        assert_eq!(
            after.get(key),
            Some(version),
            "the retained call {} keeps its row version",
            version.label
        );
    }
}
