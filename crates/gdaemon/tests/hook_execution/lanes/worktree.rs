//! Rows for the worktree lane; its lane pair adds them.
//!
//! Every row runs a Claude WorktreeCreate or WorktreeRemove delivery through the production door
//! with the lane the door builds itself, then reads both the rendered answer and what is on disk
//! and in the hub's rows, because a remove answers allow whatever it did.
//!
//! The door runs on a multi-thread runtime in production, and the lane blocks its own worker for
//! registry and Cargo work, so these rows run the door on one too. Code indexing is stored off,
//! so no `gcode` runs. Each repository names its own hooks folder, so the host's Git hooks
//! never run inside a row.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use gobby_core::git_child::{GitExit, run_git};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_daemon::front_door::hook_execution::HookExecution;
use gobby_daemon::nodes::agents::sandbox::checkout_component;
use gobby_ingress::adapter_execution::{AdapterExecution, AdapterExecutionError, AdapterOutcome};
use gobby_workflows::event::{HookDecision, HookResponse};
use serde_json::{Map, Value, json};

use crate::hook_execution::{
    Delivery, EXTERNAL, HUB, Hub, NODE, PROJECT, Parts, Recorder, SESSION, allow, binding, claims,
    claude_render_for, node, unverified,
};

const BRANCH: &str = "feat/x";
const OTHER: &str = "22222222-3333-4444-8555-777777777771";

type Outcome = Result<AdapterOutcome, AdapterExecutionError>;

/// A hub with a registered Git checkout of PROJECT and the production door over it.
struct World {
    hub: Hub,
    /// The project checkout, links resolved, as `project_checkouts` holds it.
    root: PathBuf,
    /// The commit `main` points at: the base every create selects.
    head: String,
    door: HookExecution,
}

impl World {
    fn new() -> Result<Self> {
        Self::with_indexing("false")
    }

    /// A world whose stored `code_index.enabled` is `indexing`.
    fn with_indexing(indexing: &str) -> Result<Self> {
        let hub = Hub::new(Some(HUB))?;
        hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
        let root = Path::new(&hub.project_dir).canonicalize()?;
        // An empty template folder the fixture owns, so no configured init template fills the
        // hooks folder; the fixture then owns that folder too, created empty.
        let template = hub.home.join("git-template");
        std::fs::create_dir(&template)?;
        let template = format!("--template={}", path_text(&template)?);
        git(&root, &["init", &template, "-b", "main"])?;
        let hooks = root.join(".git/hooks");
        std::fs::create_dir(&hooks)?;
        git(&root, &["config", "core.hooksPath", path_text(&hooks)?])?;
        git(&root, &["commit", "--allow-empty", "-m", "base"])?;
        let head = git(&root, &["rev-parse", "HEAD"])?;
        let mut admin = connect_readwrite_without_grant(hub.database.url())?;
        admin.execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path)
             VALUES ($1::text::uuid, $2::text::uuid, $3)",
            &[&HUB, &PROJECT, &path_text(&root)?],
        )?;
        admin.execute(
            "INSERT INTO config_store (key, value) VALUES ('code_index.enabled', $1)",
            &[&indexing],
        )?;
        admin.execute(
            "UPDATE sessions SET status = 'active' WHERE id = $1::text::uuid",
            &[&SESSION],
        )?;
        let door = binding(&hub, Parts::with(&Recorder::new(allow)));
        Ok(Self {
            hub,
            root,
            head,
            door,
        })
    }

    /// Where a create of `feat/x` puts its checkout: the Gobby home's `worktrees` folder, then
    /// the repository's folder name, then the branch as a folder name.
    fn expected(&self) -> Result<PathBuf> {
        let folder = self.root.file_name().context("a repository folder name")?;
        Ok(self
            .hub
            .home
            .canonicalize()?
            .join("worktrees")
            .join(folder)
            .join("feat-x"))
    }

    fn create(&self) -> Result<Outcome> {
        let input = json!({
            "session_id": EXTERNAL,
            "cwd": path_text(&self.root)?,
            "machine_id": HUB,
            "hook_event_name": "WorktreeCreate",
            "name": BRANCH,
        });
        self.deliver("worktree-create", EpochScope::Local, input)
    }

    fn remove(&self, path: &Path) -> Result<Outcome> {
        let input = json!({
            "session_id": EXTERNAL,
            "cwd": path_text(&self.root)?,
            "machine_id": HUB,
            "hook_event_name": "WorktreeRemove",
            "worktree_path": path_text(path)?,
        });
        self.deliver("worktree-remove", EpochScope::Local, input)
    }

    /// Runs one delivery through the door on a multi-thread runtime. A local delivery carries
    /// the caller's session header; a node's carries none.
    fn deliver(&self, hook_type: &'static str, scope: EpochScope, input: Value) -> Result<Outcome> {
        let mut delivery = Delivery::claude(hook_type, scope, input);
        if scope == EpochScope::Local {
            delivery = delivery.header(SESSION);
        }
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        Ok(runtime.block_on(self.door.execute(delivery.admitted())))
    }

    /// The `worktrees` rows as (id, project, machine, branch, path, base branch).
    fn rows(&self) -> Result<Vec<[String; 6]>> {
        let mut admin = connect_readwrite_without_grant(self.hub.database.url())?;
        admin
            .query(
                "SELECT id::text, project_id::text, machine_id::text, branch_name, worktree_path,
                        base_branch
                 FROM worktrees ORDER BY id",
                &[],
            )?
            .iter()
            .map(|row| {
                Ok([
                    row.try_get(0)?,
                    row.try_get(1)?,
                    row.try_get(2)?,
                    row.try_get(3)?,
                    row.try_get(4)?,
                    row.try_get(5)?,
                ])
            })
            .collect()
    }

    /// Makes `session` live with `workspace` as its workspace, or none.
    fn workspace(&self, session: &str, workspace: Option<&Path>) -> Result<()> {
        let workspace = workspace.map(path_text).transpose()?;
        let mut admin = connect_readwrite_without_grant(self.hub.database.url())?;
        admin.execute(
            "UPDATE sessions SET status = 'active', workspace_path = $2
             WHERE id = $1::text::uuid",
            &[&session, &workspace],
        )?;
        Ok(())
    }

    fn sql(&self, statement: &str) -> Result<()> {
        let mut admin = connect_readwrite_without_grant(self.hub.database.url())?;
        admin.batch_execute(statement)?;
        Ok(())
    }

    /// The branch's tip, or `None` when the repository has no such branch.
    fn tip(&self) -> Result<Option<String>> {
        let tip = git(
            &self.root,
            &[
                "for-each-ref",
                "--format=%(objectname)",
                "refs/heads/feat/x",
            ],
        )?;
        Ok((!tip.is_empty()).then_some(tip))
    }

    /// How many checkouts Git has registered, the project's own included.
    fn checkouts(&self) -> Result<usize> {
        let list = git(&self.root, &["worktree", "list", "--porcelain"])?;
        Ok(list.matches("worktree ").count())
    }

    /// The row a create left, which must be the only one: the hub's, at `path`. Returns its id.
    fn created_row(&self, path: &Path) -> Result<String> {
        let rows = self.rows()?;
        ensure!(rows.len() == 1, "one worktrees row: {rows:?}");
        let [id, project, machine, branch, at, base] = rows[0].clone();
        assert_eq!(
            [project, machine, branch, at, base],
            [
                PROJECT.to_owned(),
                HUB.to_owned(),
                BRANCH.to_owned(),
                path_text(path)?.to_owned(),
                "main".to_owned(),
            ]
        );
        Ok(id)
    }
}

fn git(repo: &Path, args: &[&str]) -> Result<String> {
    let args: Vec<OsString> = [
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "-c",
        "commit.gpgsign=false",
    ]
    .iter()
    .chain(args)
    .map(OsString::from)
    .collect();
    let output = run_git(repo, &args, None, Duration::from_secs(10))
        .map_err(|error| anyhow!("fixture Git: {error:?}"))?;
    ensure!(output.status == GitExit::Code(0), "fixture Git {args:?}");
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn path_text(path: &Path) -> Result<&str> {
    path.to_str().context("a UTF-8 fixture path")
}

fn answer(outcome: Outcome) -> Result<Map<String, Value>> {
    Ok(outcome
        .map_err(|error| anyhow!("door refused: {error:?}"))?
        .response)
}

fn created(path: &Path) -> Map<String, Value> {
    claude_render_for(
        "worktree-create",
        HookResponse {
            worktree_path: Some(path.to_string_lossy().into_owned()),
            ..HookResponse::default()
        },
    )
}

fn blocked(reason: String) -> Map<String, Value> {
    claude_render_for(
        "worktree-create",
        HookResponse {
            decision: HookDecision::Block,
            reason: Some(reason),
            ..HookResponse::default()
        },
    )
}

fn removed() -> Map<String, Value> {
    claude_render_for("worktree-remove", HookResponse::default())
}

/// Pin 1: a create answers the new checkout's path, branches it from `main`, records it for the
/// hub, writes the isolation marker, and installs no provider hooks (AC-L6-1).
#[test]
fn a_create_answers_the_new_checkouts_path() -> Result<()> {
    let world = World::new()?;
    let path = world.expected()?;

    assert_eq!(answer(world.create()?)?, created(&path));

    assert_eq!(world.tip()?, Some(world.head.clone()), "branched at main");
    assert_eq!(git(&path, &["rev-parse", "HEAD"])?, world.head);
    world.created_row(&path)?;
    let marker: Value =
        serde_json::from_slice(&std::fs::read(path.join(".gobby/isolation.json"))?)?;
    assert_eq!(marker["parent_project_id"], json!(PROJECT));
    assert_eq!(
        marker["parent_project_path"],
        json!(path_text(&world.root)?)
    );
    assert_eq!(marker["base_commit"], json!(world.head));
    assert!(
        path.join(".gobby/project.json").is_file(),
        "metadata copied"
    );
    assert!(
        !path.join(".claude").exists(),
        "no provider hooks (AC-L6-1)"
    );
    Ok(())
}

/// Pin 2: a second create of the same name at the same commit reuses the checkout and its row.
#[test]
fn a_create_reuses_the_checkout_at_the_selected_commit() -> Result<()> {
    let world = World::new()?;
    let path = world.expected()?;
    answer(world.create()?)?;
    let id = world.created_row(&path)?;

    assert_eq!(answer(world.create()?)?, created(&path));

    assert_eq!(world.created_row(&path)?, id, "the same row");
    assert_eq!(world.checkouts()?, 2, "no second checkout");
    Ok(())
}

/// Pin 3a: a checkout of the name that moved on is preserved, and the create is blocked.
#[test]
fn an_existing_checkout_at_another_commit_is_preserved() -> Result<()> {
    let world = World::new()?;
    let path = world.expected()?;
    answer(world.create()?)?;
    let id = world.created_row(&path)?;
    git(&path, &["commit", "--allow-empty", "-m", "work"])?;
    let work = git(&path, &["rev-parse", "HEAD"])?;

    assert_eq!(
        answer(world.create()?)?,
        blocked(format!(
            "Existing worktree '{BRANCH}' differs from selected commit; preserving it. Continue \
             in that worktree directly, or choose a new worktree name."
        ))
    );

    assert_eq!(git(&path, &["rev-parse", "HEAD"])?, work, "checkout kept");
    assert_eq!(world.tip()?, Some(work), "branch kept");
    assert_eq!(world.created_row(&path)?, id, "row kept");
    Ok(())
}

/// Pin 3b: a branch of the name at another commit is never reused.
#[test]
fn a_branch_at_another_commit_is_not_reused() -> Result<()> {
    let world = World::new()?;
    let old = world.head.clone();
    git(&world.root, &["branch", BRANCH, &old])?;
    git(&world.root, &["commit", "--allow-empty", "-m", "next"])?;
    let head = git(&world.root, &["rev-parse", "HEAD"])?;

    assert_eq!(
        answer(world.create()?)?,
        blocked(format!(
            "Cannot create branch '{BRANCH}': Existing branch '{BRANCH}' differs from selected \
             commit {head}; refusing reuse"
        ))
    );

    assert_eq!(world.tip()?, Some(old), "branch kept");
    assert!(!world.expected()?.exists(), "no checkout");
    assert!(world.rows()?.is_empty(), "no row");
    Ok(())
}

/// Pin 3c: a create Git refuses, here over a folder already at the path, is blocked with its
/// reason and leaves no branch and no row.
#[test]
fn a_create_git_refuses_is_blocked() -> Result<()> {
    let world = World::new()?;
    let path = world.expected()?;
    std::fs::create_dir_all(&path)?;
    std::fs::write(path.join("keep.txt"), "kept")?;

    assert_eq!(
        answer(world.create()?)?,
        blocked(format!(
            "Cannot create branch '{BRANCH}': Path already exists: {}",
            path.display()
        ))
    );

    assert_eq!(std::fs::read_to_string(path.join("keep.txt"))?, "kept");
    assert_eq!(world.tip()?, None, "no branch");
    assert!(world.rows()?.is_empty(), "no row");
    Ok(())
}

/// Pin 3d: a code index pin that fails undoes the whole create.
#[test]
fn a_failed_index_pin_undoes_the_create() -> Result<()> {
    let world = World::with_indexing("not json")?;
    let path = world.expected()?;

    assert_eq!(
        answer(world.create()?)?,
        blocked(format!(
            "Cannot pin code index for '{BRANCH}': code index configuration is unavailable"
        ))
    );

    assert!(!path.exists(), "no checkout");
    assert_eq!(world.checkouts()?, 1, "no registered checkout");
    assert_eq!(world.tip()?, None, "no branch");
    assert!(world.rows()?.is_empty(), "no row");
    Ok(())
}

/// Pin 4: a checkout whose branch moves while it is created is removed, and its branch is kept
/// where it moved to (ruling 509b140c). A post-checkout hook in the repository moves it.
#[test]
#[cfg(unix)]
fn a_checkout_that_moves_during_create_is_removed_and_its_branch_kept() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let world = World::new()?;
    let path = world.expected()?;
    let hook = world.root.join(".git/hooks/post-checkout");
    std::fs::create_dir_all(hook.parent().context("a hooks folder")?)?;
    std::fs::write(
        &hook,
        "#!/bin/sh\nexec git -c user.name=Fixture -c user.email=fixture@example.invalid \
         -c commit.gpgsign=false commit --allow-empty -q -m moved\n",
    )?;
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;

    assert_eq!(
        answer(world.create()?)?,
        blocked(format!(
            "Cannot create branch '{BRANCH}': Destination branch moved after fork selection"
        ))
    );

    assert!(!path.exists(), "no checkout");
    assert_eq!(world.checkouts()?, 1, "no registered checkout");
    let tip = world.tip()?.context("the branch stays")?;
    assert_ne!(tip, world.head, "at the hook's commit");
    assert_eq!(
        git(&world.root, &["log", "-1", "--format=%s", &tip])?,
        "moved"
    );
    assert!(world.rows()?.is_empty(), "no row");
    Ok(())
}

/// Pin 5: a remove deletes the checkout, dirty or not, its branch, its row and its Cargo
/// target folder.
#[test]
fn a_remove_deletes_the_checkout_branch_and_row() -> Result<()> {
    let world = World::new()?;
    let path = world.expected()?;
    assert_eq!(
        answer(world.create()?)?,
        created(&path),
        "the checkout to remove"
    );
    std::fs::write(path.join("dirty.txt"), "uncommitted")?;
    let target = world
        .hub
        .home
        .join("cache/cargo-target-v2")
        .join(PROJECT)
        .join(checkout_component(&path));
    std::fs::create_dir_all(&target)?;
    std::fs::write(target.join("build.out"), "built")?;

    assert_eq!(answer(world.remove(&path)?)?, removed());

    assert!(!path.exists(), "no checkout");
    assert_eq!(world.checkouts()?, 1, "no registered checkout");
    assert_eq!(world.tip()?, None, "no branch");
    assert!(world.rows()?.is_empty(), "no row");
    assert!(!target.exists(), "no Cargo target");
    Ok(())
}

/// Pin 6: a checkout another machine owns is never removed from here.
#[test]
fn another_machines_checkout_is_never_removed() -> Result<()> {
    let world = World::new()?;
    let path = world.expected()?;
    assert_eq!(
        answer(world.create()?)?,
        created(&path),
        "the checkout to keep"
    );
    world.sql(&format!("UPDATE worktrees SET machine_id = '{NODE}'"))?;
    let rows = world.rows()?;

    assert_eq!(answer(world.remove(&path)?)?, removed());

    assert_eq!(
        git(&path, &["rev-parse", "HEAD"])?,
        world.head,
        "checkout kept"
    );
    assert_eq!(world.tip()?, Some(world.head.clone()), "branch kept");
    assert_eq!(world.rows()?, rows, "row kept");
    Ok(())
}

/// Pin 7: a checkout another live session works in is never removed; the caller's own
/// workspace inside it does not hold it.
#[test]
fn an_occupied_checkout_is_never_removed() -> Result<()> {
    let world = World::new()?;
    let path = world.expected()?;
    assert_eq!(
        answer(world.create()?)?,
        created(&path),
        "the checkout to occupy"
    );
    let inside = path.join("src");
    world
        .hub
        .session(OTHER, "claude-external-2", HUB, "claude", PROJECT)?;
    world.workspace(OTHER, Some(&inside))?;
    let rows = world.rows()?;

    assert_eq!(answer(world.remove(&path)?)?, removed());

    assert_eq!(
        git(&path, &["rev-parse", "HEAD"])?,
        world.head,
        "checkout kept"
    );
    assert_eq!(world.tip()?, Some(world.head.clone()), "branch kept");
    assert_eq!(world.rows()?, rows, "row kept");

    world.workspace(OTHER, None)?;
    world.workspace(SESSION, Some(&inside))?;

    assert_eq!(answer(world.remove(&path)?)?, removed());

    assert!(
        !path.exists(),
        "the caller's own workspace does not hold it"
    );
    assert_eq!(world.tip()?, None, "no branch");
    assert!(world.rows()?.is_empty(), "no row");
    Ok(())
}

/// Pin 8: a node's worktree hook is refused before any effect, because the hub cannot prove
/// the CLI behind it, and the lane acts only for a local delivery. Declared pin: the door
/// refuses it the same way with the lane unbound.
#[test]
fn a_node_delivery_has_no_local_effects() -> Result<()> {
    let world = World::new()?;
    let path = world.expected()?;
    for (hook_type, event) in [
        ("worktree-create", "WorktreeCreate"),
        ("worktree-remove", "WorktreeRemove"),
    ] {
        let input = json!({
            "session_id": EXTERNAL,
            "cwd": "/srv/node-app",
            "machine_id": NODE,
            "hook_event_name": event,
            "name": BRANCH,
            "worktree_path": path_text(&path)?,
        });

        assert_eq!(world.deliver(hook_type, node()?, input)?, unverified());
    }

    assert!(
        !world.hub.home.join("worktrees").exists(),
        "no checkout folder"
    );
    assert_eq!(world.checkouts()?, 1, "no registered checkout");
    assert_eq!(world.tip()?, None, "no branch");
    assert!(world.rows()?.is_empty(), "no row");
    Ok(())
}

#[test]
fn site_19_a_verified_node_run_allows_without_hub_effects() -> Result<()> {
    const NODE_SESSION: &str = "51b00000-0000-4000-8000-000000000001";
    const NODE_RUN: &str = "51b00000-0000-4000-8000-000000000002";
    let world = World::new()?;
    world
        .hub
        .session(NODE_SESSION, NODE_SESSION, NODE, "claude", PROJECT)?;
    let path = world.expected()?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    for (hook_type, event) in [
        ("worktree-create", "WorktreeCreate"),
        ("worktree-remove", "WorktreeRemove"),
    ] {
        let input = json!({
            "cwd": "/srv/node-app",
            "machine_id": NODE,
            "hook_event_name": event,
            "name": BRANCH,
            "worktree_path": path_text(&path)?,
        });
        let mut delivery = Delivery::claude(hook_type, node()?, input)
            .header(NODE_SESSION)
            .agent_run();
        let mut agent = claims(NODE_SESSION, NODE);
        agent.agent_run_id = Some(NODE_RUN.to_owned());
        delivery.agent = Some(agent);
        let outcome = runtime.block_on(world.door.execute(delivery.admitted()))?;
        assert_eq!(
            outcome.response,
            claude_render_for(hook_type, HookResponse::default())
        );
        assert!(!world.hub.home.join("worktrees").exists());
        assert_eq!(world.checkouts()?, 1);
        assert_eq!(world.tip()?, None);
        assert!(world.rows()?.is_empty());
    }
    Ok(())
}
