//! Red 4a: the seven workspace guards and the dead-pane sweep against Python's two
//! spawn owner sets, under ruling S9 with amendments A1 to A4.
//!
//! The owner sets are probed before any row lock, then the rows are locked and
//! re-validated by state. A failed, foreign or stalled probe never reads as "Python
//! owns nothing": a guard answers busy with no row delta, and the sweep keeps every
//! unbound candidate while still removing dead bound panes.

use std::sync::Mutex;
use std::time::Duration;

use serde_json::{Value, json};
use uuid::Uuid;

use super::super::layout::Axis;
use super::super::model::Error;
use super::super::occupancy::{Scope, SpawnOwners, Uncertain, read_panes};
use super::super::ops;
use super::fixture::Fixture;
use super::{FIRST, HOME, LOCAL_MACHINE, PROJECT, SECOND, TAB};

const FIRST_TERMINAL: &str = "a3110000-0000-4000-8000-000000000016";
const SECOND_TERMINAL: &str = "a3110000-0000-4000-8000-000000000017";
const SPARE_TERMINAL: &str = "a3110000-0000-4000-8000-0000000000a0";
const SWEEP_TAB: &str = "a3110000-0000-4000-8000-0000000000a1";
const BINDING: &str = "a3110000-0000-4000-8000-0000000000a2";
const HELD: &str = "a3110000-0000-4000-8000-0000000000a3";
const ABANDONED: &str = "a3110000-0000-4000-8000-0000000000a4";
const INSERTED: &str = "a3110000-0000-4000-8000-0000000000a5";
const STRANGER: &str = "a3110000-0000-4000-8000-0000000000af";

/// Longest a probe may take before the caller's bound must have answered.
const OUTER_LIMIT: Duration = Duration::from_secs(10);

/// One call into an owner set, with the ids it asked about in sorted order.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Probe {
    Panes(Vec<Uuid>),
    Terminals(Vec<Uuid>),
}

/// The scripted answer of one owner set.
#[derive(Debug, Clone)]
pub(super) enum Reply {
    /// The owner holds these ids.
    Held(Vec<&'static str>),
    /// The owner could not answer.
    Uncertain,
    /// The owner named an id it was not asked about.
    Stranger,
    /// The owner never answers.
    Stall,
}

/// A test-support stand-in for Python's two spawn owner sets.
pub(super) struct Owners<'a> {
    fixture: &'a Fixture,
    panes: Reply,
    terminals: Reply,
    during: Mutex<Option<String>>,
    calls: Mutex<Vec<Probe>>,
}

impl<'a> Owners<'a> {
    fn new(fixture: &'a Fixture, panes: Reply, terminals: Reply) -> Self {
        Self {
            fixture,
            panes,
            terminals,
            during: Mutex::new(None),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn idle(fixture: &'a Fixture) -> Self {
        Self::new(fixture, Reply::Held(vec![]), Reply::Held(vec![]))
    }

    /// Commits `sql` on its own connection inside the first probe, as a concurrent writer.
    fn during(self, sql: impl Into<String>) -> Self {
        *self.during.lock().unwrap() = Some(sql.into());
        self
    }

    fn calls(&self) -> Vec<Probe> {
        let mut calls = self.sequence();
        calls.sort();
        calls
    }

    /// The probes in the order the guard made them.
    fn sequence(&self) -> Vec<Probe> {
        self.calls.lock().unwrap().clone()
    }

    async fn answer(&self, probe: Probe, reply: Reply) -> Result<Vec<Uuid>, Uncertain> {
        self.calls.lock().unwrap().push(probe);
        let during = self.during.lock().unwrap().take();
        if let Some(sql) = during {
            self.fixture.seed(&sql).await.expect("concurrent write");
        }
        match reply {
            Reply::Held(ids) => Ok(ids.iter().map(|id| uuid(id)).collect()),
            Reply::Uncertain => Err(Uncertain),
            Reply::Stranger => Ok(vec![uuid(STRANGER)]),
            Reply::Stall => std::future::pending().await,
        }
    }
}

impl SpawnOwners for Owners<'_> {
    async fn workspace_spawns_in_flight(&self, pane_ids: &[Uuid]) -> Result<Vec<Uuid>, Uncertain> {
        let reply = self.panes.clone();
        self.answer(Probe::Panes(sorted(pane_ids)), reply).await
    }

    async fn terminal_spawns_in_doubt(
        &self,
        terminal_ids: &[Uuid],
    ) -> Result<Vec<Uuid>, Uncertain> {
        let reply = self.terminals.clone();
        self.answer(Probe::Terminals(sorted(terminal_ids)), reply)
            .await
    }
}

fn uuid(id: &str) -> Uuid {
    id.parse().unwrap()
}

fn sorted(ids: &[Uuid]) -> Vec<Uuid> {
    let mut ids = ids.to_vec();
    ids.sort();
    ids
}

fn uuids(ids: &[&str]) -> Vec<Uuid> {
    sorted(&ids.iter().map(|id| uuid(id)).collect::<Vec<_>>())
}

fn answered<T: serde::Serialize>(
    result: Result<T, Error>,
) -> Result<Value, (&'static str, String)> {
    result
        .map(|value| json!(value))
        .map_err(|error| (error.code(), error.to_string()))
}

async fn guarded(
    fixture: &Fixture,
    owners: &Owners<'_>,
    op: &str,
    args: Value,
) -> Result<Value, (&'static str, String)> {
    let pool = &fixture.pool;
    let id = |key: &str| uuid(args[key].as_str().unwrap());
    match op {
        "close_workspace" => {
            let workspace = id("workspace");
            let expected = read_panes(pool, Scope::Workspace(workspace)).await.unwrap();
            answered(ops::close_workspace(pool, owners, workspace, &expected).await)
        }
        "move_tab" => answered(
            ops::move_tab(
                pool,
                owners,
                id("tab"),
                id("workspace"),
                args["position"].as_i64().unwrap(),
            )
            .await,
        ),
        "close_tab" => {
            let tab = id("tab");
            let expected = read_panes(pool, Scope::Tab(tab)).await.unwrap();
            answered(ops::close_tab(pool, owners, tab, &expected).await)
        }
        "remove_pane" => {
            let pane = id("pane");
            let expected = read_panes(pool, Scope::Panes(&[pane])).await.unwrap();
            answered(ops::remove_pane(pool, owners, pane, &expected).await)
        }
        "swap" => answered(ops::swap(pool, owners, id("first"), id("second")).await),
        "move_pane" => {
            let axis = Axis::try_from(args["axis"].as_str().unwrap()).unwrap();
            answered(
                ops::move_pane(
                    pool,
                    owners,
                    id("pane"),
                    id("tab"),
                    Some(id("beside")),
                    axis,
                )
                .await,
            )
        }
        // The case passes only the tab; any viewport that fits two panes reaches the guard.
        "rebalance" => {
            answered(ops::rebalance(pool, owners, id("tab"), 80, Some(24), "balanced").await)
        }
        _ => panic!("Unknown guarded workspace operation: {op}"),
    }
}

async fn sweep(
    fixture: &Fixture,
    owners: &Owners<'_>,
    workspace: &str,
) -> Result<Value, (&'static str, String)> {
    answered(ops::sweep_dead_panes(&fixture.pool, owners, uuid(workspace)).await)
}

/// One guarded mutation: its arguments, the panes it touches and their terminals.
struct Guarded {
    op: &'static str,
    args: Value,
    panes: &'static [&'static str],
    terminals: &'static [&'static str],
    tab_scoped: bool,
}

const BOTH_PANES: &[&str] = &[FIRST, SECOND];
const BOTH_TERMINALS: &[&str] = &[FIRST_TERMINAL, SECOND_TERMINAL];

/// Every WorkspaceOps mutation Python runs with `refuse_in_flight=True`, plus rebalance.
fn guarded_ops() -> Vec<Guarded> {
    let tab_scoped = |op, args| Guarded {
        op,
        args,
        panes: BOTH_PANES,
        terminals: BOTH_TERMINALS,
        tab_scoped: true,
    };
    vec![
        tab_scoped("close_workspace", json!({"workspace": HOME})),
        tab_scoped(
            "move_tab",
            json!({"tab": TAB, "workspace": HOME, "position": 0}),
        ),
        tab_scoped("close_tab", json!({"tab": TAB})),
        tab_scoped("rebalance", json!({"tab": TAB})),
        Guarded {
            op: "remove_pane",
            args: json!({"pane": SECOND}),
            panes: &[SECOND],
            terminals: &[SECOND_TERMINAL],
            tab_scoped: false,
        },
        Guarded {
            op: "swap",
            args: json!({"first": FIRST, "second": SECOND}),
            panes: BOTH_PANES,
            terminals: BOTH_TERMINALS,
            tab_scoped: false,
        },
        Guarded {
            op: "move_pane",
            args: json!({"pane": FIRST, "tab": TAB, "beside": SECOND, "axis": "horizontal"}),
            panes: &[FIRST],
            terminals: &[FIRST_TERMINAL],
            tab_scoped: false,
        },
    ]
}

async fn bounded<T>(label: &str, call: impl Future<Output = T>) -> T {
    tokio::time::timeout(OUTER_LIMIT, call)
        .await
        .unwrap_or_else(|_| panic!("{label}: the probe bound never answered"))
}

#[tokio::test]
async fn guards_probe_both_owner_sets_once_before_mutating() -> anyhow::Result<()> {
    for guarded_op in guarded_ops() {
        let fixture = Fixture::new().await?;
        let owners = Owners::idle(&fixture);
        let result = bounded(
            guarded_op.op,
            guarded(&fixture, &owners, guarded_op.op, guarded_op.args.clone()),
        )
        .await;
        assert!(result.is_ok(), "{}: {result:?}", guarded_op.op);
        assert_eq!(
            owners.calls(),
            vec![
                Probe::Panes(uuids(guarded_op.panes)),
                Probe::Terminals(uuids(guarded_op.terminals)),
            ],
            "{}",
            guarded_op.op,
        );
    }
    Ok(())
}

#[tokio::test]
async fn guard_checks_both_owners_once_and_refuses_without_delta() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let before = fixture.snapshot().await?;
    for guarded_op in guarded_ops() {
        let (pane, terminal) = (guarded_op.panes[0], guarded_op.terminals[0]);
        let in_flight = format!("Pane {pane} has a spawn in flight; retry");
        let cases = [
            (
                "pane in flight",
                Reply::Held(vec![pane]),
                Reply::Held(vec![]),
                Some(&in_flight),
            ),
            (
                "terminal in doubt",
                Reply::Held(vec![]),
                Reply::Held(vec![terminal]),
                Some(&in_flight),
            ),
            (
                "panes uncertain",
                Reply::Uncertain,
                Reply::Held(vec![]),
                None,
            ),
            (
                "terminals uncertain",
                Reply::Held(vec![]),
                Reply::Uncertain,
                None,
            ),
            ("panes stranger", Reply::Stranger, Reply::Held(vec![]), None),
            (
                "terminals stranger",
                Reply::Held(vec![]),
                Reply::Stranger,
                None,
            ),
            ("panes stall", Reply::Stall, Reply::Held(vec![]), None),
            ("terminals stall", Reply::Held(vec![]), Reply::Stall, None),
        ];
        for (case, panes, terminals, reason) in cases {
            let label = format!("{} with {case}", guarded_op.op);
            let panes_clear = matches!(&panes, Reply::Held(ids) if ids.is_empty());
            let owners = Owners::new(&fixture, panes, terminals);
            let result = bounded(
                &label,
                guarded(&fixture, &owners, guarded_op.op, guarded_op.args.clone()),
            )
            .await;
            let (code, text) = result.expect_err(&label);
            assert_eq!(code, "busy", "{label}: {text}");
            if let Some(reason) = reason {
                assert_eq!(&text, reason, "{label}");
            }
            assert!(!text.contains(STRANGER), "{label}: {text}");
            let calls = owners.calls();
            let panes = calls
                .iter()
                .filter(|call| matches!(call, Probe::Panes(_)))
                .count();
            assert!(panes <= 1 && calls.len() - panes <= 1, "{label}: {calls:?}");
            if panes_clear {
                // The refusal follows the pane set's clear answer, then the terminal set's.
                assert_eq!(
                    owners.sequence(),
                    vec![
                        Probe::Panes(uuids(guarded_op.panes)),
                        Probe::Terminals(uuids(guarded_op.terminals)),
                    ],
                    "{label}",
                );
            }
            assert_eq!(fixture.snapshot().await?, before, "{label}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn guard_revalidates_rows_changed_during_the_probe() -> anyhow::Result<()> {
    for guarded_op in guarded_ops() {
        let pane = guarded_op.panes[0];
        let mut changes = vec![
            ("unbind", format!("UPDATE workspace_panes SET terminal_id = NULL WHERE id = '{pane}';")),
            (
                "rebind",
                format!(
                    "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                                            project_id)
                     VALUES ('{SPARE_TERMINAL}', 'native', 'gobby', 'pending', 'synthetic-rebind',
                             '{LOCAL_MACHINE}', '{PROJECT}');
                     UPDATE workspace_panes SET terminal_id = '{SPARE_TERMINAL}' WHERE id = '{pane}';"
                ),
            ),
            ("delete", format!("DELETE FROM workspace_panes WHERE id = '{pane}';")),
        ];
        if guarded_op.tab_scoped {
            changes.push((
                "insert",
                format!(
                    "INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal)
                     VALUES ('{INSERTED}', '{TAB}', 3, NULL, false);"
                ),
            ));
        }
        for (change, sql) in changes {
            let label = format!("{} with a concurrent {change}", guarded_op.op);
            let fixture = Fixture::new().await?;
            let owners = Owners::idle(&fixture).during(sql.clone());
            let result = bounded(
                &label,
                guarded(&fixture, &owners, guarded_op.op, guarded_op.args.clone()),
            )
            .await;
            let (code, text) = result.expect_err(&label);
            assert_eq!(code, "busy", "{label}: {text}");

            // The two fixtures are created at different times, so their timestamps cannot be
            // compared. Every seed and concurrent change leaves updated_at equal to created_at, so
            // a row where they differ was written by the refused op.
            let actual = fixture.snapshot().await?;
            for table in TABLES {
                for row in actual[table].as_array().unwrap() {
                    assert_eq!(
                        row["updated_at"], row["created_at"],
                        "{label}: {table} {row}"
                    );
                }
            }
            let expected = Fixture::new().await?;
            expected.seed(&sql).await?;
            assert_eq!(
                without_timestamps(actual),
                without_timestamps(expected.snapshot().await?),
                "{label}"
            );
        }
    }
    Ok(())
}

const TABLES: [&str; 3] = ["workspaces", "tabs", "panes"];

fn without_timestamps(mut snapshot: Value) -> Value {
    for table in TABLES {
        for row in snapshot[table].as_array_mut().unwrap() {
            let row = row.as_object_mut().unwrap();
            row.remove("created_at");
            row.remove("updated_at");
        }
    }
    snapshot
}

/// A second tab of three unbound panes, with `FIRST`'s terminal exited.
fn sweep_seed() -> String {
    format!(
        "INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout)
         VALUES ('{SWEEP_TAB}', '{HOME}', 2, 'Sweep tab', '{PROJECT}', 1,
                 '{{\"kind\":\"split\",\"axis\":\"vertical\",\"ratio\":0.5,\"children\":[
                     {{\"kind\":\"pane\",\"pane_id\":\"{BINDING}\"}},
                     {{\"kind\":\"split\",\"axis\":\"horizontal\",\"ratio\":0.5,\"children\":[
                         {{\"kind\":\"pane\",\"pane_id\":\"{HELD}\"}},
                         {{\"kind\":\"pane\",\"pane_id\":\"{ABANDONED}\"}}]}}]}}'::jsonb);
         INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal) VALUES
             ('{BINDING}', '{SWEEP_TAB}', 1, NULL, false),
             ('{HELD}', '{SWEEP_TAB}', 2, NULL, false),
             ('{ABANDONED}', '{SWEEP_TAB}', 3, NULL, false);
         UPDATE terminals SET state = 'exited' WHERE id = '{FIRST_TERMINAL}';"
    )
}

/// A spawn binds `BINDING` to a live terminal while the sweep waits on its probe.
fn concurrent_bind() -> String {
    format!(
        "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, project_id)
         VALUES ('{SPARE_TERMINAL}', 'native', 'gobby', 'pending', 'synthetic-bind',
                 '{LOCAL_MACHINE}', '{PROJECT}');
         UPDATE workspace_panes SET terminal_id = '{SPARE_TERMINAL}' WHERE id = '{BINDING}';"
    )
}

fn pane_ids(snapshot: &Value) -> Vec<String> {
    snapshot["panes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pane| pane["id"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn sweep_makes_no_probe_without_unbound_candidates() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    fixture
        .seed(&format!(
            "UPDATE terminals SET state = 'exited' WHERE id = '{FIRST_TERMINAL}';"
        ))
        .await?;
    let owners = Owners::new(&fixture, Reply::Uncertain, Reply::Uncertain);
    let result = bounded("sweep", sweep(&fixture, &owners, HOME)).await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(owners.calls(), vec![]);
    assert_eq!(
        pane_ids(&fixture.snapshot().await?),
        vec![SECOND.to_owned()]
    );
    Ok(())
}

#[tokio::test]
async fn sweep_queries_null_candidates_once_and_rechecks_bound_liveness() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    fixture.seed(&sweep_seed()).await?;
    let owners =
        Owners::new(&fixture, Reply::Held(vec![HELD]), Reply::Uncertain).during(concurrent_bind());
    let result = bounded("sweep", sweep(&fixture, &owners, HOME)).await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(
        owners.calls(),
        vec![Probe::Panes(uuids(&[BINDING, HELD, ABANDONED]))]
    );
    let after = fixture.snapshot().await?;
    let mut survivors = vec![SECOND.to_owned(), BINDING.to_owned(), HELD.to_owned()];
    survivors.sort();
    assert_eq!(pane_ids(&after), survivors);
    let sweep_tab = after["tabs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tab| tab["id"] == SWEEP_TAB)
        .expect("sweep tab survives");
    assert_eq!(
        sweep_tab["layout"],
        json!({"kind":"split", "axis":"vertical", "ratio":0.5, "children":[
            {"kind":"pane","pane_id":BINDING}, {"kind":"pane","pane_id":HELD}]}),
    );
    Ok(())
}

#[tokio::test]
async fn sweep_keeps_null_candidates_on_timeout_or_bad_reply() -> anyhow::Result<()> {
    for (case, reply) in [
        ("uncertain", Reply::Uncertain),
        ("stranger", Reply::Stranger),
        ("stall", Reply::Stall),
    ] {
        let fixture = Fixture::new().await?;
        fixture.seed(&sweep_seed()).await?;
        let owners = Owners::new(&fixture, reply, Reply::Uncertain);
        let result = bounded(case, sweep(&fixture, &owners, HOME)).await;
        assert!(result.is_ok(), "{case}: {result:?}");
        assert_eq!(
            owners.calls(),
            vec![Probe::Panes(uuids(&[BINDING, HELD, ABANDONED]))],
            "{case}",
        );
        let mut survivors = vec![
            SECOND.to_owned(),
            BINDING.to_owned(),
            HELD.to_owned(),
            ABANDONED.to_owned(),
        ];
        survivors.sort();
        assert_eq!(pane_ids(&fixture.snapshot().await?), survivors, "{case}");
    }
    Ok(())
}
