//! Exact-retry rows for a WorktreeCreate whose row write failed after its checkout was added
//! (#27017, pair 5277/5278, plan rev 9).
//!
//! Every row drives Claude WorktreeCreate deliveries through the production door, live or as a
//! detached replay carrying a spool key, so the lane reads the door's own delivery facts. Faults
//! are injected only through the isolated hub's SQL and the filesystem: a row write refused by a
//! trigger that a separate committed statement drops, a directory committed at the isolation
//! marker's name, a broken code index setting, and recovery witnesses the row writes itself in
//! the plan's fixed JSON encoding. Everything a row creates lives under the hub's or the row's
//! temporary folder, which is removed when the row ends, whether it passes or fails.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, ensure};
use chrono::{SecondsFormat, Utc};
use gobby_core::git_child::{GitExit, run_git};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_daemon::front_door::hook_execution::HookExecution;
use gobby_ingress::adapter_execution::AdapterExecution;
use gobby_workflows::event::{HookDecision, HookResponse};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::hook_execution::{
    Delivery, EXTERNAL, HUB, Hub, NODE, PROJECT, Parts, Recorder, SESSION, allow, binding,
    claude_render_for,
};

const BRANCH: &str = "feat/x";
const K: &str = "n-1766224800000-worktree-create-k";
const L: &str = "n-1766224800001-worktree-create-l";
const OTHER_SESSION: &str = "11111111-2222-4333-8444-666666666666";
const OTHER_EXTERNAL: &str = "claude-external-replay-other";
const STRANGER_EXTERNAL: &str = "claude-external-replay-unregistered";
const FOREIGN_ROW: &str = "7a1e2b3c-0000-4000-8000-00000000f0f0";
const RECREATE_PREFIX: &str = "Cannot recreate branch 'feat/x': ";
const PIN: &str = "Cannot pin code index for 'feat/x': code index configuration is unavailable";

/// Who sends a delivery and how the door admitted it.
#[derive(Clone, Copy)]
struct Send {
    key: Option<&'static str>,
    detached: bool,
    /// The bound seat as (session id, external id); `None` sends no header and an unregistered
    /// external id.
    seat: Option<(&'static str, &'static str)>,
}

impl Send {
    fn live(key: &'static str) -> Self {
        Self {
            key: Some(key),
            detached: false,
            seat: Some((SESSION, EXTERNAL)),
        }
    }

    fn replay(key: &'static str) -> Self {
        Self {
            key: Some(key),
            detached: true,
            seat: Some((SESSION, EXTERNAL)),
        }
    }

    fn replay_without_key() -> Self {
        Self {
            key: None,
            ..Self::replay(K)
        }
    }

    fn replay_from_other_seat(key: &'static str) -> Self {
        Self {
            seat: Some((OTHER_SESSION, OTHER_EXTERNAL)),
            ..Self::replay(key)
        }
    }

    fn replay_unbound(key: &'static str) -> Self {
        Self {
            seat: None,
            ..Self::replay(key)
        }
    }
}

/// The stage flags a witness carries.
#[derive(Clone, Copy)]
struct Stages {
    row: bool,
    setup: bool,
    pin: bool,
}

/// One filesystem object's instance: device, inode and birth time in nanoseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Instance {
    dev: u64,
    ino: u64,
    btime_ns: i64,
}

/// Everything a refused or reusing delivery must leave as it found it.
#[derive(Debug, PartialEq)]
struct State {
    files: BTreeMap<PathBuf, (Vec<u8>, SystemTime)>,
    git_file: Entry,
    registration: Option<String>,
    tip: Option<String>,
    instances: [Instance; 3],
    rows: Vec<Vec<String>>,
    witness: Entry,
}

/// One path read without following a final symlink: its kind and its bytes or link target.
#[derive(Debug, PartialEq)]
enum Entry {
    Absent,
    File(Vec<u8>),
    Link(PathBuf),
}

impl Entry {
    fn read(path: &Path) -> Result<Self> {
        // Absent means no entry: none at the path, or a parent that is not a folder (R2j's
        // witness folder is a file). Any other failure is an error, never a deletion.
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(Self::Absent);
            }
            Err(error) => return Err(error.into()),
        };
        Ok(if metadata.is_symlink() {
            Self::Link(std::fs::read_link(path)?)
        } else {
            ensure!(metadata.is_file(), "a regular file at {}", path.display());
            Self::File(std::fs::read(path)?)
        })
    }
}

/// A hub with a registered Git checkout of PROJECT and the production door over it.
struct World {
    hub: Hub,
    /// The project checkout, links resolved, as `project_checkouts` holds it.
    root: PathBuf,
    /// The Gobby home, links resolved.
    home: PathBuf,
    /// The commit `main` points at: the base every create selects.
    head: String,
    door: HookExecution,
    /// The row's own temporary folder for copies a fault points at.
    scratch: tempfile::TempDir,
}

impl World {
    fn new() -> Result<Self> {
        Self::build(false)
    }

    /// F2: the base commit holds a directory at the isolation marker's name, so the first
    /// setup's marker write fails until the row removes that directory from the checkout.
    fn with_blocked_marker() -> Result<Self> {
        Self::build(true)
    }

    fn build(block_marker: bool) -> Result<Self> {
        let hub = Hub::new(Some(HUB))?;
        hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
        hub.session(OTHER_SESSION, OTHER_EXTERNAL, HUB, "claude", PROJECT)?;
        let root = Path::new(&hub.project_dir).canonicalize()?;
        let home = hub.home.canonicalize()?;
        let template = home.join("git-template");
        std::fs::create_dir(&template)?;
        let template = format!("--template={}", path_text(&template)?);
        git(&root, &["init", &template, "-b", "main"])?;
        let hooks = root.join(".git/hooks");
        std::fs::create_dir(&hooks)?;
        git(&root, &["config", "core.hooksPath", path_text(&hooks)?])?;
        if block_marker {
            let blocker = root.join(".gobby/isolation.json");
            std::fs::create_dir_all(&blocker)?;
            std::fs::write(blocker.join("keep"), "")?;
            git(&root, &["add", "-f", ".gobby/isolation.json/keep"])?;
            git(&root, &["commit", "-m", "base"])?;
        } else {
            git(&root, &["commit", "--allow-empty", "-m", "base"])?;
        }
        let head = git(&root, &["rev-parse", "HEAD"])?;
        let mut admin = connect_readwrite_without_grant(hub.database.url())?;
        admin.execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path)
             VALUES ($1::text::uuid, $2::text::uuid, $3)",
            &[&HUB, &PROJECT, &path_text(&root)?],
        )?;
        admin.execute(
            "INSERT INTO config_store (key, value) VALUES ('code_index.enabled', 'false')",
            &[],
        )?;
        admin.execute(
            "UPDATE sessions SET status = 'active' WHERE id = ANY($1::text[]::uuid[])",
            &[&vec![SESSION, OTHER_SESSION]],
        )?;
        let door = binding(&hub, Parts::with(&Recorder::new(allow)));
        Ok(Self {
            hub,
            root,
            home,
            head,
            door,
            scratch: tempfile::tempdir()?,
        })
    }

    /// Where a create of `feat/x` puts its checkout.
    fn path(&self) -> Result<PathBuf> {
        let folder = self.root.file_name().context("a repository folder name")?;
        Ok(self.home.join("worktrees").join(folder).join("feat-x"))
    }

    /// Runs one WorktreeCreate through the door on a multi-thread runtime and returns its
    /// rendered answer.
    fn deliver(&self, send: Send) -> Result<Map<String, Value>> {
        let external = send
            .seat
            .map_or(STRANGER_EXTERNAL, |(_, external)| external);
        let input = json!({
            "session_id": external,
            "cwd": path_text(&self.root)?,
            "machine_id": HUB,
            "hook_event_name": "WorktreeCreate",
            "name": BRANCH,
        });
        let mut delivery = Delivery::claude("worktree-create", EpochScope::Local, input);
        if let Some((session, _)) = send.seat {
            delivery = delivery.header(session);
        }
        if let Some(key) = send.key {
            delivery = delivery.envelope(key);
        }
        let mut admitted = delivery.admitted();
        admitted.replayed = send.detached;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        Ok(runtime
            .block_on(self.door.execute(admitted))
            .map_err(|error| anyhow!("door refused: {error:?}"))?
            .response)
    }

    fn sql(&self, statement: &str) -> Result<()> {
        let mut admin = connect_readwrite_without_grant(self.hub.database.url())?;
        admin.batch_execute(statement)?;
        Ok(())
    }

    /// F1: every `worktrees` insert raises until [`World::allow_rows`] drops the trigger.
    fn refuse_rows(&self) -> Result<()> {
        self.sql(
            "CREATE FUNCTION replay_fixture_refuse_row() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN RAISE EXCEPTION 'row write refused by the fixture'; END $$;
             CREATE TRIGGER replay_fixture_refuse_row BEFORE INSERT ON worktrees
                 FOR EACH ROW EXECUTE FUNCTION replay_fixture_refuse_row();",
        )
    }

    /// F1's disarm, its own committed statement.
    fn allow_rows(&self) -> Result<()> {
        self.sql("DROP TRIGGER replay_fixture_refuse_row ON worktrees;")
    }

    /// F7: the other session lives in `path`.
    fn occupy(&self, path: &Path) -> Result<()> {
        let mut admin = connect_readwrite_without_grant(self.hub.database.url())?;
        admin.execute(
            "UPDATE sessions SET status = 'active', workspace_path = $2 WHERE id = $1::text::uuid",
            &[&OTHER_SESSION, &path_text(path)?],
        )?;
        Ok(())
    }

    /// F7v: the other session moves into whatever checkout a row is inserted for, in the
    /// inserting transaction.
    fn occupy_on_insert(&self) -> Result<()> {
        self.sql(&format!(
            "CREATE FUNCTION replay_fixture_occupy() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 UPDATE sessions SET status = 'active', workspace_path = NEW.worktree_path
                 WHERE id = '{OTHER_SESSION}';
                 RETURN NEW;
             END $$;
             CREATE TRIGGER replay_fixture_occupy AFTER INSERT ON worktrees
                 FOR EACH ROW EXECUTE FUNCTION replay_fixture_occupy();"
        ))
    }

    /// F3: the stored code index setting.
    fn indexing(&self, value: &str) -> Result<()> {
        let mut admin = connect_readwrite_without_grant(self.hub.database.url())?;
        admin.execute(
            "UPDATE config_store SET value = $1 WHERE key = 'code_index.enabled'",
            &[&value],
        )?;
        Ok(())
    }

    /// The `worktrees` rows as (id, project, machine, branch, path, base branch), by id.
    fn rows(&self) -> Result<Vec<Vec<String>>> {
        let mut admin = connect_readwrite_without_grant(self.hub.database.url())?;
        Ok(admin
            .query(
                "SELECT id::text, project_id::text, machine_id::text, COALESCE(branch_name, ''),
                        worktree_path, COALESCE(base_branch, '')
                 FROM worktrees ORDER BY id",
                &[],
            )?
            .iter()
            .map(|row| (0..6).map(|index| row.get::<_, String>(index)).collect())
            .collect())
    }

    /// The one row a create or adoption left at `path`, for this project, branch and machine.
    /// Returns its id.
    fn only_row(&self, path: &Path) -> Result<String> {
        let rows = self.rows()?;
        ensure!(rows.len() == 1, "one worktrees row: {rows:?}");
        let row = &rows[0];
        assert_eq!(
            row[1..5],
            [
                PROJECT.to_owned(),
                HUB.to_owned(),
                BRANCH.to_owned(),
                path_text(path)?.to_owned(),
            ]
        );
        Ok(row[0].clone())
    }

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

    /// The porcelain entry Git lists for `path`, or `None`.
    fn registration(&self, path: &Path) -> Result<Option<String>> {
        let list = git(&self.root, &["worktree", "list", "--porcelain"])?;
        let head = format!("worktree {}", path_text(path)?);
        Ok(list
            .split("\n\n")
            .find(|entry| entry.lines().next() == Some(head.as_str()))
            .map(str::to_owned))
    }

    /// The witness file the plan's item 14 names for `path`.
    fn witness_path(&self, path: &Path) -> Result<PathBuf> {
        let digest = Sha256::digest(path_text(path)?.as_bytes());
        let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        Ok(self.witness_dir().join(format!("{hex}.json")))
    }

    fn witness_dir(&self) -> PathBuf {
        self.home.join("hooks/worktree-create-recovery")
    }

    fn witness(&self, path: &Path) -> Result<Option<Value>> {
        let file = self.witness_path(path)?;
        if std::fs::symlink_metadata(&file).is_err() {
            return Ok(None);
        }
        Ok(Some(serde_json::from_slice(&std::fs::read(file)?)?))
    }

    /// F4: writes the whole witness for `path` as the plan's item 14 encodes it, owner-only,
    /// through a temporary file and a rename.
    fn seed_witness(
        &self,
        path: &Path,
        stages: Stages,
        age: chrono::Duration,
        birth_time: bool,
    ) -> Result<()> {
        let [checkout, git_file, admin] = instances(path)?;
        let tuple = |instance: Instance| {
            json!({
                "dev": instance.dev,
                "ino": instance.ino,
                "btime_ns": if birth_time { json!(instance.btime_ns) } else { Value::Null },
            })
        };
        let witness = json!({
            "version": 1,
            "spool_key": K,
            "machine": HUB,
            "project": PROJECT,
            "session": SESSION,
            "repo": path_text(&self.root)?,
            "path": path_text(path)?,
            "branch": BRANCH,
            "commit": self.head,
            "instances": {
                "checkout": tuple(checkout),
                "git_file": tuple(git_file),
                "admin": tuple(admin),
            },
            "stages": {"row": stages.row, "setup": stages.setup, "pin": stages.pin},
            "created_at": (Utc::now() - age).to_rfc3339_opts(SecondsFormat::Secs, true),
        });
        let dir = self.witness_dir();
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        let staged = dir.join(".fixture-witness.tmp");
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&staged)?;
        file.write_all(witness.to_string().as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&staged, self.witness_path(path)?)?;
        Ok(())
    }

    /// Everything a refused or reusing delivery must leave as it found it.
    fn state(&self, path: &Path) -> Result<State> {
        let mut files = BTreeMap::new();
        if path.is_dir() {
            walk(path, path, &mut files)?;
        }
        Ok(State {
            files,
            git_file: Entry::read(&path.join(".git"))?,
            registration: self.registration(path)?,
            tip: self.tip()?,
            instances: instances(path)?,
            rows: self.rows()?,
            witness: Entry::read(&self.witness_path(path)?)?,
        })
    }
}

/// Every file under `dir` except the checkout's own `.git`, with its bytes and mtime.
fn walk(
    top: &Path,
    dir: &Path,
    files: &mut BTreeMap<PathBuf, (Vec<u8>, SystemTime)>,
) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if dir == top && entry.file_name() == ".git" {
            continue;
        }
        let metadata = std::fs::symlink_metadata(&path)?;
        if metadata.is_dir() {
            walk(top, &path, files)?;
        } else {
            let bytes = if metadata.is_symlink() {
                std::fs::read_link(&path)?
                    .into_os_string()
                    .into_encoded_bytes()
            } else {
                std::fs::read(&path)?
            };
            files.insert(
                path.strip_prefix(top)?.to_path_buf(),
                (bytes, metadata.modified()?),
            );
        }
    }
    Ok(())
}

/// The instance tuples of the checkout, its `.git` file and the admin directory that file names.
fn instances(path: &Path) -> Result<[Instance; 3]> {
    let admin = admin_dir(path)?;
    Ok([
        instance(path)?,
        instance(&path.join(".git"))?,
        instance(&admin)?,
    ])
}

fn instance(path: &Path) -> Result<Instance> {
    let metadata = std::fs::symlink_metadata(path)?;
    let born = metadata.created()?.duration_since(UNIX_EPOCH)?;
    Ok(Instance {
        dev: metadata.dev(),
        ino: metadata.ino(),
        btime_ns: i64::try_from(born.as_nanos())?,
    })
}

/// The admin directory a checkout's `.git` file names, links resolved.
fn admin_dir(path: &Path) -> Result<PathBuf> {
    let text = std::fs::read_to_string(path.join(".git"))?;
    let named = text
        .trim()
        .strip_prefix("gitdir: ")
        .context("a gitdir line")?;
    Ok(Path::new(named).canonicalize()?)
}

/// Copies `from` to `to` recursively, files and folders only.
fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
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

fn created(path: &Path) -> Map<String, Value> {
    claude_render_for(
        "worktree-create",
        HookResponse {
            worktree_path: Some(path.to_string_lossy().into_owned()),
            ..HookResponse::default()
        },
    )
}

fn blocked(reason: &str) -> Map<String, Value> {
    claude_render_for(
        "worktree-create",
        HookResponse {
            decision: HookDecision::Block,
            reason: Some(reason.to_owned()),
            ..HookResponse::default()
        },
    )
}

/// Asserts `answer` is a rendered block whose reason begins with the base's branch recreate
/// refusal. The shape is compared with a rendered block, and the reason is found as JSON text.
fn assert_recreate_block(answer: &Map<String, Value>) -> Result<()> {
    let rendered = serde_json::to_string(answer)?;
    let quoted = serde_json::to_string(RECREATE_PREFIX)?;
    let prefix = format!("\"{}", quoted.trim_matches('"'));
    assert_eq!(
        answer.keys().collect::<Vec<_>>(),
        blocked(RECREATE_PREFIX).keys().collect::<Vec<_>>(),
        "a block answer: {rendered}"
    );
    assert!(
        rendered.contains(&prefix),
        "a block whose reason starts with the branch recreate refusal: {rendered}"
    );
    Ok(())
}

fn fresh() -> chrono::Duration {
    chrono::Duration::zero()
}

fn stale() -> chrono::Duration {
    chrono::Duration::hours(25)
}

/// R1 (2.1): a live create whose row write failed is completed by its own detached replay,
/// which registers the original checkout without touching it.
#[test]
fn create_replay_registers_the_original_partial_checkout() -> Result<()> {
    let world = World::new()?;
    let path = world.path()?;
    world.refuse_rows()?;
    assert_eq!(world.deliver(Send::live(K))?, created(&path));
    world.allow_rows()?;
    assert!(
        world.rows()?.is_empty(),
        "the first run's row write was refused"
    );
    assert!(path.join(".git").is_file(), "the checkout was added");
    assert!(world.registration(&path)?.is_some(), "Git registered it");
    let before = world.state(&path)?;

    assert_eq!(world.deliver(Send::replay(K))?, created(&path));

    let id = world.only_row(&path)?;
    let after = world.state(&path)?;
    assert_eq!(after.files, before.files, "no checkout file rewritten");
    assert_eq!(after.git_file, before.git_file);
    assert_eq!(after.registration, before.registration);
    assert_eq!(
        after.tip,
        Some(world.head.clone()),
        "the branch did not move"
    );
    assert_eq!(
        after.instances, before.instances,
        "the same checkout instance"
    );
    assert_eq!(world.checkouts()?, 2, "no second checkout");
    assert_eq!(world.witness(&path)?, None, "the witness is consumed");

    assert_eq!(world.deliver(Send::replay(K))?, created(&path));
    assert_eq!(world.only_row(&path)?, id, "the same row");
    Ok(())
}

/// A first run whose row write was refused, leaving a rowless checkout.
fn partial(world: &World) -> Result<PathBuf> {
    let path = world.path()?;
    world.refuse_rows()?;
    assert_eq!(world.deliver(Send::live(K))?, created(&path));
    world.allow_rows()?;
    ensure!(world.rows()?.is_empty(), "the first run left no row");
    Ok(path)
}

/// R2: the replay `send` after `change` is refused, and leaves everything as it found it.
fn assert_preserved(world: &World, path: &Path, send: Send) -> Result<()> {
    let before = world.state(path)?;
    assert_recreate_block(&world.deliver(send)?)?;
    assert_eq!(
        world.state(path)?,
        before,
        "the refused replay changed nothing"
    );
    Ok(())
}

/// R2a: a live retry never adopts.
#[test]
fn preserved_a_live_retry() -> Result<()> {
    let world = World::new()?;
    let path = partial(&world)?;
    assert_preserved(&world, &path, Send::live(K))
}

/// R2b: a replay of another delivery never adopts this one's checkout.
#[test]
fn preserved_another_spool_key() -> Result<()> {
    let world = World::new()?;
    let path = partial(&world)?;
    assert_preserved(&world, &path, Send::replay(L))
}

/// R2c: a replay without a spool key never adopts.
#[test]
fn preserved_a_replay_without_a_key() -> Result<()> {
    let world = World::new()?;
    let path = partial(&world)?;
    assert_preserved(&world, &path, Send::replay_without_key())
}

/// R2d: a replay with no bound session never adopts. The door materializes a fresh session for
/// the unregistered seat and announces it, so the answer is the refusal plus that banner alone.
#[test]
fn preserved_an_unbound_replay() -> Result<()> {
    let world = World::new()?;
    let path = partial(&world)?;
    let before = world.state(&path)?;
    let mut answer = world.deliver(Send::replay_unbound(K))?;
    let rows = connect_readwrite_without_grant(world.hub.database.url())?.query(
        "SELECT id::text FROM sessions WHERE external_id = $1",
        &[&STRANGER_EXTERNAL],
    )?;
    ensure!(rows.len() == 1, "one session materialized for the stranger");
    let fresh: String = rows[0].get(0);
    ensure!(
        fresh != SESSION,
        "the materialized session is not the witness's"
    );
    let banner = answer
        .shift_remove("systemMessage")
        .context("the materialized session's banner")?;
    let banner = banner.as_str().context("a text banner")?;
    ensure!(
        banner.starts_with("\nGobby Session ID: ") && banner.ends_with(&format!("({fresh})")),
        "the banner names only the materialized session: {banner}"
    );
    assert_recreate_block(&answer)?;
    assert_eq!(
        world.state(&path)?,
        before,
        "the refused replay changed nothing"
    );
    Ok(())
}

/// R2e: another machine's row at the path refuses adoption.
#[test]
fn preserved_a_foreign_row_at_the_path() -> Result<()> {
    let world = World::new()?;
    let path = partial(&world)?;
    let mut admin = connect_readwrite_without_grant(world.hub.database.url())?;
    admin.execute(
        "INSERT INTO worktrees (id, project_id, machine_id, branch_name, worktree_path)
         VALUES ($1::text::uuid, $2::text::uuid, $3::text::uuid, 'other/foreign', $4)",
        &[&FOREIGN_ROW, &PROJECT, &NODE, &path_text(&path)?],
    )?;
    assert_preserved(&world, &path, Send::replay(K))
}

/// R2f: a live occupant of the path refuses adoption.
#[test]
fn preserved_an_occupied_checkout() -> Result<()> {
    let world = World::new()?;
    let path = partial(&world)?;
    world.occupy(&path)?;
    assert_preserved(&world, &path, Send::replay(K))
}

/// R2g: a checkout removed and added again at the same path is another instance.
#[test]
fn preserved_a_same_string_replacement() -> Result<()> {
    let world = World::new()?;
    let path = partial(&world)?;
    git(
        &world.root,
        &["worktree", "remove", "--force", path_text(&path)?],
    )?;
    git(&world.root, &["worktree", "add", path_text(&path)?, BRANCH])?;
    assert_preserved(&world, &path, Send::replay(K))
}

/// R2h: a recreated Git admin directory is another registration instance.
#[test]
fn preserved_a_replaced_git_registration() -> Result<()> {
    let world = World::new()?;
    let path = partial(&world)?;
    let admin = admin_dir(&path)?;
    let copy = admin.with_file_name("feat-x.fixture-copy");
    copy_tree(&admin, &copy)?;
    std::fs::remove_dir_all(&admin)?;
    std::fs::rename(&copy, &admin)?;
    assert_preserved(&world, &path, Send::replay(K))
}

/// R2i: a rowless checkout no delivery witnessed keeps the base refusal.
#[test]
fn preserved_a_legacy_rowless_checkout() -> Result<()> {
    let world = World::new()?;
    let path = world.path()?;
    git(
        &world.root,
        &["worktree", "add", "-b", BRANCH, path_text(&path)?, "main"],
    )?;
    assert_preserved(&world, &path, Send::replay(K))
}

/// R2j: a create whose witness could not be published is never adopted.
#[test]
fn preserved_an_unpublished_witness() -> Result<()> {
    let world = World::new()?;
    std::fs::create_dir_all(world.home.join("hooks"))?;
    std::fs::write(world.witness_dir(), b"not a directory")?;
    let path = partial(&world)?;
    assert_preserved(&world, &path, Send::replay(K))
}

/// R2k: an expired witness authorizes nothing.
#[test]
fn preserved_an_expired_witness() -> Result<()> {
    let world = World::new()?;
    let path = partial(&world)?;
    let done = Stages {
        row: true,
        setup: true,
        pin: true,
    };
    world.seed_witness(&path, done, stale(), true)?;
    std::fs::File::options()
        .write(true)
        .open(world.witness_path(&path)?)?
        .set_modified(SystemTime::now() - Duration::from_secs(25 * 3600))?;
    let mut before = world.state(&path)?;
    let seeded = std::mem::replace(&mut before.witness, Entry::Absent);
    assert!(
        matches!(seeded, Entry::File(_)),
        "the seeded witness is a regular file"
    );

    assert_recreate_block(&world.deliver(Send::replay(K))?)?;

    let mut after = world.state(&path)?;
    let left = std::mem::replace(&mut after.witness, Entry::Absent);
    assert_eq!(after, before, "only the witness may change");
    assert!(
        left == Entry::Absent || left == seeded,
        "expiry may only unlink the witness, never rewrite it"
    );
    Ok(())
}

/// R2l: a witness reached through a symlink is refused at its no-follow open.
#[test]
fn preserved_symlinked_witness() -> Result<()> {
    let world = World::new()?;
    let path = partial(&world)?;
    let pending = Stages {
        row: false,
        setup: true,
        pin: true,
    };
    world.seed_witness(&path, pending, fresh(), true)?;
    let witness = world.witness_path(&path)?;
    let copy = world.scratch.path().join("witness.json");
    std::fs::copy(&witness, &copy)?;
    std::fs::remove_file(&witness)?;
    std::os::unix::fs::symlink(&copy, &witness)?;
    assert_preserved(&world, &path, Send::replay(K))
}

/// R2l: a checkout whose `.git` is a symlink is refused at its no-follow open.
#[test]
fn preserved_symlinked_git_file() -> Result<()> {
    let world = World::new()?;
    let path = partial(&world)?;
    let pending = Stages {
        row: false,
        setup: true,
        pin: true,
    };
    world.seed_witness(&path, pending, fresh(), true)?;
    let dot_git = path.join(".git");
    let copy = world.scratch.path().join("dot-git");
    std::fs::copy(&dot_git, &copy)?;
    std::fs::remove_file(&dot_git)?;
    std::os::unix::fs::symlink(&copy, &dot_git)?;
    assert_preserved(&world, &path, Send::replay(K))
}

/// R2m: a witness without birth times proves no instance.
#[test]
fn preserved_a_witness_without_birth_time() -> Result<()> {
    let world = World::new()?;
    let path = partial(&world)?;
    let pending = Stages {
        row: false,
        setup: true,
        pin: true,
    };
    world.seed_witness(&path, pending, fresh(), false)?;
    assert_preserved(&world, &path, Send::replay(K))
}

/// R3 (2.3): a registered continuation stops for another live session in the checkout.
#[test]
fn registered_continuation_refuses_a_live_occupant() -> Result<()> {
    let world = World::new()?;
    let path = world.path()?;
    assert_eq!(world.deliver(Send::live(K))?, created(&path));
    world.only_row(&path)?;
    let pending = Stages {
        row: true,
        setup: false,
        pin: true,
    };
    world.seed_witness(&path, pending, fresh(), true)?;
    world.occupy(&path)?;
    let before = world.state(&path)?;

    assert_eq!(world.deliver(Send::replay(K))?, created(&path));

    assert_eq!(world.state(&path)?, before, "no setup, witness untouched");
    Ok(())
}

/// R3v (2.3, item 5): an occupant arriving with the adopted row stops the pending setup, and
/// the row and witness are kept.
#[test]
fn adoption_stops_for_an_occupant_arriving_at_the_insert() -> Result<()> {
    let world = World::with_blocked_marker()?;
    let path = partial(&world)?;
    let marker = path.join(".gobby/isolation.json");
    std::fs::remove_dir_all(&marker)?;
    world.occupy_on_insert()?;

    assert_recreate_block(&world.deliver(Send::replay(K))?)?;

    world.only_row(&path)?;
    assert!(!marker.exists(), "no setup ran");
    let witness = world.witness(&path)?.context("the witness is kept")?;
    assert_eq!(
        witness["stages"],
        json!({"row": true, "setup": false, "pin": true})
    );
    Ok(())
}

/// R4: a first run whose setup failed keeps its witness, and its replay completes setup.
#[test]
fn create_replay_setup_failure_keeps_the_witness() -> Result<()> {
    let world = World::with_blocked_marker()?;
    let path = partial(&world)?;
    let marker = path.join(".gobby/isolation.json");
    assert!(!marker.is_file(), "the first setup wrote no marker");
    let witness = world.witness(&path)?.context("the witness survives")?;
    assert_eq!(
        witness["stages"],
        json!({"row": false, "setup": false, "pin": true})
    );
    std::fs::remove_dir_all(&marker)?;

    assert_eq!(world.deliver(Send::replay(K))?, created(&path));

    let written: Value = serde_json::from_slice(&std::fs::read(&marker)?)?;
    assert_eq!(written["parent_project_id"], json!(PROJECT));
    world.only_row(&path)?;
    assert_eq!(world.witness(&path)?, None, "the witness is consumed");
    Ok(())
}

/// R5 (2.3): a recovery whose pin fails keeps the adopted checkout, row and witness, and a
/// later replay completes it.
#[test]
fn create_replay_pin_failure_keeps_the_adopted_checkout() -> Result<()> {
    let world = World::new()?;
    let path = partial(&world)?;
    let unpinned = Stages {
        row: false,
        setup: true,
        pin: false,
    };
    world.seed_witness(&path, unpinned, fresh(), true)?;
    world.indexing("not json")?;

    assert_eq!(world.deliver(Send::replay(K))?, blocked(PIN));

    assert!(path.join(".git").is_file(), "the checkout is kept");
    assert!(
        world.registration(&path)?.is_some(),
        "its registration is kept"
    );
    let id = world.only_row(&path)?;
    let witness = world.witness(&path)?.context("the witness is kept")?;
    assert_eq!(witness["stages"]["pin"], json!(false));

    world.indexing("false")?;
    assert_eq!(world.deliver(Send::replay(K))?, created(&path));
    assert_eq!(world.only_row(&path)?, id, "the same row");
    assert_eq!(world.witness(&path)?, None, "the witness is consumed");
    Ok(())
}

/// R6 (item 13): a stage whose effect is present but whose flag was lost only gets its flag.
#[test]
fn stage_flag_lost_reruns_idempotently() -> Result<()> {
    let world = World::new()?;
    let path = partial(&world)?;
    let flag_lost = Stages {
        row: false,
        setup: false,
        pin: true,
    };
    world.seed_witness(&path, flag_lost, fresh(), true)?;
    let before = world.state(&path)?;

    assert_eq!(world.deliver(Send::replay(K))?, created(&path));

    assert_eq!(
        world.state(&path)?.files,
        before.files,
        "setup's effect was found, not rewritten"
    );
    world.only_row(&path)?;
    assert_eq!(world.witness(&path)?, None, "the witness is consumed");
    Ok(())
}

/// A committed row whose reply was lost, with setup and pin still pending and the marker gone.
fn lost_reply(world: &World) -> Result<(PathBuf, String)> {
    let path = world.path()?;
    assert_eq!(world.deliver(Send::live(K))?, created(&path));
    let id = world.only_row(&path)?;
    std::fs::remove_file(path.join(".gobby/isolation.json"))?;
    let pending = Stages {
        row: true,
        setup: false,
        pin: false,
    };
    world.seed_witness(&path, pending, fresh(), true)?;
    Ok((path, id))
}

/// R7 (item 7): only the same delivery's detached replay from the same owner completes a
/// registered checkout's pending stages and retires its witness.
#[test]
fn lost_reply_reuse_completes_and_retires_only_its_own_witness() -> Result<()> {
    let world = World::new()?;
    let (path, id) = lost_reply(&world)?;
    for send in [
        Send::live(K),
        Send::replay(L),
        Send::replay_from_other_seat(K),
    ] {
        let before = world.state(&path)?;
        assert_eq!(world.deliver(send)?, created(&path));
        assert_eq!(world.state(&path)?, before, "plain reuse changed nothing");
    }

    assert_eq!(world.deliver(Send::replay(K))?, created(&path));

    assert!(
        path.join(".gobby/isolation.json").is_file(),
        "the pending setup completed"
    );
    assert_eq!(world.witness(&path)?, None, "the witness is consumed");
    assert_eq!(world.only_row(&path)?, id, "the same row");
    Ok(())
}

/// R7b (item 7): a witness whose checkout's `.git` was replaced authorizes neither the
/// continuation nor a later adoption.
#[test]
fn lost_reply_reuse_ignores_a_witness_after_git_file_replacement() -> Result<()> {
    let world = World::new()?;
    let (path, _) = lost_reply(&world)?;
    let dot_git = path.join(".git");
    let staged = path.join(".git.fixture-copy");
    std::fs::copy(&dot_git, &staged)?;
    std::fs::rename(&staged, &dot_git)?;
    let before = world.state(&path)?;

    assert_eq!(world.deliver(Send::replay(K))?, created(&path));
    assert_eq!(world.state(&path)?, before, "plain reuse changed nothing");

    world.sql("DELETE FROM worktrees;")?;
    assert_recreate_block(&world.deliver(Send::replay(K))?)?;
    Ok(())
}
