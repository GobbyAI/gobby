//! In-memory owner ports for the team reds.
//!
//! One store backs every port: `RecordedAdmission` serves team reads, admission records and
//! checkout effects, and `ScopedSpawn` names it where it serves the spawn scope. Answers are
//! scripted in `State`; the trace records reads, the landing lock, record writes and checkout
//! effects in call order. Admit rows hold their output as stored text, so a record write is
//! visible to the next call exactly as the hub would return it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::ready;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use super::Change;
use crate::team::admission::{AdmissionRecords, LandingLockGuard, StepProvenance};
use crate::team::records::{
    DefinitionRead, ExecutionFacts, RunFacts, ScopeTeam, ScopedTask, SessionFacts, StepRow,
    TaskFacts, TeamBinding, TeamReads,
};
use crate::team::scope::SpawnScope;
use crate::team::tree::{
    CheckoutTarget, CreatedTree, RepairFailure, TeamTreeEffects, TreeCreate, TreeEffectFailure,
    TreeFacts,
};
use crate::team::{BoxFut, TeamError, TeamReadFailure};

/// Internal text a failing owner returns; no refusal may carry it.
pub(super) const SENTINEL: &str = "SENTINEL-INTERNAL-7f3a";
pub(super) const P1: &str = "p1";
pub(super) const P2: &str = "p2";
/// The admitting execution.
pub(super) const E1: &str = "11111111-1111-4111-8111-111111111111";
/// A replacement execution that joins a recorded team.
pub(super) const E2: &str = "22222222-2222-4222-8222-222222222222";
/// An earlier team admitted on a leaf's tree.
pub(super) const E5: &str = "55555555-5555-4555-8555-555555555555";
/// An admitted leaf pod under the epic team.
pub(super) const E7: &str = "77777777-7777-4777-8777-777777777777";
/// An execution that admitted nothing.
pub(super) const E8: &str = "88888888-8888-4888-8888-888888888888";
/// The epic team.
pub(super) const E9: &str = "99999999-9999-4999-8999-999999999999";
pub(super) const ADMIT_ROW: &str = "step-admit-1";
pub(super) const MAIN: &str = "/repo/main";
pub(super) const MAIN_BRANCH: &str = "0.9.0";

type Trace = Arc<Mutex<Vec<String>>>;

/// Every scripted answer the ports give.
pub(super) struct State {
    pub sessions: HashMap<String, SessionFacts>,
    pub executions: HashMap<String, ExecutionFacts>,
    /// Admit rows by row id; row id order is admission order.
    pub steps: BTreeMap<String, StepRow>,
    pub tasks: HashMap<String, TaskFacts>,
    pub task_refs: HashMap<String, String>,
    pub tree_refs: HashMap<String, String>,
    pub ancestors: HashMap<String, Vec<String>>,
    pub descendants: HashMap<String, Vec<ScopedTask>>,
    pub with_children: HashSet<String>,
    pub runs_by_session: HashMap<String, RunFacts>,
    pub managers: HashSet<String>,
    pub reviewer_refusals: HashMap<String, String>,
    pub seats_live: HashSet<String>,
    pub trees: BTreeMap<String, TreeFacts>,
    pub dirs: HashSet<String>,
    /// The branch Git reports at a path.
    pub checked_out: HashMap<String, String>,
    pub root: Result<String, TeamError>,
    pub resolved: HashMap<String, String>,
    pub target: Result<Option<CheckoutTarget>, TreeEffectFailure>,
    pub create: Result<CreatedTree, TreeEffectFailure>,
    /// The status refusal adoption gives once the tree's branch and base match.
    pub adoption: Option<String>,
    pub repair: Result<(), RepairFailure>,
    /// A task the landing lock's wait closes, as a concurrent close would.
    pub close_on_lock: Option<String>,
    /// A change the landing lock's wait applies, as a concurrent writer would.
    pub on_lock: Option<Change>,
    /// The next record write fails, as a crash before the write would.
    pub fail_next_record: bool,
}

impl State {
    /// A stored row as the tree reads give it: live only while its directory exists.
    fn read_tree(&self, tree: &TreeFacts) -> TreeFacts {
        TreeFacts {
            live: tree.live && self.dirs.contains(&tree.worktree_path),
            ..tree.clone()
        }
    }
}

pub(super) struct RecordedAdmission {
    state: Mutex<State>,
    trace: Trace,
}

pub(super) type ScopedSpawn = RecordedAdmission;

/// The trace entry a dropped landing lock guard writes.
struct Release(Trace);

impl Drop for Release {
    fn drop(&mut self) {
        push(&self.0, "lock:release".to_owned());
    }
}

fn push(trace: &Trace, entry: String) {
    trace
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(entry);
}

fn done<'a, T: Send + 'a>(value: T) -> BoxFut<'a, T> {
    Box::pin(ready(value))
}

fn output_of(row: &StepRow) -> Value {
    row.output_json
        .as_deref()
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

/// The row's team record when it is its own execution's team and no teardown has run.
fn own_team(row: &StepRow) -> Option<Value> {
    let output = output_of(row);
    let team = output.get("team").filter(|team| team.is_object())?.clone();
    let torn_down = output
        .pointer("/teardown/outcome")
        .is_some_and(|outcome| !outcome.is_null());
    let own = team.get("team_id").and_then(Value::as_str) == Some(row.execution_id.as_str());
    (own && !torn_down).then_some(team)
}

fn text<'v>(value: &'v Value, key: &str) -> Option<&'v str> {
    value.get(key).and_then(Value::as_str)
}

pub(super) fn session(
    id: &str,
    source: &str,
    external_id: &str,
    project: Option<&str>,
) -> SessionFacts {
    SessionFacts {
        id: id.to_owned(),
        source: source.to_owned(),
        external_id: external_id.to_owned(),
        project_id: project.map(str::to_owned),
        machine_id: Some("m1".to_owned()),
        parent_session_id: None,
        agent_run_id: None,
    }
}

pub(super) fn execution(id: &str, project: &str, definition: DefinitionRead) -> ExecutionFacts {
    ExecutionFacts {
        id: id.to_owned(),
        project_id: project.to_owned(),
        status: "running".to_owned(),
        definition,
    }
}

pub(super) fn task(id: &str, project: &str, seq: i64, title: &str, task_type: &str) -> TaskFacts {
    TaskFacts {
        id: id.to_owned(),
        project_id: project.to_owned(),
        seq_num: Some(seq),
        title: title.to_owned(),
        task_type: task_type.to_owned(),
        closed: false,
        actionable: true,
        blocked: false,
        escalated: false,
        claimed_by_session_id: None,
    }
}

/// A stored tree row. In `State.trees`, `live` holds the row's status alone; the tree reads add
/// the directory check, as `tree_is_live` does.
pub(super) fn tree(id: &str, task_id: &str, branch: &str, path: &str) -> TreeFacts {
    TreeFacts {
        id: id.to_owned(),
        project_id: P1.to_owned(),
        task_id: Some(task_id.to_owned()),
        branch_name: branch.to_owned(),
        base_branch: Some(MAIN_BRANCH.to_owned()),
        worktree_path: path.to_owned(),
        live: true,
    }
}

/// A binding as Python's `asdict` writes it, in field order.
pub(super) fn asdict(binding: &TeamBinding) -> Value {
    json!({
        "team_id": binding.team_id,
        "task_id": binding.task_id,
        "project_id": binding.project_id,
        "branch": binding.branch,
        "base_branch": binding.base_branch,
        "worktree_id": binding.worktree_id,
        "worktree_path": binding.worktree_path,
        "reviewers": binding.reviewers,
        "mode": binding.mode,
        "tab_title": binding.tab_title,
        "parent_team_id": binding.parent_team_id,
    })
}

/// A single team's binding on a worktree for the leaf task, admitted by `team_id`.
pub(super) fn leaf_binding(team_id: &str, tree_id: &str, branch: &str, path: &str) -> TeamBinding {
    TeamBinding {
        team_id: team_id.to_owned(),
        task_id: "t-leaf".to_owned(),
        project_id: P1.to_owned(),
        branch: branch.to_owned(),
        base_branch: MAIN_BRANCH.to_owned(),
        worktree_id: Some(tree_id.to_owned()),
        worktree_path: Some(path.to_owned()),
        reviewers: Vec::new(),
        mode: "single".to_owned(),
        tab_title: None,
        parent_team_id: None,
    }
}

/// The epic team E9's binding.
pub(super) fn epic_binding() -> TeamBinding {
    TeamBinding {
        team_id: E9.to_owned(),
        task_id: "t-epic".to_owned(),
        branch: "epic/100/main".to_owned(),
        mode: "epic".to_owned(),
        ..leaf_binding(E9, "wt-epic", "epic/100/main", "/trees/epic")
    }
}

/// The admitted leaf pod E7's binding under the epic team.
pub(super) fn pod_binding() -> TeamBinding {
    TeamBinding {
        base_branch: "epic/100/main".to_owned(),
        parent_team_id: Some(E9.to_owned()),
        ..leaf_binding(E7, "wt-pod", "epic/100/101", "/trees/pod")
    }
}

/// The provenance the dispatch of E1's admit step carries.
pub(super) fn provenance() -> Option<StepProvenance> {
    Some(StepProvenance {
        execution_id: E1.to_owned(),
        step_row_id: ADMIT_ROW.to_owned(),
    })
}

impl RecordedAdmission {
    /// E1 runs a team runbook for open leaf `t-leaf` in project p1; nothing is recorded yet.
    ///
    /// The caller session `s-caller` was launched by the manager session `s-manager`. The main
    /// checkout is attached at `/repo/main` on `0.9.0`, and a new tree comes back as `wt-new`.
    pub(super) fn base() -> Self {
        let mut caller = session("s-caller", "pipeline", &format!("pipeline-{E1}"), Some(P1));
        caller.parent_session_id = Some("s-manager".to_owned());
        let state = State {
            sessions: HashMap::from([("s-caller".to_owned(), caller)]),
            executions: HashMap::from([(
                E1.to_owned(),
                execution(
                    E1,
                    P1,
                    DefinitionRead::Parsed {
                        declares_admit_step: true,
                    },
                ),
            )]),
            steps: BTreeMap::from([(
                ADMIT_ROW.to_owned(),
                StepRow {
                    id: ADMIT_ROW.to_owned(),
                    execution_id: E1.to_owned(),
                    output_json: None,
                },
            )]),
            tasks: HashMap::from([(
                "t-leaf".to_owned(),
                task("t-leaf", P1, 101, "Leaf Work", "task"),
            )]),
            task_refs: HashMap::new(),
            tree_refs: HashMap::new(),
            ancestors: HashMap::new(),
            descendants: HashMap::new(),
            with_children: HashSet::new(),
            runs_by_session: HashMap::new(),
            managers: HashSet::new(),
            reviewer_refusals: HashMap::new(),
            seats_live: HashSet::new(),
            trees: BTreeMap::new(),
            dirs: HashSet::new(),
            checked_out: HashMap::new(),
            root: Ok(MAIN.to_owned()),
            resolved: HashMap::new(),
            target: Ok(Some(CheckoutTarget {
                path: MAIN.to_owned(),
                branch: MAIN_BRANCH.to_owned(),
            })),
            create: Ok(CreatedTree {
                worktree_id: Some("wt-new".to_owned()),
                branch: "task-101".to_owned(),
                path: "/trees/new".to_owned(),
            }),
            adoption: None,
            repair: Ok(()),
            close_on_lock: None,
            on_lock: None,
            fail_next_record: false,
        };
        Self {
            state: Mutex::new(state),
            trace: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// The base store with the epic team E9 live on `t-epic`, which holds `t-leaf` as an open
    /// leaf, and `s-manager` as E9's bound manager.
    pub(super) fn with_epic() -> Self {
        let fixture = Self::base();
        fixture.edit(|state| {
            let mut manager = session("s-manager", "agent", "ext-manager", Some(P1));
            manager.parent_session_id = Some("s-epic-runbook".to_owned());
            state.sessions.insert("s-manager".to_owned(), manager);
            state.sessions.insert(
                "s-epic-runbook".to_owned(),
                session(
                    "s-epic-runbook",
                    "pipeline",
                    &format!("pipeline-{E9}"),
                    Some(P1),
                ),
            );
            state.executions.insert(
                E9.to_owned(),
                execution(
                    E9,
                    P1,
                    DefinitionRead::Parsed {
                        declares_admit_step: true,
                    },
                ),
            );
            state.tasks.insert(
                "t-epic".to_owned(),
                task("t-epic", P1, 100, "Epic Work", "epic"),
            );
            state.descendants.insert(
                "t-epic".to_owned(),
                vec![ScopedTask {
                    id: "t-leaf".to_owned(),
                    parent_task_id: Some("t-epic".to_owned()),
                    task_type: "task".to_owned(),
                    claimed_by_session_id: None,
                }],
            );
            state
                .ancestors
                .insert("t-leaf".to_owned(), vec!["t-epic".to_owned()]);
            state.runs_by_session.insert(
                "s-manager".to_owned(),
                RunFacts {
                    id: "run-manager".to_owned(),
                    task_id: Some("t-epic".to_owned()),
                    parent_session_id: Some("s-epic-runbook".to_owned()),
                    resume_previous_run_id: None,
                },
            );
            state.managers.insert("s-manager".to_owned());
        });
        fixture.add_tree(tree("wt-epic", "t-epic", "epic/100/main", "/trees/epic"));
        fixture.add_step(
            "step-admit-9",
            E9,
            json!({ "team": asdict(&epic_binding()) }),
        );
        fixture
    }

    pub(super) fn edit(&self, change: impl FnOnce(&mut State)) {
        change(
            &mut self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
    }

    fn read<T>(&self, entry: String, answer: impl FnOnce(&mut State) -> T) -> T {
        push(&self.trace, entry);
        answer(
            &mut self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
    }

    /// A live tree whose directory exists and has its own branch checked out.
    pub(super) fn add_tree(&self, facts: TreeFacts) {
        self.edit(|state| {
            state.dirs.insert(facts.worktree_path.clone());
            state
                .checked_out
                .insert(facts.worktree_path.clone(), facts.branch_name.clone());
            state.trees.insert(facts.id.clone(), facts);
        });
    }

    /// An admit row holding `output` as its stored text.
    pub(super) fn add_step(&self, row_id: &str, execution_id: &str, output: Value) {
        self.edit(|state| {
            state.steps.insert(
                row_id.to_owned(),
                StepRow {
                    id: row_id.to_owned(),
                    execution_id: execution_id.to_owned(),
                    output_json: Some(output.to_string()),
                },
            );
        });
    }

    /// E1's admit row output, as a later read would see it.
    pub(super) fn set_own_record(&self, team: Value) {
        self.add_step(ADMIT_ROW, E1, json!({ "team": team }));
    }

    /// The team record an admit row holds now.
    pub(super) fn record(&self, row_id: &str) -> Option<Value> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state
            .steps
            .get(row_id)
            .and_then(|row| output_of(row).get("team").cloned())
    }

    pub(super) fn trace(&self) -> Vec<String> {
        self.trace
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Lock, record and checkout effect entries: everything but reads.
    pub(super) fn writes(&self) -> Vec<String> {
        self.trace()
            .into_iter()
            .filter(|entry| !entry.starts_with("read:"))
            .collect()
    }

    /// Read entries whose method is `method`.
    pub(super) fn reads(&self, method: &str) -> usize {
        let prefix = format!("read:{method} ");
        self.trace()
            .iter()
            .filter(|entry| entry.starts_with(&prefix))
            .count()
    }

    pub(super) fn clear_trace(&self) {
        self.trace
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }
}

impl TeamReads for RecordedAdmission {
    fn session<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxFut<'a, Result<Option<SessionFacts>, TeamReadFailure>> {
        done(Ok(self.read(format!("read:session {id}"), |s| {
            s.sessions.get(id).cloned()
        })))
    }

    fn execution<'a>(
        &'a self,
        project_id: Option<&'a str>,
        id: &'a str,
    ) -> BoxFut<'a, Result<Option<ExecutionFacts>, TeamReadFailure>> {
        let found = self.read(format!("read:execution {id}"), |s| {
            s.executions
                .get(id)
                .filter(|execution| {
                    project_id.is_none_or(|project| execution.project_id == project)
                })
                .cloned()
        });
        done(Ok(found))
    }

    fn admission_step<'a>(
        &'a self,
        execution_id: &'a str,
    ) -> BoxFut<'a, Result<Option<StepRow>, TeamReadFailure>> {
        let found = self.read(format!("read:admission_step {execution_id}"), |s| {
            s.steps
                .values()
                .find(|row| row.execution_id == execution_id)
                .cloned()
        });
        done(Ok(found))
    }

    fn task<'a>(&'a self, id: &'a str) -> BoxFut<'a, Result<Option<TaskFacts>, TeamReadFailure>> {
        done(Ok(self.read(format!("read:task {id}"), |s| {
            s.tasks.get(id).cloned()
        })))
    }

    fn resolve_task_ref<'a>(
        &'a self,
        reference: &'a str,
        _project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, TeamReadFailure>> {
        let found = self.read(format!("read:resolve_task_ref {reference}"), |s| {
            s.task_refs.get(reference).cloned().or_else(|| {
                s.tasks
                    .contains_key(reference)
                    .then(|| reference.to_owned())
            })
        });
        done(Ok(found))
    }

    fn resolve_tree_ref<'a>(
        &'a self,
        reference: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, TeamReadFailure>> {
        let found = self.read(format!("read:resolve_tree_ref {reference}"), |s| {
            s.tree_refs.get(reference).cloned().or_else(|| {
                s.trees
                    .contains_key(reference)
                    .then(|| reference.to_owned())
            })
        });
        done(Ok(found))
    }

    fn live_teams<'a>(
        &'a self,
        task_ids: &'a [String],
    ) -> BoxFut<'a, Result<Vec<ScopeTeam>, TeamReadFailure>> {
        let found = self.read(format!("read:live_teams {}", task_ids.join(",")), |s| {
            s.steps
                .values()
                .filter_map(own_team)
                .filter(|team| {
                    // `live_team_rows_sql` checks the row status only, with no directory check.
                    text(team, "worktree_id")
                        .and_then(|id| s.trees.get(id))
                        .is_some_and(|tree| tree.live)
                })
                .filter_map(|team| {
                    let task_id = text(&team, "task_id")?.to_owned();
                    task_ids.contains(&task_id).then(|| ScopeTeam {
                        team_id: text(&team, "team_id").unwrap_or_default().to_owned(),
                        task_id,
                        mode: text(&team, "mode")
                            .filter(|mode| !mode.is_empty())
                            .unwrap_or("single")
                            .to_owned(),
                    })
                })
                .collect()
        });
        done(Ok(found))
    }

    fn ancestor_ids<'a>(
        &'a self,
        task_id: &'a str,
    ) -> BoxFut<'a, Result<Vec<String>, TeamReadFailure>> {
        let found = self.read(format!("read:ancestor_ids {task_id}"), |s| {
            s.ancestors.get(task_id).cloned().unwrap_or_default()
        });
        done(Ok(found))
    }

    fn open_descendants<'a>(
        &'a self,
        task_id: &'a str,
    ) -> BoxFut<'a, Result<Vec<ScopedTask>, TeamReadFailure>> {
        let found = self.read(format!("read:open_descendants {task_id}"), |s| {
            s.descendants.get(task_id).cloned().unwrap_or_default()
        });
        done(Ok(found))
    }

    fn has_children<'a>(&'a self, task_id: &'a str) -> BoxFut<'a, Result<bool, TeamReadFailure>> {
        let found = self.read(format!("read:has_children {task_id}"), |s| {
            s.with_children.contains(task_id)
        });
        done(Ok(found))
    }

    fn agent_run<'a>(
        &'a self,
        run_id: &'a str,
    ) -> BoxFut<'a, Result<Option<RunFacts>, TeamReadFailure>> {
        let found = self.read(format!("read:agent_run {run_id}"), |s| {
            s.runs_by_session
                .values()
                .find(|run| run.id == run_id)
                .cloned()
        });
        done(Ok(found))
    }

    fn agent_run_by_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Result<Option<RunFacts>, TeamReadFailure>> {
        let found = self.read(format!("read:agent_run_by_session {session_id}"), |s| {
            s.runs_by_session.get(session_id).cloned()
        });
        done(Ok(found))
    }

    fn declares_team_manager<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Result<bool, TeamReadFailure>> {
        let found = self.read(format!("read:declares_team_manager {session_id}"), |s| {
            s.managers.contains(session_id)
        });
        done(Ok(found))
    }
}

impl AdmissionRecords for RecordedAdmission {
    fn acquire_landing_lock<'a>(
        &'a self,
        key: &'a str,
    ) -> BoxFut<'a, Result<LandingLockGuard, TeamReadFailure>> {
        push(&self.trace, format!("lock:acquire {key}"));
        self.edit(|state| {
            if let Some(task_id) = state.close_on_lock.take()
                && let Some(task) = state.tasks.get_mut(&task_id)
            {
                task.closed = true;
                task.actionable = false;
            }
            if let Some(change) = state.on_lock.take() {
                change(state);
            }
        });
        done(Ok(LandingLockGuard::new(Release(Arc::clone(&self.trace)))))
    }

    fn merge_admission_output<'a>(
        &'a self,
        step_row_id: &'a str,
        team: Value,
    ) -> BoxFut<'a, Result<(), TeamReadFailure>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if std::mem::take(&mut state.fail_next_record) {
            push(&self.trace, format!("record-failed:{step_row_id}"));
            return done(Err(TeamReadFailure));
        }
        let Some(row) = state.steps.get_mut(step_row_id) else {
            push(&self.trace, format!("record-missing:{step_row_id}"));
            return done(Err(TeamReadFailure));
        };
        let mut output = output_of(row);
        output["team"] = team;
        row.output_json = Some(output.to_string());
        push(&self.trace, format!("record:{step_row_id}"));
        done(Ok(()))
    }

    fn reviewer_refusal<'a>(
        &'a self,
        _project_id: &'a str,
        reviewer: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, TeamReadFailure>> {
        let found = self.read(format!("read:reviewer_refusal {reviewer}"), |s| {
            s.reviewer_refusals.get(reviewer).cloned()
        });
        done(Ok(found))
    }

    fn treeless_admissions<'a>(
        &'a self,
        task_id: &'a str,
    ) -> BoxFut<'a, Result<Vec<StepRow>, TeamReadFailure>> {
        let found = self.read(format!("read:treeless_admissions {task_id}"), |s| {
            s.steps
                .values()
                .filter(|row| {
                    own_team(row).is_some_and(|team| {
                        text(&team, "task_id") == Some(task_id)
                            && text(&team, "checkout_mode") == Some("none")
                    })
                })
                .cloned()
                .collect()
        });
        done(Ok(found))
    }

    fn prior_team_ids<'a>(
        &'a self,
        worktree_id: &'a str,
    ) -> BoxFut<'a, Result<Vec<String>, TeamReadFailure>> {
        let found = self.read(format!("read:prior_team_ids {worktree_id}"), |s| {
            s.steps
                .values()
                .filter(|row| {
                    let output = output_of(row);
                    output.pointer("/team/team_id").and_then(Value::as_str)
                        == Some(row.execution_id.as_str())
                        && output.pointer("/team/worktree_id").and_then(Value::as_str)
                            == Some(worktree_id)
                })
                .map(|row| row.execution_id.clone())
                .collect()
        });
        done(Ok(found))
    }

    fn team_seats_live<'a>(
        &'a self,
        binding: &'a TeamBinding,
    ) -> BoxFut<'a, Result<bool, TeamReadFailure>> {
        let found = self.read(format!("read:team_seats_live {}", binding.team_id), |s| {
            s.seats_live.contains(&binding.team_id)
        });
        done(Ok(found))
    }

    fn tree<'a>(&'a self, id: &'a str) -> BoxFut<'a, Result<Option<TreeFacts>, TeamReadFailure>> {
        done(Ok(self.read(format!("read:tree {id}"), |s| {
            s.trees.get(id).map(|tree| s.read_tree(tree))
        })))
    }

    fn tree_by_task<'a>(
        &'a self,
        task_id: &'a str,
    ) -> BoxFut<'a, Result<Option<TreeFacts>, TeamReadFailure>> {
        let found = self.read(format!("read:tree_by_task {task_id}"), |s| {
            s.trees
                .values()
                .find(|tree| tree.task_id.as_deref() == Some(task_id))
                .map(|tree| s.read_tree(tree))
        });
        done(Ok(found))
    }

    fn tree_by_branch<'a>(
        &'a self,
        project_id: &'a str,
        branch: &'a str,
    ) -> BoxFut<'a, Result<Option<TreeFacts>, TeamReadFailure>> {
        let found = self.read(format!("read:tree_by_branch {branch}"), |s| {
            s.trees
                .values()
                .find(|tree| tree.project_id == project_id && tree.branch_name == branch)
                .map(|tree| s.read_tree(tree))
        });
        done(Ok(found))
    }
}

impl SpawnScope for RecordedAdmission {
    fn main_checkout_root<'a>(
        &'a self,
        project_id: &'a str,
        machine_id: Option<&'a str>,
    ) -> BoxFut<'a, Result<String, TeamError>> {
        let entry = format!(
            "read:main_checkout_root {project_id} {}",
            machine_id.unwrap_or("-")
        );
        done(self.read(entry, |s| s.root.clone()))
    }

    fn resolve_path<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<String, TeamReadFailure>> {
        let found = self.read(format!("read:resolve_path {path}"), |s| {
            s.resolved
                .get(path)
                .cloned()
                .unwrap_or_else(|| path.to_owned())
        });
        done(Ok(found))
    }
}

impl TeamTreeEffects for RecordedAdmission {
    fn main_checkout_target<'a>(
        &'a self,
        project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<CheckoutTarget>, TreeEffectFailure>> {
        done(
            self.read(format!("read:main_checkout_target {project_id}"), |s| {
                s.target.clone()
            }),
        )
    }

    fn branch_name(&self, task: &TaskFacts, explicit: Option<&str>) -> String {
        explicit.map_or_else(
            || format!("task-{}", task.seq_num.unwrap_or_default()),
            str::to_owned,
        )
    }

    fn create_tree<'a>(
        &'a self,
        request: &'a TreeCreate,
    ) -> BoxFut<'a, Result<CreatedTree, TreeEffectFailure>> {
        push(
            &self.trace,
            format!(
                "effect:create_tree {} from {}",
                request.branch, request.base_branch
            ),
        );
        let created = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .create
            .clone();
        if let Ok(made) = &created
            && let Some(id) = &made.worktree_id
        {
            self.add_tree(TreeFacts {
                base_branch: Some(request.base_branch.clone()),
                ..tree(id, &request.task_id, &made.branch, &made.path)
            });
        }
        done(created)
    }

    fn adoption_refusal<'a>(
        &'a self,
        tree: &'a TreeFacts,
        base_branch: &'a str,
        leaf_branch: &'a str,
        _main_path: &'a str,
    ) -> BoxFut<'a, Option<String>> {
        let entry = format!(
            "read:adoption_refusal {} {base_branch} {leaf_branch}",
            tree.id
        );
        let status = self.read(entry, |s| s.adoption.clone());
        // `adoption_refusal` checks the branch, then the base, then the tree's status.
        let refusal = if tree.branch_name != leaf_branch {
            Some(format!("it is on {}, not {leaf_branch}", tree.branch_name))
        } else if tree.base_branch.as_deref() != Some(base_branch) {
            let base = tree.base_branch.as_deref().unwrap_or("None");
            Some(format!("it is based on {base}, not {base_branch}"))
        } else {
            status
        };
        done(refusal)
    }

    fn repair_adopted_tree<'a>(
        &'a self,
        _main_path: &'a str,
        tree: &'a TreeFacts,
        _parent: &'a TeamBinding,
        _provider: &'a str,
    ) -> BoxFut<'a, Result<(), RepairFailure>> {
        push(&self.trace, format!("effect:repair {}", tree.id));
        done(
            self.state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .repair
                .clone(),
        )
    }

    fn current_branch<'a>(&'a self, path: &'a str) -> BoxFut<'a, Option<String>> {
        done(self.read(format!("read:current_branch {path}"), |s| {
            s.checked_out.get(path).cloned()
        }))
    }

    fn dir_exists<'a>(&'a self, path: &'a str) -> BoxFut<'a, bool> {
        done(self.read(format!("read:dir_exists {path}"), |s| s.dirs.contains(path)))
    }

    fn pin_index<'a>(&'a self, path: &'a str) -> BoxFut<'a, ()> {
        push(&self.trace, format!("effect:pin {path}"));
        done(())
    }
}
