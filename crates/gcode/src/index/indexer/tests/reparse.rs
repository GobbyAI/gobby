//! A reparse of an unchanged content version leaves that version's fact rows in place.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use super::super::file::{index_file, write_parsed_file_facts};
use super::super::selector_blob::HeadBlobs;
use super::super::sink::PostgresCodeFactSink;
use super::super::types::IndexTarget;
use super::serial_db::{
    SummaryPreservationCleanup, cleanup_summary_preservation_project,
    connect_summary_preservation_test_db, seed_primary_checkout, test_uuid_param, unique_test_uuid,
};
use crate::db;
use crate::index::{api, hasher, parser};
use crate::models::CallRelation;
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
    database_url: String,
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
            database_url: database_url.clone(),
            project_id: project_id.clone(),
        };
        seed_primary_checkout(&mut conn, &project_id, root.path()).expect("seed checkout");
        Self {
            conn,
            database_url,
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
                lease: None,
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
        write_version(&mut self.conn, &self.project_id, self.root.path(), facts)
            .expect("write parsed facts");
    }

    /// A new connection to the test database, for a concurrent writer.
    fn connect(&self) -> postgres::Client {
        db::connect_readwrite(&self.database_url).expect("connect concurrent writer")
    }

    /// The stored calls of the version, each as `callee_name:line:target_kind`.
    fn stored_calls(&mut self) -> BTreeSet<String> {
        self.conn
            .query(
                "SELECT callee_name || ':' || line || ':' || callee_target_kind
                 FROM code_calls WHERE project_id = $1",
                &[&test_uuid_param(&self.project_id)],
            )
            .expect("read stored calls")
            .into_iter()
            .map(|row| row.get(0))
            .collect()
    }

    /// The version's `(graph_synced, vectors_synced)` flags.
    fn sync_flags(&mut self) -> (bool, bool) {
        let row = self
            .conn
            .query_one(
                "SELECT graph_synced, vectors_synced FROM code_indexed_files WHERE project_id = $1",
                &[&test_uuid_param(&self.project_id)],
            )
            .expect("read version sync flags");
        (row.get(0), row.get(1))
    }

    /// Marks the version's projections synced, as a finished projection pass does.
    fn mark_synced(conn: &mut impl postgres::GenericClient, project_id: &str) {
        conn.execute(
            "UPDATE code_indexed_files SET graph_synced = true, vectors_synced = true
             WHERE project_id = $1",
            &[&test_uuid_param(project_id)],
        )
        .expect("mark version synced");
    }
}

/// Writes `facts` as the file's current version through the PostgreSQL sink in one
/// transaction, as `index_file` does after its parse.
fn write_version(
    conn: &mut postgres::Client,
    project_id: &str,
    root: &Path,
    facts: &ParsedFacts,
) -> anyhow::Result<()> {
    let content_hash = hasher::content_hash(SOURCE.as_bytes());
    let machine_id = gobby_core::machine::read_local_machine_id()
        .map_err(|error| anyhow::anyhow!("read machine id: {error}"))?;
    let mut tx = conn.transaction()?;
    let mut sink = PostgresCodeFactSink::new(
        &mut tx,
        project_id,
        root,
        api::IndexWriteMode::Primary,
        &machine_id,
    )?;
    write_parsed_file_facts(
        &mut sink,
        project_id,
        "pkg/mod.py",
        "python",
        &content_hash,
        SOURCE.len(),
        facts,
    )?;
    tx.commit()?;
    Ok(())
}

/// Each proposed call as `callee_name:line:target_kind`, as `Checkout::stored_calls` renders it.
fn proposed_calls(facts: &ParsedFacts) -> BTreeSet<String> {
    facts
        .calls
        .iter()
        .map(|call| {
            format!(
                "{}:{}:{}",
                call.callee_name,
                call.line,
                call.callee_target_kind.as_str()
            )
        })
        .collect()
}

/// `facts` without its last call.
fn without_last_call(facts: &ParsedFacts) -> ParsedFacts {
    let mut changed = facts.clone();
    changed.calls.pop().expect("a call to remove");
    changed
}

/// Waits until the backend `pid` is blocked on a lock. The deadline only bounds a failure.
fn wait_for_lock_wait(conn: &mut postgres::Client, pid: i32) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let waiting: bool = conn
            .query_one(
                "SELECT EXISTS (
                     SELECT 1 FROM pg_stat_activity WHERE pid = $1 AND wait_event_type = 'Lock'
                 )",
                &[&pid],
            )
            .expect("observe concurrent writer")
            .get(0);
        if waiting {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("the concurrent writer never waited on the version row lock");
}

impl Checkout {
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

#[test]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires a PostgreSQL test database URL"
)]
#[serial_test::serial(serial_db)]
fn unchanged_reparse_keeps_projection_flags_and_changed_calls_dirty_graph() {
    let mut checkout = Checkout::new("gcode-reparse-flags");
    let facts = checkout.parsed_facts();
    checkout.write_facts(&facts);
    Checkout::mark_synced(&mut checkout.conn, &checkout.project_id);

    checkout.write_facts(&facts);
    assert_eq!(
        checkout.sync_flags(),
        (true, true),
        "an unchanged reparse keeps both projections synced"
    );

    checkout.write_facts(&without_last_call(&facts));
    assert_eq!(
        checkout.sync_flags(),
        (false, true),
        "a changed call dirties the graph projection only"
    );
}

#[test]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires a PostgreSQL test database URL"
)]
#[serial_test::serial(serial_db)]
fn stale_local_import_promotion_does_not_resurrect_retired_call() {
    let mut checkout = Checkout::new("gcode-stale-promotion");
    let facts = checkout.parsed_facts();
    let template = facts
        .calls
        .first()
        .expect("the fixture parses a call")
        .clone();
    let pending = |name: &str, line: usize| {
        let mut call = CallRelation::new(
            template.caller_symbol_id.clone(),
            name.to_string(),
            template.file_path.clone(),
            line,
        )
        .with_local_import_target(name.to_string(), vec!["pkg/other.py".to_string()]);
        call.content_hash = checkout.content_hash();
        call
    };
    let retired = pending("retired_import", 201);
    let kept = pending("kept_import", 202);
    let mut with_pending = facts.clone();
    with_pending.calls.extend([retired.clone(), kept.clone()]);
    checkout.write_facts(&with_pending);
    let mut reparsed = facts.clone();
    reparsed.calls.push(kept.clone());
    // A reparse retires one pending call after a promotion pass has read both.
    checkout.write_facts(&reparsed);

    let target = facts
        .symbols
        .first()
        .expect("the fixture parses a symbol")
        .id
        .clone();
    let resolve = |call: &CallRelation| {
        CallRelation::new(
            call.caller_symbol_id.clone(),
            call.callee_name.clone(),
            call.file_path.clone(),
            call.line,
        )
        .with_symbol_target(target.clone())
    };
    let mut tx = checkout.conn.transaction().expect("start promotion");
    api::promote_local_import_calls(
        &mut tx,
        &checkout.project_id,
        &[retired.clone(), kept.clone()],
        &[resolve(&retired), resolve(&kept)],
    )
    .expect("promote pending calls");
    tx.commit().expect("commit promotion");

    let mut expected = proposed_calls(&facts);
    expected.insert("kept_import:202:symbol".to_string());
    assert_eq!(
        checkout.stored_calls(),
        expected,
        "the retired pending call stays retired and the kept one is promoted"
    );
}

#[test]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires a PostgreSQL test database URL"
)]
#[serial_test::serial(serial_db)]
fn stale_before_snapshot_keeps_projection_dirty() {
    let mut checkout = Checkout::new("gcode-reparse-moved-read");
    let facts = checkout.parsed_facts();
    let changed = without_last_call(&facts);
    let content_hash = checkout.content_hash();
    checkout.write_facts(&facts);

    // Writer B holds the version row lock, the lock a promotion takes, rewrites the calls
    // and leaves the projection synced to its rows, as if projected before writer A reads.
    let mut holder = checkout.connect();
    let mut tx = holder.transaction().expect("start writer B");
    tx.execute(
        "SELECT 1 FROM code_indexed_files
         WHERE project_id = $1 AND file_path = 'pkg/mod.py' AND content_hash = $2
         FOR NO KEY UPDATE",
        &[&test_uuid_param(&checkout.project_id), &content_hash],
    )
    .expect("lock the version row");
    api::upsert_calls(
        &mut tx,
        &checkout.project_id,
        "pkg/mod.py",
        &content_hash,
        &changed.calls,
    )
    .expect("writer B rewrites the calls");
    Checkout::mark_synced(&mut tx, &checkout.project_id);

    // Writer A reparses the original facts and must wait for B's version row lock.
    let mut writer = checkout.connect();
    let project_id = checkout.project_id.clone();
    let root = checkout.root.path().to_path_buf();
    let (pid_tx, pid_rx) = mpsc::channel();
    let writer_a = thread::spawn(move || {
        let pid: i32 = writer
            .query_one("SELECT pg_backend_pid()", &[])
            .expect("read writer A backend")
            .get(0);
        pid_tx.send(pid).expect("send writer A backend");
        write_version(&mut writer, &project_id, &root, &facts).map(|()| facts)
    });
    let pid = pid_rx.recv().expect("receive writer A backend");
    wait_for_lock_wait(&mut checkout.conn, pid);
    let committed_b = tx.commit();
    let written_a = writer_a.join().expect("writer A thread");

    assert!(committed_b.is_ok(), "writer B commits: {committed_b:?}");
    let facts = written_a.expect("writer A writes after B commits");
    assert_eq!(
        checkout.stored_calls(),
        proposed_calls(&facts),
        "writer A's proposal is the stored version"
    );
    assert_eq!(
        checkout.sync_flags(),
        (false, true),
        "writer A compares against B's committed calls, so the graph stays dirty"
    );
}

#[test]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires a PostgreSQL test database URL"
)]
#[serial_test::serial(serial_db)]
fn concurrent_same_version_writes_leave_one_complete_proposal() {
    let mut checkout = Checkout::new("gcode-reparse-concurrent");
    let facts = checkout.parsed_facts();
    checkout.write_facts(&facts);
    let proposals = [facts.clone(), without_last_call(&facts)];
    let barrier = Arc::new(Barrier::new(proposals.len()));
    let writers = proposals
        .iter()
        .cloned()
        .map(|proposal| {
            let mut conn = checkout.connect();
            let project_id = checkout.project_id.clone();
            let root = checkout.root.path().to_path_buf();
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                write_version(&mut conn, &project_id, &root, &proposal)
            })
        })
        .collect::<Vec<_>>();
    let results = writers
        .into_iter()
        .map(|writer| writer.join().expect("writer thread"))
        .collect::<Vec<_>>();

    for result in &results {
        assert!(result.is_ok(), "each writer commits: {result:?}");
    }
    let stored = checkout.stored_calls();
    assert!(
        proposals
            .iter()
            .any(|proposal| proposed_calls(proposal) == stored),
        "the stored calls are exactly one proposal: {stored:?}"
    );
}
