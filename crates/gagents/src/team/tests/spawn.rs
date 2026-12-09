//! Spawn scope, epic and leaf naming, and pod authority reds.

use serde_json::{Value, json};

use super::fixtures::{
    E1, E5, E7, E8, E9, MAIN, MAIN_BRANCH, P1, P2, ScopedSpawn, State, asdict, epic_binding,
    execution, leaf_binding, pod_binding, tree,
};
use super::{Bound, Change, block_on, code_of, refused};
use crate::team::TeamRefusalCode as Code;
use crate::team::records::{DefinitionRead, SeatTarget, TeamBinding};
use crate::team::scope::{SpawnCaller, check_team_spawn, pod_parent, pod_relaunch};
use crate::team::tree::{epic_names, leaf_names, title_slug};
use crate::team::{TeamError, TeamRefusal};

const UNREADABLE: &str = "team binding cannot be read";
const FIXED: &str =
    "team seats join the admitted tree; they cannot create a branch, worktree or clone";

fn caller() -> SpawnCaller {
    SpawnCaller {
        session_id: "s-caller".to_owned(),
        external_id: format!("pipeline-{E1}"),
        project_id: Some("p1".to_owned()),
        machine_id: Some("m1".to_owned()),
    }
}

fn bound_team() -> TeamBinding {
    leaf_binding(E1, "wt-1", "task-101", "/trees/t1")
}

/// E1 has admitted `team` and its tree wt-1 is live.
fn bound(team: Value) -> ScopedSpawn {
    let fixture = ScopedSpawn::base();
    fixture.set_own_record(team);
    fixture.add_tree(tree("wt-1", "t-leaf", "task-101", "/trees/t1"));
    fixture.add_tree(tree("wt-2", "t-other", "task-102", "/trees/t2"));
    fixture
}

fn in_tree() -> SeatTarget {
    SeatTarget {
        worktree_id: Some("wt-1".to_owned()),
        ..SeatTarget::default()
    }
}

fn spawn(fixture: &ScopedSpawn, target: &SeatTarget) -> Result<(), TeamError> {
    block_on(check_team_spawn(fixture, &caller(), target))
}

type SpawnCase = (&'static str, fn(&mut State, &mut SpawnCaller));

#[test]
fn check_team_spawn_refuses_unreadable_binding() {
    let cases: [SpawnCase; 6] = [
        ("caller has no project", |_, caller| {
            caller.project_id = None
        }),
        ("external id has no pipeline prefix", |_, caller| {
            caller.external_id = format!("run-{E1}")
        }),
        ("execution in another project", |state, _| {
            state
                .executions
                .values_mut()
                .for_each(|run| run.project_id = P2.to_owned());
        }),
        ("execution missing", |state, _| state.executions.clear()),
        ("definition missing", |state, _| {
            state
                .executions
                .values_mut()
                .for_each(|run| run.definition = DefinitionRead::Missing);
        }),
        ("definition unparseable", |state, _| {
            state
                .executions
                .values_mut()
                .for_each(|run| run.definition = DefinitionRead::Unparseable);
        }),
    ];
    let target = SeatTarget {
        task_id: Some("t-leaf".to_owned()),
        project_path: Some("/trees/t1".to_owned()),
        main_checkout: true,
        ..in_tree()
    };
    for (name, case) in cases {
        let fixture = bound(asdict(&bound_team()));
        let mut spawner = caller();
        fixture.edit(|state| case(state, &mut spawner));
        let result = block_on(check_team_spawn(&fixture, &spawner, &target));
        assert_eq!(
            result,
            refused(Code::TeamBindingUnreadable, UNREADABLE),
            "{name}"
        );
        for probe in [
            "task",
            "resolve_task_ref",
            "resolve_tree_ref",
            "main_checkout_root",
            "resolve_path",
        ] {
            assert_eq!(fixture.reads(probe), 0, "{name} probed {probe}");
        }
        assert!(fixture.writes().is_empty(), "{name}");
    }
}

#[test]
fn check_team_spawn_passes_no_admit_step_and_main_checkout() {
    // A runbook that declares no admit step admits no team: any target passes.
    let fixture = ScopedSpawn::base();
    fixture.edit(|state| {
        state.executions.values_mut().for_each(|run| {
            run.definition = DefinitionRead::Parsed {
                declares_admit_step: false,
            };
        });
    });
    let escape = SeatTarget {
        branch_name: Some("feature".to_owned()),
        ..SeatTarget::default()
    };
    assert_eq!(spawn(&fixture, &escape), Ok(()));

    let main = SeatTarget {
        main_checkout: true,
        project_path: Some("/repo/main/".to_owned()),
        ..SeatTarget::default()
    };
    let fixture = bound(asdict(&bound_team()));
    fixture.edit(|state| {
        state
            .resolved
            .insert("/repo/main/".to_owned(), MAIN.to_owned());
    });
    assert_eq!(spawn(&fixture, &main), Ok(()));
    assert_eq!(fixture.reads("main_checkout_root"), 1);
    assert!(
        fixture
            .trace()
            .contains(&"read:main_checkout_root p1 m1".to_owned())
    );

    // The checkout owner's refusal, for a missing machine or checkout, passes through unchanged.
    let fixture = bound(asdict(&bound_team()));
    let missing = TeamError::Refused(TeamRefusal::new(
        Code::MainCheckoutUnavailable,
        "no machine context for the main checkout",
    ));
    fixture.edit(|state| state.root = Err(missing.clone()));
    let machineless = SpawnCaller {
        machine_id: None,
        ..caller()
    };
    assert_eq!(
        block_on(check_team_spawn(&fixture, &machineless, &main)),
        Err(missing)
    );
    assert!(
        fixture
            .trace()
            .contains(&"read:main_checkout_root p1 -".to_owned())
    );

    let mismatch = refused(
        Code::TeamTreeMismatch,
        "this seat must use the main checkout",
    );
    for target in [
        SeatTarget {
            worktree_id: Some("wt-1".to_owned()),
            ..main.clone()
        },
        SeatTarget {
            project_path: None,
            ..main.clone()
        },
        SeatTarget {
            project_path: Some("/repo/other".to_owned()),
            ..main.clone()
        },
    ] {
        let fixture = bound(asdict(&bound_team()));
        assert_eq!(spawn(&fixture, &target), mismatch, "{target:?}");
    }
}

#[test]
fn check_team_spawn_refuses_each_scope_escape() {
    let incomplete = refused(
        Code::TeamAdmissionIncomplete,
        format!("execution {E1} launches team seats before its admission completed"),
    );
    let intent = json!({ "team_id": E1, "task_id": "t-leaf", "project_id": "p1", "branch": "task-101", "base_branch": MAIN_BRANCH });
    assert_eq!(spawn(&bound(intent), &in_tree()), incomplete);
    assert_eq!(spawn(&bound(Value::Null), &in_tree()), incomplete);

    let fixture = bound(asdict(&bound_team()));
    fixture.edit(|state| state.tasks.values_mut().for_each(|task| task.closed = true));
    assert_eq!(
        spawn(&fixture, &in_tree()),
        refused(
            Code::TeamClosed,
            format!("team {E1} collapsed when task t-leaf closed")
        )
    );

    let fixed = [
        SeatTarget {
            checkout_mode: Some("worktree".to_owned()),
            ..in_tree()
        },
        SeatTarget {
            checkout_mode: Some("clone".to_owned()),
            ..in_tree()
        },
        SeatTarget {
            branch_name: Some("feature".to_owned()),
            ..in_tree()
        },
        SeatTarget {
            base_branch: Some("main".to_owned()),
            ..in_tree()
        },
        SeatTarget {
            clone_id: Some("clone-1".to_owned()),
            ..in_tree()
        },
    ];
    for target in fixed {
        assert_eq!(
            spawn(&bound(asdict(&bound_team())), &target),
            refused(Code::TeamTreeFixed, FIXED),
            "{target:?}"
        );
    }

    let task_mismatch = refused(
        Code::TeamTaskMismatch,
        format!("team {E1} is bound to task t-leaf"),
    );
    let fixture = bound(asdict(&bound_team()));
    fixture.edit(|state| {
        state.tasks.insert(
            "t-other".to_owned(),
            super::fixtures::task("t-other", "p1", 102, "Other", "task"),
        );
        state
            .task_refs
            .insert("#101".to_owned(), "t-leaf".to_owned());
        state
            .tree_refs
            .insert("tree-short".to_owned(), "wt-1".to_owned());
        state
            .resolved
            .insert("/trees/t1/".to_owned(), "/trees/t1".to_owned());
    });
    for task_ref in ["t-other", ""] {
        let target = SeatTarget {
            task_id: Some(task_ref.to_owned()),
            ..in_tree()
        };
        assert_eq!(spawn(&fixture, &target), task_mismatch, "task {task_ref:?}");
    }
    // The task check comes before the main checkout's, which then reads no checkout root.
    let main_elsewhere = SeatTarget {
        task_id: Some("t-other".to_owned()),
        main_checkout: true,
        project_path: Some(MAIN.to_owned()),
        ..SeatTarget::default()
    };
    assert_eq!(spawn(&fixture, &main_elsewhere), task_mismatch);
    assert_eq!(fixture.reads("main_checkout_root"), 0);
    assert_eq!(
        spawn(&fixture, &SeatTarget::default()),
        refused(
            Code::TeamTreeRequired,
            "team seats name the team tree wt-1 by worktree_id or project_path"
        )
    );
    let in_other_tree = refused(
        Code::TeamTreeMismatch,
        format!("team {E1} works in tree wt-1"),
    );
    for tree_ref in ["wt-2", "unknown-tree"] {
        let target = SeatTarget {
            worktree_id: Some(tree_ref.to_owned()),
            ..SeatTarget::default()
        };
        assert_eq!(spawn(&fixture, &target), in_other_tree, "tree {tree_ref}");
    }
    // The tree id is checked before the path.
    let both_elsewhere = SeatTarget {
        worktree_id: Some("wt-2".to_owned()),
        project_path: Some("/trees/t2".to_owned()),
        ..SeatTarget::default()
    };
    assert_eq!(spawn(&fixture, &both_elsewhere), in_other_tree);
    let elsewhere = SeatTarget {
        project_path: Some("/trees/t2".to_owned()),
        ..SeatTarget::default()
    };
    assert_eq!(
        spawn(&fixture, &elsewhere),
        refused(
            Code::TeamTreeMismatch,
            format!("team {E1} works in /trees/t1")
        )
    );

    // Falsy Python options and the team's own tree, by id, reference or path, pass.
    let passing = [
        SeatTarget {
            checkout_mode: Some("none".to_owned()),
            branch_name: Some(String::new()),
            ..in_tree()
        },
        SeatTarget {
            task_id: Some("#101".to_owned()),
            ..in_tree()
        },
        SeatTarget {
            worktree_id: Some("tree-short".to_owned()),
            ..SeatTarget::default()
        },
        SeatTarget {
            project_path: Some("/trees/t1/".to_owned()),
            ..in_tree()
        },
    ];
    for target in passing {
        assert_eq!(spawn(&fixture, &target), Ok(()), "{target:?}");
    }

    // A record with a null tree path refuses any project path.
    let mut pathless = asdict(&bound_team());
    pathless["worktree_path"] = Value::Null;
    let target = SeatTarget {
        project_path: Some("/trees/t1".to_owned()),
        ..SeatTarget::default()
    };
    let result = spawn(&bound(pathless), &target);
    assert_eq!(code_of(&result), Some(Code::TeamTreeMismatch), "{result:?}");

    // A treeless team has no tree id; an unresolvable reference is no identity and refuses.
    let mut treeless = asdict(&TeamBinding {
        branch: MAIN_BRANCH.to_owned(),
        worktree_id: None,
        worktree_path: Some(MAIN.to_owned()),
        ..bound_team()
    });
    treeless["checkout_mode"] = json!("none");
    let fixture = bound(treeless);
    let unresolved = SeatTarget {
        worktree_id: Some("unknown-tree".to_owned()),
        ..SeatTarget::default()
    };
    assert_eq!(
        spawn(&fixture, &unresolved),
        refused(
            Code::TeamTreeMismatch,
            format!("team {E1} works in tree None")
        )
    );
    let at_main = SeatTarget {
        project_path: Some(MAIN.to_owned()),
        ..SeatTarget::default()
    };
    assert_eq!(spawn(&fixture, &at_main), Ok(()));
}

/// Recorded from Python's `title_slug`, `epic_names` and `leaf_names` with epic 4242 and leaf
/// 4243: (title, slug, epic directory, leaf directory).
const NAMING: [(&str, &str, &str, &str); 17] = [
    ("", "", "wt-epic-4242", "wt-epic-4242-4243"),
    ("!!! ???", "", "wt-epic-4242", "wt-epic-4242-4243"),
    (
        "Fix the Login Bug",
        "fix-the-login-bug",
        "wt-epic-4242-fix-the-login-bug",
        "wt-epic-4242-4243-fix-the-login-bug",
    ),
    (
        "  Leading  spaces -- and--hyphens  ",
        "leading-spaces-and-hyphens",
        "wt-epic-4242-leading-spaces-and-hyphens",
        "wt-epic-4242-4243-leading-spaces-and-hyphens",
    ),
    (
        "MiXeD CaSe 123",
        "mixed-case-123",
        "wt-epic-4242-mixed-case-123",
        "wt-epic-4242-4243-mixed-case-123",
    ),
    (
        "Title with_underscore/slash:colon.dot",
        "title-withunderscoreslashcolondot",
        "wt-epic-4242-title-withunderscoreslashcolondot",
        "wt-epic-4242-4243-title-withunderscoreslashcolondot",
    ),
    (
        "\u{dc}n\u{ef}c\u{f6}d\u{e9} T\u{ef}tl\u{e9}",
        "\u{fc}n\u{ef}c\u{f6}d\u{e9}-t\u{ef}tl\u{e9}",
        "wt-epic-4242-\u{fc}n\u{ef}c\u{f6}d\u{e9}-t\u{ef}tl\u{e9}",
        "wt-epic-4242-4243-\u{fc}n\u{ef}c\u{f6}d\u{e9}-t\u{ef}tl\u{e9}",
    ),
    (
        "\u{65e5}\u{672c}\u{8a9e}\u{306e}\u{30bf}\u{30a4}\u{30c8}\u{30eb}",
        "\u{65e5}\u{672c}\u{8a9e}\u{306e}\u{30bf}\u{30a4}\u{30c8}\u{30eb}",
        "wt-epic-4242-\u{65e5}\u{672c}\u{8a9e}\u{306e}\u{30bf}\u{30a4}\u{30c8}\u{30eb}",
        "wt-epic-4242-4243-\u{65e5}\u{672c}\u{8a9e}\u{306e}\u{30bf}\u{30a4}\u{30c8}\u{30eb}",
    ),
    (
        "\u{939}\u{93f}\u{928}\u{94d}\u{926}\u{940} \u{936}\u{940}\u{930}\u{94d}\u{937}\u{915}",
        "\u{939}\u{928}\u{926}-\u{936}\u{930}\u{937}\u{915}",
        "wt-epic-4242-\u{939}\u{928}\u{926}-\u{936}\u{930}\u{937}\u{915}",
        "wt-epic-4242-4243-\u{939}\u{928}\u{926}-\u{936}\u{930}\u{937}\u{915}",
    ),
    (
        "e\u{301}clair cafe\u{301}",
        "eclair-cafe",
        "wt-epic-4242-eclair-cafe",
        "wt-epic-4242-4243-eclair-cafe",
    ),
    (
        "\u{130}stanbul",
        "istanbul",
        "wt-epic-4242-istanbul",
        "wt-epic-4242-4243-istanbul",
    ),
    (
        "x\u{b2}\u{b3} \u{bd} \u{2460} \u{216b}",
        "x\u{b2}\u{b3}-\u{bd}-\u{2460}-\u{217b}",
        "wt-epic-4242-x\u{b2}\u{b3}-\u{bd}-\u{2460}-\u{217b}",
        "wt-epic-4242-4243-x\u{b2}\u{b3}-\u{bd}-\u{2460}-\u{217b}",
    ),
    (
        "tab\there\u{a0}nbsp\u{2003}emspace",
        "tabherenbspemspace",
        "wt-epic-4242-tabherenbspemspace",
        "wt-epic-4242-4243-tabherenbspemspace",
    ),
    (
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa bcd",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "wt-epic-4242-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "wt-epic-4242-4243-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    ),
    (
        "abcdefghijabcdefghijabcdefghijabcdefghi-tail",
        "abcdefghijabcdefghijabcdefghijabcdefghi",
        "wt-epic-4242-abcdefghijabcdefghijabcdefghijabcdefghi",
        "wt-epic-4242-4243-abcdefghijabcdefghijabcdefghijabcdefghi",
    ),
    (
        "\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}",
        "\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}",
        "wt-epic-4242-\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}",
        "wt-epic-4242-4243-\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}",
    ),
    (
        "\u{939}\u{93f}\u{939}\u{93f}\u{939}\u{93f}\u{939}\u{93f}\u{939}\u{93f}\u{939}\u{93f}\u{939}\u{93f}\u{939}\u{93f}\u{939}\u{93f}\u{939}\u{93f}\u{939}\u{93f}\u{939}\u{93f}\u{939}\u{93f}\u{939}\u{93f}\u{939}\u{93f}\u{939}\u{93f}\u{939}\u{93f}\u{939}\u{93f}\u{939}\u{93f}\u{939}\u{93f}\u{939}\u{93f}\u{939}\u{93f}\u{939}\u{93f}\u{939}\u{93f}\u{939}\u{93f}",
        "\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}",
        "wt-epic-4242-\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}",
        "wt-epic-4242-4243-\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}\u{939}",
    ),
];

#[test]
fn epic_and_leaf_names_match_python() {
    for (title, slug, epic_dir, leaf_dir) in NAMING {
        assert_eq!(title_slug(title), slug, "slug of {title:?}");
        assert_eq!(
            epic_names(4242, title),
            ("epic/4242/main".to_owned(), epic_dir.to_owned()),
            "{title:?}"
        );
        assert_eq!(
            leaf_names(4242, 4243, title),
            ("epic/4242/4243".to_owned(), leaf_dir.to_owned()),
            "{title:?}"
        );
        assert!(slug.chars().count() <= 40, "{slug:?}");
    }
}

type PodCase = (&'static str, fn(&mut State));

/// The epic fixture with E7 admitted as t-leaf's pod.
fn with_pod() -> ScopedSpawn {
    let fixture = ScopedSpawn::with_epic();
    fixture.add_step(
        "step-admit-7",
        E7,
        json!({ "team": asdict(&pod_binding()) }),
    );
    fixture
}

#[test]
fn readmit_and_pod_scope_match_python() {
    let fixture = ScopedSpawn::with_epic();
    assert_eq!(
        block_on(pod_parent(&fixture, "s-manager", "t-leaf", E9)),
        Ok(epic_binding())
    );

    let invalid = refused(
        Code::PodParentInvalid,
        "only the parent team's declared coordinator admits a leaf team",
    );
    assert_eq!(
        block_on(pod_parent(&fixture, "s-manager", "t-leaf", E8)),
        invalid.clone()
    );
    assert_eq!(
        block_on(pod_parent(&fixture, "s-stranger", "t-leaf", E9)),
        invalid.clone()
    );
    let refusals: [PodCase; 8] = [
        ("epic team not in epic mode", |state| {
            for row in state.steps.values_mut() {
                row.output_json = row
                    .output_json
                    .as_ref()
                    .map(|text| text.replace("\"mode\":\"epic\"", "\"mode\":\"single\""));
            }
        }),
        ("epic tree not live", |state| {
            state.trees.values_mut().for_each(|tree| tree.live = false)
        }),
        ("manager not declared", |state| state.managers.clear()),
        ("manager run bound elsewhere", |state| {
            state
                .runs_by_session
                .values_mut()
                .for_each(|run| run.task_id = Some("t-other".to_owned()));
        }),
        ("manager has no run", |state| state.runs_by_session.clear()),
        ("leaf has children", |state| {
            state.with_children.insert("t-leaf".to_owned());
        }),
        ("leaf not below the epic", |state| state.descendants.clear()),
        ("leaf is an epic", |state| {
            state
                .descendants
                .values_mut()
                .flatten()
                .for_each(|leaf| leaf.task_type = "epic".to_owned());
        }),
    ];
    for (name, case) in refusals {
        let fixture = ScopedSpawn::with_epic();
        fixture.edit(case);
        assert_eq!(
            block_on(pod_parent(&fixture, "s-manager", "t-leaf", E9)),
            invalid,
            "{name}"
        );
    }

    // A later live team on the epic task supersedes the caller's epic team.
    let fixture = ScopedSpawn::with_epic();
    fixture.edit(|state| {
        state.executions.insert(
            E8.to_owned(),
            execution(
                E8,
                P1,
                DefinitionRead::Parsed {
                    declares_admit_step: true,
                },
            ),
        );
    });
    let later = TeamBinding {
        team_id: E8.to_owned(),
        ..epic_binding()
    };
    // Row ids order admission; this one sorts after the epic team's step-admit-9.
    fixture.add_step("step-admit-98", E8, json!({ "team": asdict(&later) }));
    assert_eq!(
        block_on(pod_parent(&fixture, "s-manager", "t-leaf", E9)),
        invalid
    );

    let leaf_states: [(Change, Bound); 3] = [
        (
            |state| {
                state
                    .tasks
                    .values_mut()
                    .filter(|task| task.id == "t-epic")
                    .for_each(|task| task.escalated = true)
            },
            refused(
                Code::TeamHeld,
                "the epic is held; resume after its hold is lifted",
            ),
        ),
        (
            |state| {
                state
                    .tasks
                    .values_mut()
                    .filter(|task| task.id == "t-leaf")
                    .for_each(|task| task.claimed_by_session_id = Some("s-dev".to_owned()))
            },
            refused(
                Code::PodLeafClaimed,
                "release the leaf claim before admitting its pod",
            ),
        ),
        (
            |state| {
                state
                    .tasks
                    .values_mut()
                    .filter(|task| task.id == "t-leaf")
                    .for_each(|task| task.blocked = true)
            },
            refused(
                Code::PodLeafBlocked,
                "resolve the leaf's dependencies first",
            ),
        ),
    ];
    for (change, expected) in leaf_states {
        let fixture = ScopedSpawn::with_epic();
        fixture.edit(change);
        assert_eq!(
            block_on(pod_parent(&fixture, "s-manager", "t-leaf", E9)),
            expected
        );
    }

    // A relaunch checks only the epic's authority: a claimed, blocked leaf still relaunches.
    let fixture = with_pod();
    fixture.edit(|state| {
        for task in state.tasks.values_mut().filter(|task| task.id == "t-leaf") {
            task.claimed_by_session_id = Some("s-dev".to_owned());
            task.blocked = true;
        }
    });
    let braced = format!("{{{}}}", E7.to_uppercase());
    for (team_id, parent_id) in [(E7, Some(E9)), (E7, None), (braced.as_str(), None)] {
        let result = block_on(pod_relaunch(
            &fixture,
            "s-manager",
            "t-leaf",
            team_id,
            parent_id,
        ));
        assert_eq!(result, Ok(pod_binding()), "{team_id} under {parent_id:?}");
    }

    let fixture = with_pod();
    let relaunch = |team_id: &str, task_id: &str, parent_id: Option<&str>| {
        block_on(pod_relaunch(
            &fixture,
            "s-manager",
            task_id,
            team_id,
            parent_id,
        ))
    };
    assert_eq!(
        relaunch("nope", "t-leaf", None),
        refused(Code::TeamMissing, "team nope is not admitted")
    );
    assert_eq!(
        relaunch(E5, "t-leaf", None),
        refused(Code::TeamMissing, format!("team {E5} is not admitted"))
    );
    assert_eq!(
        code_of(&relaunch(E9, "t-epic", None)),
        Some(Code::TeamNotPod)
    );
    assert_eq!(
        relaunch(E7, "t-leaf", Some(E8)),
        refused(
            Code::PodParentMismatch,
            format!("team {E7} is not a pod of epic team {E8}; pass team_id alone")
        )
    );
    assert_eq!(
        relaunch(E7, "t-other", None),
        refused(
            Code::TeamTaskMismatch,
            format!("team {E7} is not admitted for task t-other")
        )
    );

    let fixture = with_pod();
    fixture.edit(|state| state.managers.clear());
    assert_eq!(
        block_on(pod_relaunch(&fixture, "s-manager", "t-leaf", E7, None)),
        refused(
            Code::PodParentInvalid,
            "only the parent team's declared coordinator admits a leaf team; to relaunch an admitted pod, pass team_id alone"
        )
    );
    let fixture = with_pod();
    fixture.edit(|state| {
        state
            .tasks
            .values_mut()
            .filter(|task| task.id == "t-epic")
            .for_each(|task| task.escalated = true)
    });
    assert_eq!(
        block_on(pod_relaunch(&fixture, "s-manager", "t-leaf", E7, None)),
        refused(
            Code::TeamHeld,
            "the epic is held; resume after its hold is lifted"
        )
    );
}
