//! Fixed reasons in place of owner text (S4), and the caller-project context a refusal keeps.

use serde_json::json;

use super::admission::{LOCK, RELEASE, leaf_adoption, request, treeless, writes};
use super::fixtures::{P1, P2, RecordedAdmission, SENTINEL, asdict, leaf_binding, task, tree};
use super::{Bound, Change, block_on, refused};
use crate::team::TeamError;
use crate::team::TeamRefusalCode as Code;
use crate::team::admission::{AdmitRequest, admit_team};
use crate::team::records::ScopedTask;
use crate::team::tree::{CreatedTree, RepairFailure, TreeEffectFailure};

fn failure() -> TreeEffectFailure {
    TreeEffectFailure {
        internal: format!("{SENTINEL}: fatal: /private/state/repo.git is locked"),
    }
}

fn assert_hidden<T: std::fmt::Debug>(result: &Result<T, TeamError>) {
    assert!(!format!("{result:?}").contains(SENTINEL), "{result:?}");
}

#[test]
fn tree_checkout_error_hides_internal_text() {
    let fixture = RecordedAdmission::base();
    fixture.edit(|state| state.target = Err(failure()));
    let result = block_on(admit_team(&fixture, &request()));
    assert_eq!(
        result,
        refused(
            Code::MainCheckoutUnavailable,
            "main checkout is unavailable"
        )
    );
    assert_hidden(&result);
    assert_eq!(fixture.writes(), writes(&[LOCK, RELEASE]));
}

#[test]
fn tree_provision_error_hides_internal_text() {
    let fixture = RecordedAdmission::base();
    fixture.edit(|state| state.create = Err(failure()));
    let result = block_on(admit_team(&fixture, &request()));
    assert_eq!(
        result,
        refused(Code::TeamTreeFailed, "team tree could not be created")
    );
    assert_hidden(&result);
    assert_eq!(
        fixture.writes(),
        writes(&[
            LOCK,
            "record:step-admit-1",
            "effect:create_tree task-101 from 0.9.0",
            RELEASE
        ])
    );

    // A created tree on another branch is refused with its safe ids kept.
    let fixture = RecordedAdmission::base();
    fixture.edit(|state| {
        state.create = Ok(CreatedTree {
            worktree_id: Some("wt-new".to_owned()),
            branch: "task-999".to_owned(),
            path: "/trees/new".to_owned(),
        });
    });
    assert_eq!(
        block_on(admit_team(&fixture, &request())),
        refused(
            Code::TeamTreeFailed,
            "tree wt-new is not on branch task-101"
        )
    );
    assert_eq!(
        fixture.writes(),
        writes(&[
            LOCK,
            "record:step-admit-1",
            "effect:create_tree task-101 from 0.9.0",
            RELEASE
        ])
    );
}

#[test]
fn tree_repair_error_hides_internal_text() {
    let (fixture, pod) = leaf_adoption();
    fixture.edit(|state| state.repair = Err(RepairFailure::Failed(failure())));
    let result = block_on(admit_team(&fixture, &pod));
    assert_eq!(
        result,
        refused(Code::TeamTreeFailed, "team tree could not be repaired")
    );
    assert_hidden(&result);
    assert_eq!(
        fixture.writes(),
        writes(&[LOCK, "effect:repair wt-leaf", RELEASE])
    );
}

#[test]
fn treeless_checkout_error_hides_internal_text() {
    let fixture = RecordedAdmission::base();
    fixture.edit(|state| state.target = Err(failure()));
    let result = block_on(admit_team(&fixture, &treeless()));
    assert_eq!(
        result,
        refused(
            Code::MainCheckoutUnavailable,
            "main checkout is unavailable"
        )
    );
    assert_hidden(&result);
    assert_eq!(fixture.writes(), writes(&[LOCK, RELEASE]));
}

#[test]
fn scope_error_hides_internal_text() {
    let team = format!("{SENTINEL}-team");
    let overlap = |fixture: &RecordedAdmission, task_id: &str| {
        fixture.add_tree(tree("wt-scope", task_id, "task-scope", "/trees/scope"));
        let mut record = asdict(&leaf_binding(
            &team,
            "wt-scope",
            "task-scope",
            "/trees/scope",
        ));
        record["task_id"] = json!(task_id);
        fixture.add_step("step-admit-0", &team, json!({ "team": record }));
    };

    // An ancestor's live team.
    let fixture = RecordedAdmission::base();
    fixture.edit(|state| {
        state
            .ancestors
            .insert("t-leaf".to_owned(), vec![format!("{SENTINEL}-epic")]);
    });
    overlap(&fixture, &format!("{SENTINEL}-epic"));
    let result = block_on(admit_team(&fixture, &request()));
    assert_eq!(
        result,
        refused(Code::TeamOverlap, "task scope overlaps a live team")
    );
    assert_hidden(&result);
    assert_eq!(fixture.writes(), writes(&[LOCK, RELEASE]));

    // A live team on an open descendant of an epic.
    let fixture = RecordedAdmission::base();
    fixture.edit(|state| {
        state.tasks.insert(
            "t-leaf".to_owned(),
            task("t-leaf", P1, 101, "Leaf Work", "epic"),
        );
        state.descendants.insert(
            "t-leaf".to_owned(),
            vec![ScopedTask {
                id: format!("{SENTINEL}-child"),
                parent_task_id: Some("t-leaf".to_owned()),
                task_type: "task".to_owned(),
                claimed_by_session_id: None,
            }],
        );
    });
    overlap(&fixture, &format!("{SENTINEL}-child"));
    let result = block_on(admit_team(&fixture, &request()));
    assert_eq!(
        result,
        refused(Code::TeamOverlap, "task scope overlaps a live team")
    );
    assert_hidden(&result);
}

#[test]
fn task_lookup_error_hides_internal_text() {
    let unknown = "task reference could not be resolved";
    let fixture = RecordedAdmission::base();
    let missing = AdmitRequest {
        task: format!("#{SENTINEL}"),
        ..request()
    };
    let result = block_on(admit_team(&fixture, &missing));
    assert_eq!(result, refused(Code::TeamTaskUnknown, unknown));
    assert_hidden(&result);
    assert!(fixture.writes().is_empty());

    // A reference that resolves to no row, and a task of another project.
    let fixture = RecordedAdmission::base();
    let foreign = format!("t-{SENTINEL}");
    fixture.edit(|state| {
        state
            .task_refs
            .insert("#404".to_owned(), "t-gone".to_owned());
        state
            .tasks
            .insert(foreign.clone(), task(&foreign, P2, 7, "Foreign", "task"));
    });
    for reference in ["#404".to_owned(), foreign.clone()] {
        let result = block_on(admit_team(
            &fixture,
            &AdmitRequest {
                task: reference,
                ..request()
            },
        ));
        assert_eq!(result, refused(Code::TeamTaskUnknown, unknown));
        assert_hidden(&result);
    }

    // Refusals about the caller's own task keep their Python text.
    let own: [(Change, Bound); 3] = [
        (
            |state| state.tasks.values_mut().for_each(|task| task.closed = true),
            refused(Code::TeamTaskClosed, "task t-leaf is closed"),
        ),
        (
            |state| {
                state
                    .tasks
                    .values_mut()
                    .for_each(|task| task.actionable = false)
            },
            refused(Code::TeamTaskNotActionable, "task t-leaf is not actionable"),
        ),
        (
            |state| {
                state
                    .tasks
                    .values_mut()
                    .for_each(|task| task.seq_num = None)
            },
            refused(Code::TeamTaskUnknown, "task t-leaf has no sequence number"),
        ),
    ];
    for (change, expected) in own {
        let fixture = RecordedAdmission::base();
        fixture.edit(change);
        assert_eq!(block_on(admit_team(&fixture, &request())), expected);
        assert!(fixture.writes().is_empty());
    }
}

#[test]
fn own_project_tree_context_appears_in_refusal() {
    let fixture = RecordedAdmission::base();
    fixture.add_tree(tree("wt-1", "t-leaf", "task-101", "/trees/t1"));
    assert_eq!(
        block_on(admit_team(&fixture, &request())),
        refused(
            Code::TeamExists,
            "task t-leaf already has team tree /trees/t1"
        )
    );

    // A task of another project refuses before its tree is read.
    let fixture = RecordedAdmission::base();
    fixture.edit(|state| {
        state.tasks.insert(
            "t-foreign".to_owned(),
            task("t-foreign", P2, 9, "Foreign", "task"),
        );
    });
    fixture.add_tree(tree(
        "wt-foreign",
        "t-foreign",
        "task-9",
        "/foreign/secret-path",
    ));
    let foreign = AdmitRequest {
        task: "t-foreign".to_owned(),
        ..request()
    };
    let result = block_on(admit_team(&fixture, &foreign));
    assert_eq!(
        result,
        refused(
            Code::TeamTaskUnknown,
            "task reference could not be resolved"
        )
    );
    assert!(!format!("{result:?}").contains("/foreign/secret-path"));
    assert_eq!(fixture.reads("tree_by_task"), 0);
}
