//! Membership reader reds: `seat_team`, `task_team` and `managed_task_team`.

use serde_json::json;

use super::block_on;
use super::fixtures::{
    E1, E5, P1, RecordedAdmission, asdict, epic_binding, leaf_binding, pod_binding, session, tree,
};
use crate::team::records::{RunFacts, TeamBinding};
use crate::team::scope::{managed_task_team, seat_team, task_team};

/// The team E1 admitted for `t-leaf` on its live tree wt-1.
fn leaf_team() -> TeamBinding {
    leaf_binding(E1, "wt-1", "task-101", "/trees/t1")
}

/// A run row; `parent` launched it and `previous` is the run it resumed.
fn run(id: &str, parent: &str, previous: Option<&str>) -> RunFacts {
    RunFacts {
        id: id.to_owned(),
        task_id: None,
        parent_session_id: Some(parent.to_owned()),
        resume_previous_run_id: previous.map(str::to_owned),
    }
}

/// An agent seat running `run_id`, now parented by `parent`.
fn seat(fixture: &RecordedAdmission, id: &str, run_id: &str, parent: &str) {
    let mut seat = session(id, "agent", &format!("ext-{id}"), Some(P1));
    seat.agent_run_id = Some(run_id.to_owned());
    seat.parent_session_id = Some(parent.to_owned());
    fixture.edit(|state| {
        state.sessions.insert(id.to_owned(), seat);
    });
}

/// `team_id` admitted `binding` at admit row `row_id`, on a live tree when it has one.
fn admitted(fixture: &RecordedAdmission, row_id: &str, binding: &TeamBinding) {
    if let (Some(tree_id), Some(path)) = (&binding.worktree_id, &binding.worktree_path) {
        fixture.add_tree(tree(tree_id, &binding.task_id, &binding.branch, path));
    }
    fixture.add_step(row_id, &binding.team_id, json!({ "team": asdict(binding) }));
}

#[test]
fn seat_team_follows_the_runbook_that_launched_the_seat() {
    // The epic's manager was launched by E9's runbook.
    let fixture = RecordedAdmission::with_epic();
    assert_eq!(
        block_on(seat_team(&fixture, "s-manager")),
        Ok(Some(epic_binding()))
    );

    // A resume re-parents the seat to the epic's manager; E1's runbook launched it and stays
    // authoritative.
    fixture.set_own_record(asdict(&leaf_team()));
    seat(&fixture, "s-dev", "run-2", "s-manager");
    fixture.edit(|state| {
        state
            .runs_by_session
            .insert("s-dev".to_owned(), run("run-2", "s-manager", Some("run-1")));
        state
            .runs_by_session
            .insert("s-dev-launch".to_owned(), run("run-1", "s-caller", None));
    });
    assert_eq!(
        block_on(seat_team(&fixture, "s-dev")),
        Ok(Some(leaf_team()))
    );

    // An original runbook whose execution cannot be read is skipped for the next parent.
    fixture.edit(|state| {
        state.sessions.insert(
            "s-broken".to_owned(),
            session("s-broken", "pipeline", &format!("pipeline-{E5}"), Some(P1)),
        );
        state
            .runs_by_session
            .insert("s-dev-2".to_owned(), run("run-3", "s-broken", None));
    });
    seat(&fixture, "s-dev-2", "run-3", "s-manager");
    assert_eq!(
        block_on(seat_team(&fixture, "s-dev-2")),
        Ok(Some(epic_binding()))
    );

    // No session, or no runbook above it, is outside any team.
    assert_eq!(block_on(seat_team(&fixture, "s-unknown")), Ok(None));
    let loose = RecordedAdmission::base();
    loose.edit(|state| {
        state.sessions.insert(
            "s-loose".to_owned(),
            session("s-loose", "agent", "ext-loose", Some(P1)),
        );
    });
    assert_eq!(block_on(seat_team(&loose, "s-loose")), Ok(None));
}

#[test]
fn task_team_reads_the_own_team_then_the_epic_above() {
    // A primary leaf with no team of its own belongs to the live epic team above it.
    let fixture = RecordedAdmission::with_epic();
    assert_eq!(
        block_on(task_team(&fixture, "t-leaf")),
        Ok(Some(epic_binding()))
    );

    // The leaf's own live team wins, and the latest live admission on the task supersedes.
    admitted(&fixture, "step-admit-1", &leaf_team());
    assert_eq!(
        block_on(task_team(&fixture, "t-leaf")),
        Ok(Some(leaf_team()))
    );
    let later = leaf_binding(E5, "wt-5", "task-101-b", "/trees/t5");
    admitted(&fixture, "step-admit-5", &later);
    assert_eq!(block_on(task_team(&fixture, "t-leaf")), Ok(Some(later)));

    // A task with no live team and no epic above has none.
    let base = RecordedAdmission::base();
    assert_eq!(block_on(task_team(&base, "t-leaf")), Ok(None));
}

#[test]
fn task_team_takes_the_first_epic_ancestor_in_admission_order() {
    // Ancestors t-a and t-b. t-b's first live admission precedes t-a's, so t-b comes first and
    // its latest live team stands for it; a single team on t-mid never counts.
    let fixture = RecordedAdmission::base();
    fixture.edit(|state| {
        state.ancestors.insert(
            "t-leaf".to_owned(),
            vec!["t-mid".to_owned(), "t-a".to_owned(), "t-b".to_owned()],
        );
    });
    let team = |team_id: &str, task_id: &str, mode: &str, tree_id: &str| TeamBinding {
        task_id: task_id.to_owned(),
        mode: mode.to_owned(),
        ..leaf_binding(
            team_id,
            tree_id,
            &format!("branch-{tree_id}"),
            &format!("/trees/{tree_id}"),
        )
    };
    let first_b = team(
        "aaaaaaaa-0000-4000-8000-000000000001",
        "t-b",
        "epic",
        "wt-b1",
    );
    let only_a = team(
        "aaaaaaaa-0000-4000-8000-000000000002",
        "t-a",
        "epic",
        "wt-a",
    );
    let latest_b = team(
        "aaaaaaaa-0000-4000-8000-000000000003",
        "t-b",
        "epic",
        "wt-b2",
    );
    let mid = team(
        "aaaaaaaa-0000-4000-8000-000000000004",
        "t-mid",
        "single",
        "wt-mid",
    );
    admitted(&fixture, "step-a0", &mid);
    admitted(&fixture, "step-a1", &first_b);
    admitted(&fixture, "step-a2", &only_a);
    admitted(&fixture, "step-a3", &latest_b);
    assert_eq!(block_on(task_team(&fixture, "t-leaf")), Ok(Some(latest_b)));
}

#[test]
fn managed_task_team_scopes_a_bound_manager_to_its_team_and_pods() {
    let fixture = RecordedAdmission::with_epic();
    // The manager's own task, and an open leaf with no pod yet, resolve to the epic team.
    assert_eq!(
        block_on(managed_task_team(&fixture, "s-manager", "t-epic")),
        Ok(Some(epic_binding()))
    );
    assert_eq!(
        block_on(managed_task_team(&fixture, "s-manager", "t-leaf")),
        Ok(Some(epic_binding()))
    );

    // A leaf pod under the epic team resolves to the pod.
    admitted(&fixture, "step-admit-7", &pod_binding());
    assert_eq!(
        block_on(managed_task_team(&fixture, "s-manager", "t-leaf")),
        Ok(Some(pod_binding()))
    );

    // A task outside the epic, and a caller outside any team, resolve to nothing.
    assert_eq!(
        block_on(managed_task_team(&fixture, "s-manager", "t-other")),
        Ok(None)
    );
    assert_eq!(
        block_on(managed_task_team(&fixture, "s-unknown", "t-leaf")),
        Ok(None)
    );

    // A later foreign team on the leaf is neither the manager's team nor its pod.
    let foreign = leaf_binding(E5, "wt-5", "task-101-b", "/trees/t5");
    admitted(&fixture, "step-admit-8", &foreign);
    assert_eq!(
        block_on(managed_task_team(&fixture, "s-manager", "t-leaf")),
        Ok(None)
    );

    // A seat that is not its team's declared, task-bound manager manages nothing.
    let undeclared = RecordedAdmission::with_epic();
    undeclared.edit(|state| {
        state.managers.remove("s-manager");
    });
    assert_eq!(
        block_on(managed_task_team(&undeclared, "s-manager", "t-epic")),
        Ok(None)
    );
    let unbound = RecordedAdmission::with_epic();
    unbound.edit(|state| {
        state
            .runs_by_session
            .get_mut("s-manager")
            .expect("the epic fixture binds the manager's run")
            .task_id = Some("t-leaf".to_owned());
    });
    assert_eq!(
        block_on(managed_task_team(&unbound, "s-manager", "t-epic")),
        Ok(None)
    );

    // A single team's manager manages only its own task.
    let single = RecordedAdmission::with_epic();
    single.edit(|state| {
        state.steps.clear();
    });
    let single_team = TeamBinding {
        mode: "single".to_owned(),
        ..epic_binding()
    };
    admitted(&single, "step-admit-9", &single_team);
    assert_eq!(
        block_on(managed_task_team(&single, "s-manager", "t-epic")),
        Ok(Some(single_team))
    );
    assert_eq!(
        block_on(managed_task_team(&single, "s-manager", "t-leaf")),
        Ok(None)
    );
}

#[test]
fn seat_team_ends_a_cyclic_resume_chain() {
    // run-a resumed run-b, which names run-a again: the walk visits each run once, so the
    // original run-b's parent, E1's runbook, still comes first.
    let fixture = RecordedAdmission::with_epic();
    fixture.set_own_record(asdict(&leaf_team()));
    seat(&fixture, "s-cyclic", "run-a", "s-manager");
    fixture.edit(|state| {
        state.runs_by_session.insert(
            "s-cyclic".to_owned(),
            run("run-a", "s-manager", Some("run-b")),
        );
        state.runs_by_session.insert(
            "s-cyclic-launch".to_owned(),
            run("run-b", "s-caller", Some("run-a")),
        );
    });
    assert_eq!(
        block_on(seat_team(&fixture, "s-cyclic")),
        Ok(Some(leaf_team()))
    );
}

#[test]
fn seat_team_climbs_at_most_five_sessions_to_its_runbook() {
    // s-hop1 to s-hop4 are agent sessions below E1's runbook s-caller.
    let fixture = RecordedAdmission::base();
    fixture.set_own_record(asdict(&leaf_team()));
    fixture.edit(|state| {
        for (id, parent) in [
            ("s-hop0", "s-hop1"),
            ("s-hop1", "s-hop2"),
            ("s-hop2", "s-hop3"),
            ("s-hop3", "s-hop4"),
            ("s-hop4", "s-caller"),
            ("s-near", "s-hop1"),
            ("s-far", "s-hop0"),
        ] {
            let mut hop = session(id, "agent", &format!("ext-{id}"), Some(P1));
            hop.parent_session_id = Some(parent.to_owned());
            state.sessions.insert(id.to_owned(), hop);
        }
    });
    // From s-near the runbook is the fifth session checked; from s-far it would be the sixth.
    assert_eq!(
        block_on(seat_team(&fixture, "s-near")),
        Ok(Some(leaf_team()))
    );
    assert_eq!(block_on(seat_team(&fixture, "s-far")), Ok(None));
}

#[test]
fn managed_task_team_refuses_a_closed_leaf() {
    // The leaf's pod is still live, but the leaf closed: the open-descendants read no longer
    // lists it below the epic, so the manager does not reach the pod.
    let fixture = RecordedAdmission::with_epic();
    admitted(&fixture, "step-admit-7", &pod_binding());
    assert_eq!(
        block_on(managed_task_team(&fixture, "s-manager", "t-leaf")),
        Ok(Some(pod_binding()))
    );
    fixture.edit(|state| {
        state
            .tasks
            .get_mut("t-leaf")
            .expect("the base fixture holds the leaf")
            .closed = true;
        state.descendants.insert("t-epic".to_owned(), Vec::new());
    });
    assert_eq!(
        block_on(managed_task_team(&fixture, "s-manager", "t-leaf")),
        Ok(None)
    );
}
