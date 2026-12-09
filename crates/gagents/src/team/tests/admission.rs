//! Admission reds: provenance and argument order, the landing lock, create, join and re-admit,
//! and crash recovery.

use serde_json::{Value, json};

use super::fixtures::{
    ADMIT_ROW, E1, E2, E5, E8, E9, MAIN, MAIN_BRANCH, P1, P2, RecordedAdmission, State, asdict,
    execution, leaf_binding, provenance, session, task, tree,
};
use super::{Change, block_on, code_of, refused};
use crate::team::TeamRefusalCode as Code;
use crate::team::admission::{AdmitRequest, StepProvenance, admit_team, landing_lock_key};
use crate::team::records::{DefinitionRead, TeamBinding};
use crate::team::tree::{RepairFailure, TreeFacts};
use crate::team::{TeamError, TeamReadFailure};

pub(super) const LOCK: &str = "lock:acquire main_checkout_landing:p1";
pub(super) const RELEASE: &str = "lock:release";

pub(super) fn request() -> AdmitRequest {
    AdmitRequest {
        caller_session_id: "s-caller".to_owned(),
        provenance: provenance(),
        task: "t-leaf".to_owned(),
        ..AdmitRequest::default()
    }
}

pub(super) fn treeless() -> AdmitRequest {
    AdmitRequest {
        checkout_mode: Some("none".to_owned()),
        ..request()
    }
}

/// The team a fresh worktree admission creates on the fixture's new tree.
fn created() -> TeamBinding {
    leaf_binding(E1, "wt-new", "task-101", "/trees/new")
}

/// E1's team on the existing tree wt-1.
fn recorded() -> TeamBinding {
    leaf_binding(E1, "wt-1", "task-101", "/trees/t1")
}

fn treeless_binding() -> TeamBinding {
    TeamBinding {
        branch: MAIN_BRANCH.to_owned(),
        worktree_id: None,
        worktree_path: Some(MAIN.to_owned()),
        ..leaf_binding(E1, "-", MAIN_BRANCH, MAIN)
    }
}

fn treeless_record(binding: &TeamBinding) -> Value {
    let mut record = asdict(binding);
    record["checkout_mode"] = json!("none");
    record
}

/// The pod E1 admits for t-leaf under the epic team by adopting the leaf's tree.
fn adopted() -> TeamBinding {
    TeamBinding {
        base_branch: "epic/100/main".to_owned(),
        parent_team_id: Some(E9.to_owned()),
        ..leaf_binding(E1, "wt-leaf", "epic/100/101", "/trees/leaf")
    }
}

pub(super) fn writes(entries: &[&str]) -> Vec<String> {
    entries.iter().map(|entry| (*entry).to_owned()).collect()
}

/// E1's record when the step died after recording intent and before the tree was bound.
fn intent() -> Value {
    json!({
        "team_id": E1,
        "task_id": "t-leaf",
        "project_id": P1,
        "branch": "task-101",
        "base_branch": MAIN_BRANCH,
        "reviewers": [],
        "mode": "single",
        "tab_title": null,
        "parent_team_id": null,
    })
}

/// A second team runbook execution E2 with its own admit row `step-admit-2`.
fn with_replacement(fixture: &RecordedAdmission) -> AdmitRequest {
    fixture.edit(|state| {
        let mut caller = session("s-caller2", "pipeline", &format!("pipeline-{E2}"), Some(P1));
        caller.parent_session_id = Some("s-manager".to_owned());
        state.sessions.insert("s-caller2".to_owned(), caller);
        state.executions.insert(
            E2.to_owned(),
            execution(
                E2,
                P1,
                DefinitionRead::Parsed {
                    declares_admit_step: true,
                },
            ),
        );
    });
    fixture.add_step("step-admit-2", E2, json!({}));
    AdmitRequest {
        caller_session_id: "s-caller2".to_owned(),
        provenance: Some(StepProvenance {
            execution_id: E2.to_owned(),
            step_row_id: "step-admit-2".to_owned(),
        }),
        ..request()
    }
}

type CallerCase = (&'static str, fn(&mut State, &mut AdmitRequest));

#[test]
fn admission_only_accepts_current_owned_step() {
    let fixture = RecordedAdmission::base();
    assert_eq!(block_on(admit_team(&fixture, &request())), Ok(created()));

    let cases: [CallerCase; 11] = [
        ("no provenance", |_, request| request.provenance = None),
        ("another execution's step", |_, request| {
            request.provenance = Some(StepProvenance {
                execution_id: E8.to_owned(),
                step_row_id: ADMIT_ROW.to_owned(),
            });
        }),
        ("a step row other than admit", |_, request| {
            request.provenance = Some(StepProvenance {
                execution_id: E1.to_owned(),
                step_row_id: "step-other-1".to_owned(),
            });
        }),
        ("no caller session", |state, _| state.sessions.clear()),
        ("not a pipeline source", |state, _| {
            state
                .sessions
                .values_mut()
                .for_each(|caller| caller.source = "agent".to_owned());
        }),
        ("no pipeline prefix", |state, _| {
            state
                .sessions
                .values_mut()
                .for_each(|caller| caller.external_id = format!("run-{E1}"));
        }),
        ("no caller project", |state, _| {
            state
                .sessions
                .values_mut()
                .for_each(|caller| caller.project_id = None);
        }),
        ("execution not running", |state, _| {
            state
                .executions
                .values_mut()
                .for_each(|run| run.status = "completed".to_owned());
        }),
        ("execution missing", |state, _| state.executions.clear()),
        ("execution in another project", |state, _| {
            state
                .executions
                .values_mut()
                .for_each(|run| run.project_id = P2.to_owned());
        }),
        ("no admit row", |state, _| state.steps.clear()),
    ];
    // Python's kept text for the session, running and admit-row checks; provenance stays
    // code-only (D10).
    let not_child = "caller session s-caller is not a pipeline child: admit_team admits only a \
                     team pipeline's admission step; launch the team with run_pipeline";
    let not_running = format!("pipeline execution {E1} is not running");
    let no_admit_row = format!("execution {E1} admits a team only from its 'admit' step");
    for (name, case) in cases {
        let fixture = RecordedAdmission::base();
        let mut request = request();
        fixture.edit(|state| case(state, &mut request));
        let result = block_on(admit_team(&fixture, &request));
        assert_eq!(
            code_of(&result),
            Some(Code::TeamCallerInvalid),
            "{name}: {result:?}"
        );
        let kept = match name {
            "no caller session"
            | "not a pipeline source"
            | "no pipeline prefix"
            | "no caller project" => Some(not_child),
            // Python reads the execution within the caller's project.
            "execution not running" | "execution missing" | "execution in another project" => {
                Some(not_running.as_str())
            }
            "no admit row" => Some(no_admit_row.as_str()),
            _ => None,
        };
        if let Some(kept) = kept {
            assert_eq!(result, refused(Code::TeamCallerInvalid, kept), "{name}");
        }
        assert!(
            fixture.writes().is_empty(),
            "{name} wrote {:?}",
            fixture.writes()
        );
        assert_eq!(
            fixture.reads("resolve_task_ref") + fixture.reads("task"),
            0,
            "{name}"
        );
    }
}

#[test]
fn admit_arguments_precede_caller_refusal() {
    let cases: [(AdmitRequest, Result<TeamBinding, TeamError>); 5] = [
        (
            AdmitRequest {
                checkout_mode: Some("clone".to_owned()),
                tab_title: Some("  ".to_owned()),
                team_id: Some("nope".to_owned()),
                ..request()
            },
            refused(
                Code::CheckoutModeInvalid,
                "checkout_mode clone is not worktree or none",
            ),
        ),
        (
            AdmitRequest {
                checkout_mode: Some(String::new()),
                ..request()
            },
            refused(
                Code::CheckoutModeInvalid,
                "checkout_mode  is not worktree or none",
            ),
        ),
        (
            AdmitRequest {
                tab_title: Some("\t \n".to_owned()),
                team_id: Some("nope".to_owned()),
                ..request()
            },
            refused(
                Code::TeamTabInvalid,
                "tab_title must be nonblank when supplied",
            ),
        ),
        (
            AdmitRequest {
                team_id: Some("nope".to_owned()),
                ..request()
            },
            refused(
                Code::TeamMissing,
                "team nope requires a full execution UUID for team_id",
            ),
        ),
        (
            AdmitRequest {
                team_id: Some(String::new()),
                ..request()
            },
            refused(
                Code::TeamMissing,
                "team  requires a full execution UUID for team_id",
            ),
        ),
    ];
    for (request, expected) in cases {
        let fixture = RecordedAdmission::base();
        fixture.edit(|state| state.sessions.clear());
        assert_eq!(block_on(admit_team(&fixture, &request)), expected);
        assert_eq!(
            fixture.trace(),
            Vec::<String>::new(),
            "arguments are checked before any read"
        );
    }
    let fixture = RecordedAdmission::base();
    fixture.edit(|state| state.sessions.clear());
    let result = block_on(admit_team(&fixture, &request()));
    assert_eq!(code_of(&result), Some(Code::TeamCallerInvalid));
}

#[test]
fn admit_option_refusals_precede_the_lock() {
    let fixture = RecordedAdmission::base();
    let pod = AdmitRequest {
        parent_team_id: Some(E9.to_owned()),
        ..treeless()
    };
    assert_eq!(
        block_on(admit_team(&fixture, &pod)),
        refused(
            Code::PodOptionsInvalid,
            "a pod creates its own worktree team"
        )
    );
    assert!(fixture.writes().is_empty());

    // The caller and the task are checked before the pod options.
    let fixture = RecordedAdmission::base();
    fixture.edit(|state| state.sessions.clear());
    let result = block_on(admit_team(&fixture, &pod));
    assert_eq!(
        code_of(&result),
        Some(Code::TeamCallerInvalid),
        "{result:?}"
    );
    assert!(fixture.writes().is_empty());
    let fixture = RecordedAdmission::base();
    fixture.edit(|state| state.tasks.values_mut().for_each(|task| task.closed = true));
    assert_eq!(
        block_on(admit_team(&fixture, &pod)),
        refused(Code::TeamTaskClosed, "task t-leaf is closed")
    );
    assert!(fixture.writes().is_empty());

    let fixture = RecordedAdmission::base();
    let refusal = "reviewer_agent rev-x is not an enabled definition";
    fixture.edit(|state| {
        state
            .reviewer_refusals
            .insert("rev-x".to_owned(), refusal.to_owned());
    });
    let reviewed = AdmitRequest {
        reviewer_agent: Some("rev-x".to_owned()),
        ..request()
    };
    assert_eq!(
        block_on(admit_team(&fixture, &reviewed)),
        refused(Code::ReviewerRefused, refusal)
    );
    assert!(fixture.writes().is_empty());
}

#[test]
fn admission_and_landing_share_one_lock_key() {
    assert_eq!(landing_lock_key(P1), "main_checkout_landing:p1");
    assert_eq!(landing_lock_key("proj-x"), "main_checkout_landing:proj-x");

    let fixture = RecordedAdmission::base();
    assert_eq!(block_on(admit_team(&fixture, &request())), Ok(created()));
    assert_eq!(
        fixture.writes(),
        writes(&[
            LOCK,
            "record:step-admit-1",
            "effect:create_tree task-101 from 0.9.0",
            "record:step-admit-1",
            "effect:pin /trees/new",
            RELEASE,
        ])
    );
    let trace = fixture.trace();
    let locked = trace.iter().position(|entry| entry == LOCK);
    let task_reads: Vec<usize> = trace
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.starts_with("read:resolve_task_ref "))
        .map(|(index, _)| index)
        .collect();
    assert!(locked.is_some_and(|lock| task_reads.first().is_some_and(|first| *first < lock)));
    assert!(
        locked.is_some_and(|lock| task_reads.iter().any(|read| *read > lock)),
        "{trace:?}"
    );
    assert_eq!(fixture.record(ADMIT_ROW), Some(asdict(&created())));

    // A close that lands while admission waits on the lock refuses under the lock.
    let fixture = RecordedAdmission::base();
    fixture.edit(|state| state.close_on_lock = Some("t-leaf".to_owned()));
    assert_eq!(
        block_on(admit_team(&fixture, &request())),
        refused(Code::TeamTaskClosed, "task t-leaf is closed")
    );
    assert_eq!(fixture.writes(), writes(&[LOCK, RELEASE]));
}

#[test]
fn admission_rechecks_its_caller_under_the_lock() {
    // The calling execution stops while admission waits on the lock.
    let fixture = RecordedAdmission::base();
    fixture.edit(|state| {
        state.on_lock = Some(|state| {
            state
                .executions
                .get_mut(E1)
                .expect("the base fixture holds E1")
                .status = "failed".to_owned();
        });
    });
    assert_eq!(
        block_on(admit_team(&fixture, &request())),
        refused(
            Code::TeamCallerInvalid,
            format!("pipeline execution {E1} is not running")
        )
    );
    assert_eq!(fixture.writes(), writes(&[LOCK, RELEASE]));

    // The admit row the provenance named is replaced while admission waits on the lock.
    let fixture = RecordedAdmission::base();
    fixture.edit(|state| {
        state.on_lock = Some(|state| {
            let mut row = state
                .steps
                .remove(ADMIT_ROW)
                .expect("the base fixture holds E1's admit row");
            row.id = "step-admit-2".to_owned();
            state.steps.insert(row.id.clone(), row);
        });
    });
    assert_eq!(
        block_on(admit_team(&fixture, &request())),
        refused(
            Code::TeamCallerInvalid,
            "admit_team runs only from the calling execution's own admit step"
        )
    );
    assert_eq!(fixture.writes(), writes(&[LOCK, RELEASE]));
}

#[test]
fn admission_refuses_a_caller_that_left_the_locked_project() {
    // The caller and its execution move to p2 while admission holds p1's landing lock.
    let fixture = RecordedAdmission::base();
    fixture.edit(|state| {
        state.on_lock = Some(|state| {
            state
                .sessions
                .get_mut("s-caller")
                .expect("the base fixture holds the caller")
                .project_id = Some(P2.to_owned());
            state
                .executions
                .get_mut(E1)
                .expect("the base fixture holds E1")
                .project_id = P2.to_owned();
        });
    });
    assert_eq!(
        block_on(admit_team(&fixture, &request())),
        refused(
            Code::TeamCallerInvalid,
            "caller session s-caller changed project while admission waited"
        )
    );
    assert_eq!(fixture.writes(), writes(&[LOCK, RELEASE]));
}

#[test]
fn admission_rechecks_its_caller_before_its_task_under_the_lock() {
    // The caller stops and the task closes during one wait: the caller refusal wins, in the
    // caller-then-task order admission checks before the lock.
    let fixture = RecordedAdmission::base();
    fixture.edit(|state| {
        state.close_on_lock = Some("t-leaf".to_owned());
        state.on_lock = Some(|state| {
            state
                .executions
                .get_mut(E1)
                .expect("the base fixture holds E1")
                .status = "failed".to_owned();
        });
    });
    assert_eq!(
        block_on(admit_team(&fixture, &request())),
        refused(
            Code::TeamCallerInvalid,
            format!("pipeline execution {E1} is not running")
        )
    );
    assert_eq!(fixture.writes(), writes(&[LOCK, RELEASE]));
}

#[test]
fn interrupted_intent_recovers_without_duplicate_checkout() {
    // Intent only, no tree: the next call provisions once.
    let fixture = RecordedAdmission::base();
    fixture.set_own_record(intent());
    assert_eq!(block_on(admit_team(&fixture, &request())), Ok(created()));
    let creates = fixture
        .writes()
        .iter()
        .filter(|entry| entry.starts_with("effect:create_tree"))
        .count();
    assert_eq!(creates, 1);
    assert_eq!(fixture.record(ADMIT_ROW), Some(asdict(&created())));

    // Git made the tree before the crash: bind it without a second checkout.
    let fixture = RecordedAdmission::base();
    fixture.set_own_record(intent());
    fixture.add_tree(tree("wt-crash", "t-leaf", "task-101", "/trees/crash"));
    let bound = leaf_binding(E1, "wt-crash", "task-101", "/trees/crash");
    assert_eq!(
        block_on(admit_team(&fixture, &request())),
        Ok(bound.clone())
    );
    assert!(
        fixture
            .writes()
            .iter()
            .all(|entry| !entry.starts_with("effect:create_tree"))
    );
    assert_eq!(fixture.record(ADMIT_ROW), Some(asdict(&bound)));

    // A tree on the intent's branch that belongs to another task is never bound.
    let fixture = RecordedAdmission::base();
    fixture.set_own_record(intent());
    fixture.add_tree(tree("wt-9", "t-other", "task-101", "/trees/other"));
    assert_eq!(
        block_on(admit_team(&fixture, &request())),
        refused(
            Code::TeamBranchTaken,
            "branch task-101 belongs to tree wt-9 of another task"
        )
    );
    assert_eq!(fixture.writes(), writes(&[LOCK, RELEASE]));
    assert_eq!(fixture.record(ADMIT_ROW), Some(intent()));

    // A tree row whose directory is gone is provisioned again.
    let fixture = RecordedAdmission::base();
    fixture.set_own_record(intent());
    fixture.add_tree(tree("wt-crash", "t-leaf", "task-101", "/trees/crash"));
    fixture.edit(|state| {
        state.dirs.remove("/trees/crash");
    });
    assert_eq!(block_on(admit_team(&fixture, &request())), Ok(created()));

    // A complete record is returned after verification, with no write.
    let fixture = RecordedAdmission::base();
    fixture.set_own_record(asdict(&recorded()));
    fixture.add_tree(tree("wt-1", "t-leaf", "task-101", "/trees/t1"));
    assert_eq!(block_on(admit_team(&fixture, &request())), Ok(recorded()));
    assert_eq!(fixture.writes(), writes(&[LOCK, RELEASE]));

    // Verification refuses a recorded tree Git reports on another branch, or a vanished row.
    fixture.edit(|state| {
        state
            .checked_out
            .insert("/trees/t1".to_owned(), "elsewhere".to_owned());
    });
    assert_eq!(
        block_on(admit_team(&fixture, &request())),
        refused(
            Code::TeamTreeMissing,
            format!("team {E1} tree /trees/t1 is not on task-101")
        )
    );
    fixture.edit(|state| {
        state.trees.clear();
    });
    assert_eq!(
        block_on(admit_team(&fixture, &request())),
        refused(
            Code::TeamTreeMissing,
            format!("team {E1} tree wt-1 is gone")
        )
    );
}

/// t-leaf's pre-pod tree on `branch`, cut from the epic branch.
fn leaf_tree(branch: &str) -> TreeFacts {
    TreeFacts {
        base_branch: Some("epic/100/main".to_owned()),
        ..tree("wt-leaf", "t-leaf", branch, "/trees/leaf")
    }
}

/// The epic fixture with t-leaf's pre-pod tree on its leaf branch, and a pod admission request.
pub(super) fn leaf_adoption() -> (RecordedAdmission, AdmitRequest) {
    let fixture = RecordedAdmission::with_epic();
    fixture.add_tree(leaf_tree("epic/100/101"));
    (
        fixture,
        AdmitRequest {
            parent_team_id: Some(E9.to_owned()),
            ..request()
        },
    )
}

#[test]
fn interrupted_leaf_adoption_revalidates_owner() {
    let (fixture, pod) = leaf_adoption();
    assert_eq!(block_on(admit_team(&fixture, &pod)), Ok(adopted()));
    assert_eq!(
        fixture.writes(),
        writes(&[
            LOCK,
            "effect:repair wt-leaf",
            "record:step-admit-1",
            "effect:pin /trees/leaf",
            RELEASE
        ])
    );
    assert_eq!(fixture.record(ADMIT_ROW), Some(asdict(&adopted())));

    // A crash before the record leaves a repaired tree; the next call repeats the checked adoption.
    let (fixture, pod) = leaf_adoption();
    fixture.edit(|state| state.fail_next_record = true);
    assert_eq!(
        block_on(admit_team(&fixture, &pod)),
        Err(TeamError::Read(TeamReadFailure))
    );
    assert_eq!(fixture.record(ADMIT_ROW), None);
    assert_eq!(block_on(admit_team(&fixture, &pod)), Ok(adopted()));
    let repairs = fixture
        .writes()
        .iter()
        .filter(|entry| entry.starts_with("effect:repair"))
        .count();
    assert_eq!(repairs, 2);
    assert_eq!(fixture.record(ADMIT_ROW), Some(asdict(&adopted())));

    let held =
        "task t-leaf already has team tree /trees/leaf: a team admitted on it still holds it";
    let prior = leaf_binding(E5, "wt-leaf", "epic/100/101", "/trees/leaf");
    let occupied: [(&str, &str, bool, Value); 4] = [
        ("prior team still running", "running", false, asdict(&prior)),
        (
            "prior team ended with a live seat",
            "completed",
            true,
            asdict(&prior),
        ),
        ("prior team's execution gone", "", false, asdict(&prior)),
        (
            "prior team's record incomplete",
            "completed",
            false,
            json!({ "team_id": E5, "worktree_id": "wt-leaf" }),
        ),
    ];
    for (name, status, seat_live, record) in occupied {
        let (fixture, pod) = leaf_adoption();
        fixture.add_step("step-admit-5", E5, json!({ "team": record }));
        fixture.edit(|state| {
            if !status.is_empty() {
                let mut prior = execution(
                    E5,
                    P1,
                    DefinitionRead::Parsed {
                        declares_admit_step: true,
                    },
                );
                prior.status = status.to_owned();
                state.executions.insert(E5.to_owned(), prior);
            }
            if seat_live {
                state.seats_live.insert(E5.to_owned());
            }
        });
        assert_eq!(
            block_on(admit_team(&fixture, &pod)),
            refused(Code::TeamExists, held),
            "{name}"
        );
        assert_eq!(fixture.writes(), writes(&[LOCK, RELEASE]), "{name}");
    }

    // An ended prior team with no live seat leaves the tree free to adopt.
    let (fixture, pod) = leaf_adoption();
    fixture.add_step("step-admit-5", E5, json!({ "team": asdict(&prior) }));
    fixture.edit(|state| {
        let mut ended = execution(
            E5,
            P1,
            DefinitionRead::Parsed {
                declares_admit_step: true,
            },
        );
        ended.status = "completed".to_owned();
        state.executions.insert(E5.to_owned(), ended);
    });
    assert_eq!(block_on(admit_team(&fixture, &pod)), Ok(adopted()));

    // Adoption's refusals (a dirty tree, another branch, another base) and a base-less epic
    // bind nothing.
    let unadoptable: [(Change, &str); 3] = [
        (
            |state| state.adoption = Some("it has uncommitted changes".to_owned()),
            "it has uncommitted changes",
        ),
        (
            |state| {
                state
                    .trees
                    .insert("wt-leaf".to_owned(), leaf_tree("task-101"));
            },
            "it is on task-101, not epic/100/101",
        ),
        (
            |state| {
                state.trees.insert(
                    "wt-leaf".to_owned(),
                    tree("wt-leaf", "t-leaf", "epic/100/101", "/trees/leaf"),
                );
            },
            "it is based on 0.9.0, not epic/100/main",
        ),
    ];
    for (change, refusal) in unadoptable {
        let (fixture, pod) = leaf_adoption();
        fixture.edit(change);
        assert_eq!(
            block_on(admit_team(&fixture, &pod)),
            refused(
                Code::TeamExists,
                format!("task t-leaf already has team tree /trees/leaf: {refusal}")
            )
        );
        assert_eq!(fixture.writes(), writes(&[LOCK, RELEASE]), "{refusal}");
    }

    let (fixture, pod) = leaf_adoption();
    fixture.edit(|state| state.repair = Err(RepairFailure::NoBaseHead));
    assert_eq!(
        block_on(admit_team(&fixture, &pod)),
        refused(
            Code::TeamTreeFailed,
            "epic branch epic/100/main has no head to base the tree on"
        )
    );
    assert_eq!(
        fixture.writes(),
        writes(&[LOCK, "effect:repair wt-leaf", RELEASE])
    );
}

#[test]
fn treeless_create_join_readmit_preserve_mode() {
    let fixture = RecordedAdmission::base();
    let expected = treeless_binding();
    assert_eq!(
        block_on(admit_team(&fixture, &treeless())),
        Ok(expected.clone())
    );
    assert_eq!(fixture.record(ADMIT_ROW), Some(treeless_record(&expected)));
    assert_eq!(
        fixture.writes(),
        writes(&[LOCK, "record:step-admit-1", RELEASE])
    );

    // The admitting execution's retry returns the same team and writes nothing.
    fixture.clear_trace();
    assert_eq!(
        block_on(admit_team(&fixture, &treeless())),
        Ok(expected.clone())
    );
    assert_eq!(fixture.writes(), writes(&[LOCK, RELEASE]));

    // A second treeless admission for the task joins the live treeless team, then re-admits it.
    let joined = AdmitRequest {
        checkout_mode: Some("none".to_owned()),
        ..with_replacement(&fixture)
    };
    fixture.clear_trace();
    assert_eq!(
        block_on(admit_team(&fixture, &joined)),
        Ok(expected.clone())
    );
    assert_eq!(
        fixture.record("step-admit-2"),
        Some(treeless_record(&expected))
    );
    assert_eq!(
        fixture.writes(),
        writes(&[LOCK, "record:step-admit-2", RELEASE])
    );
    fixture.clear_trace();
    assert_eq!(block_on(admit_team(&fixture, &joined)), Ok(expected));
    assert_eq!(fixture.writes(), writes(&[LOCK, RELEASE]));

    let fixture = RecordedAdmission::base();
    fixture.add_tree(tree("wt-1", "t-leaf", "task-101", "/trees/t1"));
    assert_eq!(
        block_on(admit_team(&fixture, &treeless())),
        refused(
            Code::TeamExists,
            "task t-leaf already has team tree /trees/t1"
        )
    );

    let fixture = RecordedAdmission::base();
    fixture.edit(|state| {
        state.tasks.insert(
            "t-leaf".to_owned(),
            task("t-leaf", P1, 101, "Leaf Work", "epic"),
        );
    });
    assert_eq!(
        block_on(admit_team(&fixture, &treeless())),
        refused(
            Code::CheckoutModeEpic,
            "epic t-leaf needs a team tree; checkout_mode none is single"
        )
    );

    let fixture = RecordedAdmission::base();
    fixture.edit(|state| state.target = Ok(None));
    assert_eq!(
        block_on(admit_team(&fixture, &treeless())),
        refused(Code::MainCheckoutUnavailable, "main checkout is detached")
    );
    assert!(
        fixture
            .writes()
            .iter()
            .all(|entry| !entry.starts_with("record:"))
    );

    let fixture = RecordedAdmission::base();
    fixture.set_own_record(
        json!({ "team_id": E1, "task_id": "t-leaf", "project_id": P1, "checkout_mode": "none" }),
    );
    assert_eq!(
        block_on(admit_team(&fixture, &treeless())),
        refused(
            Code::TeamBindingDrift,
            format!("treeless team {E1} has an incomplete record")
        )
    );
    assert_eq!(fixture.writes(), writes(&[LOCK, RELEASE]));
}

#[test]
fn worktree_join_records_the_admitted_binding() {
    let joined_fixture = || {
        let fixture = RecordedAdmission::base();
        fixture.set_own_record(asdict(&recorded()));
        fixture.add_tree(tree("wt-1", "t-leaf", "task-101", "/trees/t1"));
        let join = AdmitRequest {
            team_id: Some(format!("{{{}}}", E1.to_uppercase())),
            ..with_replacement(&fixture)
        };
        fixture.clear_trace();
        (fixture, join)
    };

    let (fixture, join) = joined_fixture();
    assert_eq!(block_on(admit_team(&fixture, &join)), Ok(recorded()));
    assert_eq!(fixture.record("step-admit-2"), Some(asdict(&recorded())));
    assert_eq!(
        fixture.writes(),
        writes(&[LOCK, "record:step-admit-2", RELEASE])
    );

    // A team admitted before tab binding takes the first proposed tab on both rows.
    let (fixture, join) = joined_fixture();
    let tabbed = TeamBinding {
        tab_title: Some("Team Tab".to_owned()),
        ..recorded()
    };
    let join_tab = AdmitRequest {
        tab_title: Some("Team Tab".to_owned()),
        ..join
    };
    assert_eq!(
        block_on(admit_team(&fixture, &join_tab)),
        Ok(tabbed.clone())
    );
    assert_eq!(fixture.record(ADMIT_ROW), Some(asdict(&tabbed)));
    assert_eq!(fixture.record("step-admit-2"), Some(asdict(&tabbed)));
    assert_eq!(
        fixture.writes(),
        writes(&[LOCK, "record:step-admit-1", "record:step-admit-2", RELEASE])
    );

    let (fixture, join) = joined_fixture();
    fixture.edit(|state| {
        state.tasks.insert(
            "t-other".to_owned(),
            task("t-other", P1, 102, "Other Work", "task"),
        );
    });
    let other = AdmitRequest {
        task: "t-other".to_owned(),
        ..join
    };
    assert_eq!(
        block_on(admit_team(&fixture, &other)),
        refused(
            Code::TeamTaskMismatch,
            format!("team {E1} is bound to task t-leaf")
        )
    );

    let (fixture, join) = joined_fixture();
    let unknown = AdmitRequest {
        team_id: Some(E8.to_owned()),
        ..join
    };
    assert_eq!(
        block_on(admit_team(&fixture, &unknown)),
        refused(
            Code::TeamMissing,
            format!("team {E8} has no complete admission")
        )
    );
    assert_eq!(fixture.writes(), writes(&[LOCK, RELEASE]));
}

#[test]
fn readmit_drift_matches_python() {
    let reviewed = TeamBinding {
        reviewers: vec!["rev-a".to_owned()],
        tab_title: Some("Team Tab".to_owned()),
        ..recorded()
    };
    let readmit = |record: Value| {
        let fixture = RecordedAdmission::base();
        fixture.set_own_record(record);
        fixture.add_tree(tree("wt-1", "t-leaf", "task-101", "/trees/t1"));
        fixture.edit(|state| {
            state.tasks.insert(
                "t-other".to_owned(),
                task("t-other", P1, 102, "Other Work", "task"),
            );
        });
        fixture
    };

    let fixture = readmit(asdict(&reviewed));
    let same = AdmitRequest {
        reviewer_agent: Some("rev-a".to_owned()),
        tab_title: Some("Team Tab".to_owned()),
        ..request()
    };
    assert_eq!(block_on(admit_team(&fixture, &same)), Ok(reviewed.clone()));
    assert_eq!(fixture.writes(), writes(&[LOCK, RELEASE]));

    let drifts: [(AdmitRequest, Result<TeamBinding, TeamError>); 4] = [
        (
            AdmitRequest {
                task: "t-other".to_owned(),
                ..request()
            },
            refused(
                Code::TeamBindingDrift,
                format!("execution {E1} is bound to team {E1} for task t-leaf"),
            ),
        ),
        (
            AdmitRequest {
                reviewer_agent: Some("rev-b".to_owned()),
                ..request()
            },
            refused(
                Code::ReviewerMismatch,
                format!("rev-b cannot join team {E1} bound to rev-a"),
            ),
        ),
        (
            AdmitRequest {
                tab_title: Some("Other Tab".to_owned()),
                ..request()
            },
            refused(
                Code::TeamBindingDrift,
                "team tab is 'Team Tab', not 'Other Tab'",
            ),
        ),
        (
            AdmitRequest {
                parent_team_id: Some(E9.to_owned()),
                ..request()
            },
            refused(Code::TeamBindingDrift, "the team's parent cannot change"),
        ),
    ];
    for (drifted, expected) in drifts {
        let fixture = readmit(asdict(&reviewed));
        assert_eq!(block_on(admit_team(&fixture, &drifted)), expected);
        assert_eq!(fixture.writes(), writes(&[LOCK, RELEASE]));
    }

    // A record made before tab binding records the proposed tab.
    let fixture = readmit(asdict(&recorded()));
    let tabbed = TeamBinding {
        tab_title: Some("New Tab".to_owned()),
        ..recorded()
    };
    let proposed = AdmitRequest {
        tab_title: Some("New Tab".to_owned()),
        ..request()
    };
    assert_eq!(
        block_on(admit_team(&fixture, &proposed)),
        Ok(tabbed.clone())
    );
    assert_eq!(fixture.record(ADMIT_ROW), Some(asdict(&tabbed)));
    assert_eq!(
        fixture.writes(),
        writes(&[LOCK, "record:step-admit-1", RELEASE])
    );

    // Reviewers persisted as a mapping name them by key; any other shape is refused.
    let mut mapped = asdict(&recorded());
    mapped["reviewers"] = json!({ "rev-a": { "seat": 1 } });
    let fixture = readmit(mapped);
    let named = AdmitRequest {
        reviewer_agent: Some("rev-a".to_owned()),
        ..request()
    };
    let expected = TeamBinding {
        reviewers: vec!["rev-a".to_owned()],
        ..recorded()
    };
    assert_eq!(block_on(admit_team(&fixture, &named)), Ok(expected));

    let mut text = asdict(&recorded());
    text["reviewers"] = json!("rev-a");
    let fixture = readmit(text);
    assert_eq!(
        block_on(admit_team(&fixture, &request())),
        refused(
            Code::TeamRecordInvalid,
            "reviewers must be a list or a mapping, not str"
        )
    );
}
