//! `update_task`'s declared-target check (RED 4039, task #26396).
//!
//! Oracle: `targets_not_found_for_request` (`tasks/_task_scope.py:190-247`), called by
//! `update_task` (`tasks/_crud.py:591-614`) after the task's own checks and before the write.
//! The grammar table's expectations are Python's own `collect_declared_task_targets` output for
//! the same inputs, and the first case's missing targets are its `find_targets_not_found` over
//! the same tree. A refusal writes nothing.

use std::fs;
use std::path::PathBuf;

use gobby_tasks::mcp::update_candidate_fragment;
use gobby_tasks::targets::declared_targets;

use super::*;

const PROJECT: &str = "d9100000-0000-4000-8000-000000000001";
const CALLER: &str = "d9100000-0000-4000-8000-000000000002";
const HOLDER: &str = "d9100000-0000-4000-8000-000000000003";
const FOREIGN: &str = "d9100000-0000-4000-8000-000000000004";
const AGENT: &str = "d9100000-0000-4000-8000-000000000005";
const PEER: &str = "d9100000-0000-4000-8000-000000000006";
const PEER_CALLER: &str = "d9100000-0000-4000-8000-000000000007";
const TASK: &str = "d9100000-0000-4000-8000-000000000011";
const CLAIMED: &str = "d9100000-0000-4000-8000-000000000012";
const FOREIGN_CLAIMED: &str = "d9100000-0000-4000-8000-000000000013";
const OTHER_MACHINE: &str = "30000000-0000-0000-0000-000000000009";

const STORED: &str = "Stored description";
const MISSING_DESCRIPTION: &str = "Targets: missing/one.md";

/// One declared-target case: Python's answer for a description and affected files.
struct Grammar {
    name: &'static str,
    description: Option<&'static str>,
    affected_files: Option<&'static [&'static str]>,
    expected: &'static [&'static str],
}

const GRAMMAR: &[Grammar] = &[
    Grammar {
        name: "header_inline",
        description: Some("Targets: `crates/a.rs`, docs/b.md"),
        affected_files: None,
        expected: &["crates/a.rs", "docs/b.md"],
    },
    Grammar {
        name: "header_case",
        description: Some("TARGET : src/x.py \u{2014} explained in words/slash"),
        affected_files: None,
        expected: &["src/x.py"],
    },
    Grammar {
        name: "continuation",
        description: Some(
            "Intro\nTargets:\n- `src/one.rs`\n- src/two.rs:12-30\n* tests/three.py::test_x\n\
             1. src/n.rs\n2) src/m.rs\nsee `docs/tick.md` here\nplain prose stops\n\
             - src/after.rs",
        ),
        affected_files: None,
        expected: &[
            "docs/tick.md",
            "src/m.rs",
            "src/n.rs",
            "src/one.rs",
            "src/two.rs",
            "tests/three.py",
        ],
    },
    Grammar {
        name: "stop_blank",
        description: Some("Targets: a/one.md\n\n- a/two.md"),
        affected_files: None,
        expected: &["a/one.md"],
    },
    Grammar {
        name: "stop_acceptance",
        description: Some("Targets: a/one.md\nacceptance: a/two.md"),
        affected_files: None,
        expected: &["a/one.md"],
    },
    Grammar {
        name: "stop_bold_acceptance",
        description: Some("Targets: a/one.md\n**Acceptance:**\n- a/two.md"),
        affected_files: None,
        expected: &["a/one.md"],
    },
    Grammar {
        name: "stop_consumers",
        description: Some("Targets: a/one.md\nConsumers unchanged: `a/two.md`"),
        affected_files: None,
        expected: &["a/one.md"],
    },
    Grammar {
        name: "consumers_lowercase_continues",
        description: Some("Targets: a/one.md\nconsumers unchanged: `a/two.md`"),
        affected_files: None,
        expected: &["a/one.md", "a/two.md"],
    },
    Grammar {
        name: "stop_heading",
        description: Some("Targets: a/one.md\n# a/two.md"),
        affected_files: None,
        expected: &["a/one.md"],
    },
    Grammar {
        name: "stop_kind",
        description: Some("Targets: a/one.md\n`kind: a/two.md`"),
        affected_files: None,
        expected: &["a/one.md"],
    },
    Grammar {
        name: "restart",
        description: Some("Targets: a/one.md\nprose\nTargets: a/two.md"),
        affected_files: None,
        expected: &["a/one.md", "a/two.md"],
    },
    Grammar {
        name: "rejects",
        description: Some(
            "Targets: /abs/path.md, ../up.md, has space/x.md, c:/win.md, .py, ., docs/ok/, \
             docs//double.md, ./dot/lead.md",
        ),
        affected_files: None,
        expected: &["docs/double.md", "docs/ok/", "dot/lead.md"],
    },
    Grammar {
        name: "backslash",
        description: Some("Targets: src\\win\\file.rs, `quoted/one.md`."),
        affected_files: None,
        expected: &["quoted/one.md", "src/win/file.rs"],
    },
    Grammar {
        name: "fenced_not_skipped",
        description: Some("```\nTargets: fenced/file.md\n```"),
        affected_files: None,
        expected: &["fenced/file.md"],
    },
    Grammar {
        name: "no_targets",
        description: Some("Plain description with src/a.rs and `b/c.md`"),
        affected_files: None,
        expected: &[],
    },
    Grammar {
        name: "affected_only",
        description: None,
        affected_files: Some(&[
            "./docs/x.md",
            " `src/y.rs` ",
            "dir/sub/",
            "/abs",
            "a/../b",
            "pkg/mod.py::Class",
            "src\\z.rs",
            "",
            "trail/",
            "'q/x.md'",
        ]),
        expected: &[
            "dir/sub/",
            "docs/x.md",
            "pkg/mod.py",
            "q/x.md",
            "src/y.rs",
            "src/z.rs",
            "trail/",
        ],
    },
    Grammar {
        name: "union",
        description: Some("Targets: shared/a.md, only/desc.md"),
        affected_files: Some(&["shared/a.md", "only/files.md"]),
        expected: &["only/desc.md", "only/files.md", "shared/a.md"],
    },
    Grammar {
        name: "empty_affected",
        description: None,
        affected_files: Some(&[]),
        expected: &[],
    },
];

#[test]
fn declared_targets_follow_pythons_grammar() {
    let mut mismatches = Vec::new();
    for case in GRAMMAR {
        let files: Option<Vec<String>> = case
            .affected_files
            .map(|files| files.iter().map(|file| (*file).to_owned()).collect());
        let found: Vec<String> = declared_targets(case.description, files.as_deref())
            .into_iter()
            .collect();
        if found != case.expected {
            mismatches.push(format!("{}: {found:?} != {:?}", case.name, case.expected));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// A temporary directory standing for a checkout or a worktree of [`PROJECT`], removed on drop.
struct Tree(PathBuf);

impl Tree {
    fn new() -> Result<Self> {
        let root =
            std::env::temp_dir().join(format!("gobby-task-targets-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root)?;
        Ok(Self(root))
    }

    fn text(&self) -> String {
        self.0.to_str().expect("utf-8 temp dir").to_owned()
    }

    fn file(&self, relative: &str) -> Result<()> {
        let path = self.0.join(relative);
        fs::create_dir_all(path.parent().expect("a file under the tree"))?;
        fs::write(path, "synthetic")?;
        Ok(())
    }

    /// Register this tree as the primary checkout of [`PROJECT`] on [`MACHINE`].
    async fn register_root(&self, client: &Client) -> Result<()> {
        client
            .execute(
                "INSERT INTO project_checkouts (machine_id, project_id, root_path)
                 VALUES ($1::text::uuid, $2::text::uuid, $3)",
                &[&MACHINE, &PROJECT, &self.text()],
            )
            .await?;
        Ok(())
    }

    /// Register this tree as an active worktree of [`PROJECT`] on [`MACHINE`].
    async fn register_worktree(&self, client: &Client) -> Result<()> {
        client
            .execute(
                "INSERT INTO worktrees (id, project_id, machine_id, worktree_path, status)
                 VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3, 'active')",
                &[&PROJECT, &MACHINE, &self.text()],
            )
            .await?;
        Ok(())
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The project and a peer, a second machine, their sessions (all unspawned terminals, which the
/// mutation policy passes, except [`AGENT`], a spawned seat with no definition) and three tasks:
/// [`TASK`] (#1, unclaimed), [`CLAIMED`] (#2, claimed by [`HOLDER`]) and [`FOREIGN_CLAIMED`]
/// (#3, claimed by [`FOREIGN`], whose session runs on [`OTHER_MACHINE`]).
async fn seed(client: &Client) -> Result<()> {
    seed_machine(client).await?;
    client
        .execute(
            "INSERT INTO machines (id, hostname, owner_user_id)
             SELECT $1::text::uuid, 'other', owner_user_id FROM machines WHERE id = $2::text::uuid",
            &[&OTHER_MACHINE, &MACHINE],
        )
        .await?;
    for (id, name) in [(PROJECT, "update-targets"), (PEER, "update-targets-peer")] {
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
                &[&id, &name],
            )
            .await?;
    }
    for (id, machine, project, seq, depth) in [
        (CALLER, MACHINE, PROJECT, 1, 0),
        (HOLDER, MACHINE, PROJECT, 2, 0),
        (FOREIGN, OTHER_MACHINE, PROJECT, 3, 0),
        (AGENT, MACHINE, PROJECT, 4, 1),
        (PEER_CALLER, MACHINE, PEER, 1, 0),
    ] {
        client
            .execute(
                "INSERT INTO sessions
                    (id, external_id, machine_id, source, project_id, status, seq_num, agent_depth)
                 VALUES ($1::text::uuid, $1, $2::text::uuid, 'codex', $3::text::uuid, 'active',
                         $4, $5)",
                &[&id, &machine, &project, &seq, &depth],
            )
            .await?;
    }
    for (id, seq, path, holder) in [
        (TASK, 1, "1", None),
        (CLAIMED, 2, "2", Some(HOLDER)),
        (FOREIGN_CLAIMED, 3, "3", Some(FOREIGN)),
    ] {
        client
            .execute(
                "INSERT INTO tasks
                    (id, project_id, title, description, seq_num, path_cache, claimed_by_session_id)
                 VALUES ($1::text::uuid, $2::text::uuid, 'targets fixture', $3, $4, $5,
                         $6::text::uuid)",
                &[&id, &PROJECT, &STORED, &seq, &path, &holder],
            )
            .await?;
    }
    Ok(())
}

async fn set_workspace(client: &Client, session: &str, workspace: &str) -> Result<()> {
    client
        .execute(
            "UPDATE sessions SET workspace_path = $2 WHERE id = $1::text::uuid",
            &[&session, &workspace],
        )
        .await?;
    Ok(())
}

fn targets_registry(url: &str) -> Result<ToolRegistry> {
    let evaluator: Arc<dyn ClosureEvaluator> = Vacated::new(true) as _;
    Ok(registry(vec![update_candidate_fragment(
        pool(url)?,
        MACHINE.parse()?,
        evaluator,
    )])?)
}

/// Call `update_task` as `session` in [`PROJECT`], or with no session and no caller.
async fn update(registry: &ToolRegistry, session: Option<&str>, arguments: Value) -> Result<Value> {
    let context = match session {
        Some(session) => session_context(session, PROJECT),
        None => ToolContext {
            project_id: Some(PROJECT.to_owned()),
            machine_id: Some(MACHINE.to_owned()),
            ..Default::default()
        },
    };
    Ok(registry
        .call(TASKS, "update_task", context, arguments)
        .await?)
}

async fn description(client: &Client, task: &str) -> Result<Option<String>> {
    Ok(client
        .query_one(
            "SELECT description FROM tasks WHERE id = $1::text::uuid",
            &[&task],
        )
        .await?
        .get(0))
}

async fn affected_files(client: &Client, task: &str) -> Result<Vec<String>> {
    Ok(client
        .query(
            "SELECT file_path FROM task_affected_files WHERE task_id = $1::text::uuid
             ORDER BY file_path",
            &[&task],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

/// Python's `checkout_unresolved` envelope (`tasks/_context.py:53-55`).
fn unresolved(error: &str) -> Value {
    json!({"success": false, "error": error, "error_type": "checkout_unresolved"})
}

#[test]
fn update_task_lists_declared_targets_missing_from_the_checkout() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        let root = Tree::new()?;
        root.file("present/file.md")?;
        root.file("present/dir/inner.txt")?;
        // Python's `Path.exists` follows the link, so a dangling one is missing.
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.0.join("nowhere.md"), root.0.join("dangling.md"))?;
        root.register_root(&client).await?;
        let registry = targets_registry(&url)?;
        // `present/file.md/` exists to Python: `pathlib` drops the trailing `/` before it stats.
        let described = "Targets: `present/file.md`, missing/one.md, present/dir/\n\
                         - present/file.md/\n- `dangling.md`\n- `missing/dir/`";
        assert_eq!(
            update(
                &registry,
                Some(CALLER),
                json!({
                    "task_id": "#1",
                    "description": described,
                    "affected_files": [
                        "missing/two.rs", "present/file.md", "missing/one.md", "present/dir"
                    ],
                }),
            )
            .await?,
            json!({"targets_not_found": [
                "dangling.md", "missing/dir/", "missing/one.md", "missing/two.rs"
            ]})
        );
        assert_eq!(
            description(&client, TASK).await?.as_deref(),
            Some(described)
        );
        assert_eq!(
            affected_files(&client, TASK).await?,
            [
                "missing/one.md",
                "missing/two.rs",
                "present/dir",
                "present/file.md"
            ]
        );
        Ok(())
    })
}

#[test]
fn update_task_answers_nothing_when_every_target_exists() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        let root = Tree::new()?;
        root.file("docs/present.md")?;
        root.register_root(&client).await?;
        let registry = targets_registry(&url)?;
        assert_eq!(
            update(
                &registry,
                Some(CALLER),
                json!({
                    "task_id": "#1",
                    "description": "Targets: docs/present.md, docs/",
                    "affected_files": ["docs/present.md"],
                }),
            )
            .await?,
            json!({})
        );
        assert_eq!(
            description(&client, TASK).await?.as_deref(),
            Some("Targets: docs/present.md, docs/")
        );
        Ok(())
    })
}

#[test]
fn update_task_judges_a_sessionless_call_against_this_machines_checkout() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        let root = Tree::new()?;
        root.register_root(&client).await?;
        let registry = targets_registry(&url)?;
        assert_eq!(
            update(
                &registry,
                None,
                json!({"task_id": TASK, "affected_files": ["sessionless/missing.rs"]}),
            )
            .await?,
            json!({"targets_not_found": ["sessionless/missing.rs"]})
        );
        assert_eq!(
            affected_files(&client, TASK).await?,
            ["sessionless/missing.rs"]
        );
        Ok(())
    })
}

#[test]
fn update_task_refuses_declared_targets_without_a_checkout_and_writes_nothing() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        let registry = targets_registry(&url)?;
        assert_eq!(
            update(
                &registry,
                Some(CALLER),
                json!({
                    "task_id": "#1",
                    "description": MISSING_DESCRIPTION,
                    "affected_files": ["missing/two.rs"],
                }),
            )
            .await?,
            unresolved(&format!(
                "no checkout for machine {MACHINE} project {PROJECT}"
            ))
        );
        assert_eq!(description(&client, TASK).await?.as_deref(), Some(STORED));
        assert!(affected_files(&client, TASK).await?.is_empty());
        Ok(())
    })
}

#[test]
fn update_task_checks_nothing_when_the_call_declares_no_targets() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        // A stored affected file is not part of the call, so no checkout is needed.
        client
            .execute(
                "INSERT INTO task_affected_files (task_id, file_path, annotation_source)
                 VALUES ($1::text::uuid, 'stored/missing.md', 'manual')",
                &[&TASK],
            )
            .await?;
        let registry = targets_registry(&url)?;
        assert_eq!(
            update(
                &registry,
                Some(CALLER),
                json!({"task_id": "#1", "description": "Plain words about src/a.rs"}),
            )
            .await?,
            json!({})
        );
        assert_eq!(
            description(&client, TASK).await?.as_deref(),
            Some("Plain words about src/a.rs")
        );
        assert_eq!(
            update(
                &registry,
                Some(CALLER),
                json!({"task_id": "#1", "affected_files": []}),
            )
            .await?,
            json!({})
        );
        assert!(affected_files(&client, TASK).await?.is_empty());
        Ok(())
    })
}

#[test]
fn update_task_judges_targets_in_the_callers_registered_overlay() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        let root = Tree::new()?;
        root.file("only/in-root.md")?;
        root.register_root(&client).await?;
        let overlay = Tree::new()?;
        overlay.file("only/in-overlay.md")?;
        set_workspace(&client, CALLER, &overlay.text()).await?;
        let registry = targets_registry(&url)?;
        let arguments = json!({
            "task_id": "#1",
            "affected_files": ["only/in-root.md", "only/in-overlay.md"],
        });
        assert_eq!(
            update(&registry, Some(CALLER), arguments.clone()).await?,
            unresolved(&format!(
                "overlay {} is not a registered worktree or clone for machine {MACHINE} \
                 project {PROJECT}",
                overlay.text()
            ))
        );
        assert!(affected_files(&client, TASK).await?.is_empty());
        overlay.register_worktree(&client).await?;
        assert_eq!(
            update(&registry, Some(CALLER), arguments).await?,
            json!({"targets_not_found": ["only/in-root.md"]})
        );
        Ok(())
    })
}

#[test]
fn update_task_takes_a_workspace_that_is_the_checkout_by_realpath() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        let root = Tree::new()?;
        root.file("docs/present.md")?;
        root.register_root(&client).await?;
        // On macOS the temp dir's canonical spelling differs from the registered one.
        let canonical = fs::canonicalize(&root.0)?;
        set_workspace(&client, CALLER, canonical.to_str().expect("utf-8 temp dir")).await?;
        let registry = targets_registry(&url)?;
        assert_eq!(
            update(
                &registry,
                Some(CALLER),
                json!({"task_id": "#1", "affected_files": ["docs/present.md", "docs/gone.md"]}),
            )
            .await?,
            json!({"targets_not_found": ["docs/gone.md"]})
        );
        Ok(())
    })
}

#[test]
fn update_task_judges_a_claimed_task_in_its_holders_checkout() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        // The caller has no workspace and would be judged against the root, which lacks the
        // holder's file and has one of its own that the holder's worktree lacks.
        let root = Tree::new()?;
        root.file("only/in-root.rs")?;
        root.register_root(&client).await?;
        let worktree = Tree::new()?;
        worktree.file("held/file.rs")?;
        worktree.register_worktree(&client).await?;
        set_workspace(&client, HOLDER, &worktree.text()).await?;
        let registry = targets_registry(&url)?;
        assert_eq!(
            update(
                &registry,
                Some(CALLER),
                json!({"task_id": "#2", "affected_files": ["held/file.rs", "only/in-root.rs"]}),
            )
            .await?,
            json!({"targets_not_found": ["only/in-root.rs"]})
        );
        assert_eq!(
            affected_files(&client, CLAIMED).await?,
            ["held/file.rs", "only/in-root.rs"]
        );
        Ok(())
    })
}

#[test]
fn update_task_judges_another_projects_task_against_that_projects_checkout() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        let root = Tree::new()?;
        root.file("docs/present.md")?;
        root.register_root(&client).await?;
        // The peer caller's workspace belongs to its own project, so Python ignores it.
        let workspace = Tree::new()?;
        set_workspace(&client, PEER_CALLER, &workspace.text()).await?;
        let registry = targets_registry(&url)?;
        assert_eq!(
            registry
                .call(
                    TASKS,
                    "update_task",
                    session_context(PEER_CALLER, PEER),
                    json!({
                        "task_id": TASK,
                        "affected_files": ["docs/present.md", "missing/peer.md"],
                    }),
                )
                .await?,
            json!({"targets_not_found": ["missing/peer.md"]})
        );
        assert_eq!(
            affected_files(&client, TASK).await?,
            ["docs/present.md", "missing/peer.md"]
        );
        Ok(())
    })
}

#[test]
fn update_task_checks_targets_before_the_stored_parent_rules() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        let registry = targets_registry(&url)?;
        let arguments = json!({
            "task_id": "#1",
            "affected_files": ["missing/one.md"],
            "parent_task_id": "#1",
        });
        // `_crud.py` answers the target check before storage refuses a task as its own parent.
        assert_eq!(
            update(&registry, Some(CALLER), arguments.clone()).await?,
            unresolved(&format!(
                "no checkout for machine {MACHINE} project {PROJECT}"
            ))
        );
        let root = Tree::new()?;
        root.register_root(&client).await?;
        assert_eq!(
            update(&registry, Some(CALLER), arguments).await?,
            json!({"error": "Cannot set a task as its own parent"})
        );
        assert!(affected_files(&client, TASK).await?.is_empty());
        Ok(())
    })
}

#[test]
fn update_task_answers_the_tasks_own_refusals_before_the_checkout() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        let registry = targets_registry(&url)?;
        assert_eq!(
            update(
                &registry,
                Some(AGENT),
                json!({"task_id": "#1", "description": MISSING_DESCRIPTION}),
            )
            .await?,
            json!({"error": "Task mutation requires an enabled, valid active definition."})
        );
        assert_eq!(
            update(
                &registry,
                Some(CALLER),
                json!({
                    "task_id": "#1",
                    "description": MISSING_DESCRIPTION,
                    "escalation_reason": "Synthetic reason",
                }),
            )
            .await?,
            json!({"error": "Cannot update escalation_reason for a task that is not escalated."})
        );
        let parent = update(
            &registry,
            Some(CALLER),
            json!({
                "task_id": "#1",
                "description": MISSING_DESCRIPTION,
                "parent_task_id": "#99",
            }),
        )
        .await?;
        assert!(
            parent["error"]
                .as_str()
                .is_some_and(|error| error.starts_with("Invalid parent_task_id '#99': ")),
            "{parent}"
        );
        assert_eq!(description(&client, TASK).await?.as_deref(), Some(STORED));
        Ok(())
    })
}

#[test]
fn update_task_refuses_a_session_on_another_machine_as_python_does() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        let root = Tree::new()?;
        root.register_root(&client).await?;
        let registry = targets_registry(&url)?;
        let mismatch = json!({
            "success": false,
            "error": format!(
                "Project_checkout {PROJECT} belongs to machine {OTHER_MACHINE}, \
                 not current machine {MACHINE}"
            ),
            "error_code": "machine_ownership_mismatch",
            "resource_kind": "project_checkout",
            "resource_id": PROJECT,
            "owner_machine_id": OTHER_MACHINE,
            "current_machine_id": MACHINE,
        });
        // The calling session runs on another machine.
        assert_eq!(
            update(
                &registry,
                Some(FOREIGN),
                json!({"task_id": "#1", "description": MISSING_DESCRIPTION}),
            )
            .await?,
            mismatch
        );
        assert_eq!(description(&client, TASK).await?.as_deref(), Some(STORED));
        // A local caller updating a task whose holder runs on another machine.
        assert_eq!(
            update(
                &registry,
                Some(CALLER),
                json!({"task_id": "#3", "description": MISSING_DESCRIPTION}),
            )
            .await?,
            mismatch
        );
        assert_eq!(
            description(&client, FOREIGN_CLAIMED).await?.as_deref(),
            Some(STORED)
        );
        Ok(())
    })
}
