//! Base-merge authority through the real driver over the hub store: a Bash `git merge` in a
//! capable session's registered task checkout on a node is admitted as a base-merge git step
//! only when every authority fact is proven from the hub rows and the node's checkouts.

use std::path::Path;
use std::sync::{Arc, Mutex};

use gobby_core::capabilities::MERGE_BASE_COMMITS;
use gobby_core::hook_ledger::EpochScope;
use gobby_workflows::definitions::StoredRule;
use gobby_workflows::engine::driver::{DriverInput, PassProject, RuleDriver};
use gobby_workflows::engine::native_driver::HubDriverStore;
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookEventType, SessionSource};
use gobby_workflows::seams::{
    CheckoutFacts, NodeCheckoutBackend, NodeGitResult, NodeReadError, NodeReply, NodeRequest,
    PathFact, PathKind,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::driver_cases::{Admission, Probe, event, input, note_row, subject_with_store};
use crate::lifecycle_rewrite::{Seams, subject};
use crate::step_state_fixtures::seed_step_fixture;
use crate::support::{fixture_pool, fixture_runtime, migrated_database};

const HOME: &str = "/synthetic/node";
const ROOT: &str = "/synthetic/node/task-checkout";
const MAIN: &str = "/synthetic/node/main-checkout";
const COMMON_DIR: &str = "/synthetic/node/main-checkout/.git\n";
/// The main checkout of OTHER_PROJECT on the node, on `fixture-other`.
const OTHER_MAIN: &str = "/synthetic/node/other-main-checkout";
const INTEGRATION_TIP: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER_TIP: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
const AGENT: &str = "fixture-merger";
/// The provider session id `driver_cases::event` carries.
const EXTERNAL_ID: &str = "fixture-provider-session";
/// The hub's own machine and the project `seed_step_fixture` seeds.
const HUB: Uuid = Uuid::from_u128(44);
const PROJECT: Uuid = Uuid::from_u128(45);
const NODE: Uuid = Uuid::from_u128(0x0b11_0001);
const TASK: Uuid = Uuid::from_u128(0x0b11_0002);
const DEFINITION: Uuid = Uuid::from_u128(0x0b11_0003);
const WORKTREE: Uuid = Uuid::from_u128(0x0b11_0004);
const RULE: Uuid = Uuid::from_u128(0x0b11_0005);
/// A project other than the admitted one, owning the task in a cross-project world.
const OTHER_PROJECT: Uuid = Uuid::from_u128(0x0b11_0006);

/// Where the worktree row for ROOT is registered, if anywhere.
#[derive(Clone, Copy)]
enum Registration {
    /// On the node, for the task.
    Node,
    /// The same path on the hub's own machine.
    Hub,
    /// On the node, with no task.
    NoTask,
    Unregistered,
}

/// One authority world. Each control differs from `PROVEN` in exactly one factor.
#[derive(Clone, Copy)]
struct Case {
    capability: bool,
    enabled: bool,
    agent_type: bool,
    registration: Registration,
    main_checkout: bool,
    detached: bool,
    common_dir_fails: bool,
    /// The task belongs to OTHER_PROJECT, whose node main checkout is OTHER_MAIN; the admitted
    /// project keeps its own main checkout at MAIN. The delivery merges `fixture-other`.
    cross_project: bool,
}

const PROVEN: Case = Case {
    capability: true,
    enabled: true,
    agent_type: true,
    registration: Registration::Node,
    main_checkout: true,
    detached: false,
    common_dir_fails: false,
    cross_project: false,
};

/// The node's two checkouts: the task checkout at ROOT, with no merge in progress and a clean
/// index, and the main checkout at MAIN on `fixture-integration`.
#[derive(Clone)]
struct Node {
    case: Case,
    /// Every git read, as (cwd, args).
    reads: Arc<Mutex<Vec<(String, String)>>>,
}

impl NodeCheckoutBackend for Node {
    fn read(&mut self, machine_id: Uuid, request: NodeRequest) -> Result<NodeReply, NodeReadError> {
        assert_eq!(machine_id, NODE, "only the delivering node is read");
        let (cwd, args) = match request {
            NodeRequest::Files { paths, .. } => {
                let files = paths
                    .into_iter()
                    .map(|path| {
                        let resolved = match path.strip_prefix("~/") {
                            Some(rest) => Path::new(HOME).join(rest),
                            None => Path::new(ROOT).join(&path),
                        };
                        let resolved = resolved.to_string_lossy().into_owned();
                        let root = if resolved.starts_with(MAIN) {
                            MAIN
                        } else {
                            ROOT
                        };
                        PathFact {
                            kind: if resolved == root {
                                PathKind::Dir
                            } else {
                                PathKind::File
                            },
                            path,
                            resolved,
                            checkout_root: Some(root.into()),
                            git_common_dir: None,
                            project_root: Some(root.into()),
                            project_id: Some(PROJECT.to_string()),
                            data: None,
                            truncated: false,
                        }
                    })
                    .collect();
                return Ok(NodeReply::Files(CheckoutFacts {
                    root: ROOT.into(),
                    project_id: PROJECT.to_string(),
                    home: HOME.into(),
                    temp_dir: "/synthetic/tmp".into(),
                    files,
                }));
            }
            NodeRequest::Git { cwd, args, .. } => (cwd, args),
        };
        let args: Vec<_> = args
            .iter()
            .map(|arg| arg.to_str().expect("fixture argument"))
            .collect();
        self.reads
            .lock()
            .expect("fixture reads")
            .push((cwd.clone(), args.join(" ")));
        let answer = match (cwd.as_str(), args.as_slice()) {
            (
                ROOT,
                [
                    "rev-parse",
                    "--verify",
                    "-q",
                    "fixture-integration^{commit}" | "refs/heads/fixture-integration^{commit}",
                ],
            ) => Some(INTEGRATION_TIP),
            (
                ROOT,
                [
                    "rev-parse",
                    "--verify",
                    "-q",
                    "fixture-other^{commit}" | "refs/heads/fixture-other^{commit}",
                ],
            ) => Some(OTHER_TIP),
            (ROOT, ["status", "--porcelain", "--untracked-files=no"]) => Some(""),
            (OTHER_MAIN, ["rev-parse", "--path-format=absolute", "--git-common-dir"]) => {
                Some("/synthetic/node/other-main-checkout/.git\n")
            }
            (OTHER_MAIN, ["symbolic-ref", "--quiet", "HEAD"]) => Some("refs/heads/fixture-other\n"),
            (MAIN, ["rev-parse", "--path-format=absolute", "--git-common-dir"]) => {
                (!self.case.common_dir_fails).then_some(COMMON_DIR)
            }
            (MAIN, ["symbolic-ref", "--quiet", "HEAD"]) => {
                (!self.case.detached).then_some("refs/heads/fixture-integration\n")
            }
            _ => None,
        };
        Ok(NodeReply::Git(NodeGitResult {
            exit_code: Some(i32::from(answer.is_none())),
            timed_out: false,
            stdout: answer.unwrap_or_default().as_bytes().to_vec(),
            stderr: String::new(),
            truncated: false,
        }))
    }
}

/// A non-blocking witness of the `base_merge_git_step` fact.
fn witness() -> StoredRule {
    StoredRule {
        id: RULE,
        name: "fixture-git-step".into(),
        definition: Some(json!({
            "event": "before_tool",
            "mandatory": true,
            "when": "base_merge_git_step",
            "effects": [{"type": "set_variable", "variable": "fixture_step", "value": true}],
        })),
        ..note_row()
    }
}

/// The definition body: valid under its row's name, with or without the merge capability.
fn definition(capability: bool) -> Value {
    let capabilities: Vec<&str> = if capability {
        vec![MERGE_BASE_COMMITS]
    } else {
        Vec::new()
    };
    json!({
        "prompts": {"agent": "synthetic"},
        "workflows": {"rule_selectors": {}},
        "capabilities": capabilities,
    })
}

/// Seed `case`'s hub rows in a fresh database and drive one node delivery of
/// `git merge fixture-integration` from ROOT: whether the witness saw the step admitted, and
/// every git read the node received. `None` when no test hub is configured.
fn admitted(session: Uuid, case: Case) -> Option<(bool, Vec<(String, String)>)> {
    let db = migrated_database()?;
    seed_step_fixture(db.url(), session);
    let pool = fixture_pool(db.url());
    fixture_runtime().block_on(async {
        let client = pool.get().await.expect("fixture client");
        client
            .execute(
                "INSERT INTO machines (id, hostname, owner_user_id)
                 SELECT $1::text::uuid, 'node-fixture', owner_user_id FROM machines
                 WHERE id = $2::text::uuid",
                &[&NODE.to_string(), &HUB.to_string()],
            )
            .await
            .expect("seed the node machine");
        // The session is the one the node's Claude delivery binds: its machine, source and
        // external id match the event.
        client
            .execute(
                "UPDATE sessions SET machine_id = $1::text::uuid, source = 'claude',
                    external_id = $2
                 WHERE id = $3::text::uuid",
                &[&NODE.to_string(), &EXTERNAL_ID, &session.to_string()],
            )
            .await
            .expect("bind the session to the node delivery");
        let task_project = if case.cross_project {
            client
                .execute(
                    "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'fixture-other')",
                    &[&OTHER_PROJECT.to_string()],
                )
                .await
                .expect("seed the other project");
            client
                .execute(
                    "INSERT INTO project_checkouts (machine_id, project_id, root_path)
                     VALUES ($1::text::uuid, $2::text::uuid, $3)",
                    &[&NODE.to_string(), &OTHER_PROJECT.to_string(), &OTHER_MAIN],
                )
                .await
                .expect("seed the other project's main checkout");
            OTHER_PROJECT
        } else {
            PROJECT
        };
        client
            .execute(
                "INSERT INTO tasks (id, project_id, title)
                 VALUES ($1::text::uuid, $2::text::uuid, 'base merge fixture')",
                &[&TASK.to_string(), &task_project.to_string()],
            )
            .await
            .expect("seed the task");
        client
            .execute(
                "INSERT INTO agent_definitions (id, project_id, name, enabled, definition_json, source)
                 VALUES ($1::text::uuid, $2::text::uuid, $3, $4, $5::text::jsonb, 'project')",
                &[
                    &DEFINITION.to_string(),
                    &PROJECT.to_string(),
                    &AGENT,
                    &case.enabled,
                    &definition(case.capability).to_string(),
                ],
            )
            .await
            .expect("seed the definition");
        if case.agent_type {
            client
                .execute(
                    "INSERT INTO session_variables (session_id, variables, updated_at)
                     VALUES ($1::text::uuid, $2::text::jsonb, CURRENT_TIMESTAMP)",
                    &[
                        &session.to_string(),
                        &json!({"_agent_type": AGENT}).to_string(),
                    ],
                )
                .await
                .expect("seed the agent type");
        }
        let registered = match case.registration {
            Registration::Node => Some((NODE, Some(TASK))),
            Registration::Hub => Some((HUB, Some(TASK))),
            Registration::NoTask => Some((NODE, None)),
            Registration::Unregistered => None,
        };
        if let Some((machine, task)) = registered {
            client
                .execute(
                    "INSERT INTO worktrees
                        (id, project_id, machine_id, task_id, branch_name, worktree_path, status)
                     VALUES ($1::text::uuid, $2::text::uuid, $3::text::uuid, $4::text::uuid,
                        'fixture-task', $5, 'active')",
                    &[
                        &WORKTREE.to_string(),
                        &task_project.to_string(),
                        &machine.to_string(),
                        &task.map(|task| task.to_string()),
                        &ROOT,
                    ],
                )
                .await
                .expect("seed the worktree");
        }
        if case.main_checkout {
            client
                .execute(
                    "INSERT INTO project_checkouts (machine_id, project_id, root_path)
                     VALUES ($1::text::uuid, $2::text::uuid, $3)",
                    &[&NODE.to_string(), &PROJECT.to_string(), &MAIN],
                )
                .await
                .expect("seed the main checkout");
        }
        drop(client);

        let backend = Node {
            case,
            reads: Arc::default(),
        };
        let reads = Arc::clone(&backend.reads);
        let probe = Arc::new(Probe::default());
        let driver = subject_with_store(
            vec![witness()],
            probe,
            Arc::new(subject(Seams::default())),
            HubDriverStore::new(&pool).with_machine_id(HUB),
        )
        .with_node_checkout(move || Box::new(backend.clone()));
        let branch = if case.cross_project {
            "fixture-other"
        } else {
            "fixture-integration"
        };
        let mut hook = event(SessionSource::Claude);
        hook.event_type = HookEventType::BeforeTool;
        hook.data = json!({
            "tool_name": "Bash",
            "tool_input": {"command": format!("git merge {branch}")},
        })
        .as_object()
        .cloned()
        .expect("fixture data object");
        hook.cwd = Some(ROOT.into());
        hook.machine_id = Some(NODE.to_string());
        let classes = ToolClassPolicy::default();
        let mut admission = Admission(0);
        let outcome = driver
            .evaluate(DriverInput {
                project: PassProject::Project(PROJECT),
                checkout_origin: EpochScope::Remote(NODE),
                ..input(&mut hook, Some(session), &classes, &mut admission)
            })
            .await
            .expect("completed fixture pass");
        let admitted = outcome.eager_changes.get("fixture_step") == Some(&json!(true));
        let reads = reads.lock().expect("fixture reads").clone();
        Some((admitted, reads))
    })
}

/// base_merge_commits.py:68-140 and hooks.py:622-649: a session whose enabled definition holds
/// the merge capability, merging the main checkout's branch into its task's registered
/// worktree on the delivering node, is admitted as a base-merge git step. Only the node's own
/// checkouts are read.
#[test]
fn isolated_capable_session_on_its_registered_node_checkout_admits_the_merge() {
    let Some((admitted, reads)) = admitted(Uuid::from_u128(0x0b11_0010), PROVEN) else {
        return;
    };
    assert!(
        admitted,
        "the proven merge is admitted; git reads: {reads:?}"
    );
    let foreign: Vec<_> = reads
        .iter()
        .filter(|(cwd, _)| cwd != ROOT && cwd != MAIN)
        .collect();
    assert!(
        foreign.is_empty(),
        "git reads outside the node's two checkouts: {foreign:?}"
    );
}

/// base_merge_commits.py:68-140 and hooks.py:622-649: a missing grant, an unregistered or
/// task-less worktree, a worktree registered on another machine, or an unresolvable main
/// checkout branch admits nothing.
#[test]
fn isolated_unprovable_base_merge_authority_is_not_admitted() {
    let cases = [
        (
            "definition without the capability",
            Case {
                capability: false,
                ..PROVEN
            },
        ),
        (
            "definition disabled",
            Case {
                enabled: false,
                ..PROVEN
            },
        ),
        (
            "no agent type",
            Case {
                agent_type: false,
                ..PROVEN
            },
        ),
        (
            "unregistered worktree",
            Case {
                registration: Registration::Unregistered,
                ..PROVEN
            },
        ),
        (
            "worktree path registered on the hub",
            Case {
                registration: Registration::Hub,
                ..PROVEN
            },
        ),
        (
            "worktree without a task",
            Case {
                registration: Registration::NoTask,
                ..PROVEN
            },
        ),
        (
            "no main checkout on the node",
            Case {
                main_checkout: false,
                ..PROVEN
            },
        ),
        (
            "main checkout detached",
            Case {
                detached: true,
                ..PROVEN
            },
        ),
        (
            "main checkout common dir unreadable",
            Case {
                common_dir_fails: true,
                ..PROVEN
            },
        ),
    ];
    let mut answers = Vec::new();
    for (index, (label, case)) in (0u128..).zip(cases) {
        let Some((admitted, _)) = admitted(Uuid::from_u128(0x0b11_0020 + index), case) else {
            return;
        };
        answers.push((label, admitted));
    }
    let expected: Vec<_> = cases.iter().map(|(label, _)| (*label, false)).collect();
    assert_eq!(answers, expected);
}

/// base_merge_commits.py:68-140: the main checkout is the one of the worktree's own task
/// project, whatever project the delivery was admitted under. A task of another project merges
/// that project's main branch, and only the task checkout and that project's main checkout are
/// read; the admitted project's main checkout never is.
#[test]
fn isolated_cross_project_task_merges_its_own_projects_main_branch() {
    let cross = Case {
        cross_project: true,
        ..PROVEN
    };
    let Some((admitted, reads)) = admitted(Uuid::from_u128(0x0b11_0030), cross) else {
        return;
    };
    assert!(
        admitted,
        "the other project's merge is admitted; git reads: {reads:?}"
    );
    let mut cwds: Vec<_> = reads.iter().map(|(cwd, _)| cwd.as_str()).collect();
    cwds.sort_unstable();
    cwds.dedup();
    assert_eq!(cwds, [OTHER_MAIN, ROOT], "git reads: {reads:?}");
}

/// base_merge_commits.py:68-140: the cross-project world still needs the capability.
#[test]
fn isolated_cross_project_merge_without_the_capability_is_not_admitted() {
    let cross = Case {
        capability: false,
        cross_project: true,
        ..PROVEN
    };
    let Some((admitted, reads)) = admitted(Uuid::from_u128(0x0b11_0031), cross) else {
        return;
    };
    assert!(
        !admitted,
        "no capability admits nothing; git reads: {reads:?}"
    );
}
