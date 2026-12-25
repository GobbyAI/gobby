//! Contracts for the daemon's definition workspace binding.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gobby_agents::workspaces::definition_binding::{
    DefinitionBindingRequest, DefinitionWorkspaceBinding, WorkspaceUnavailable,
};
use gobby_core::postgres_pool::{Pool, PoolSettings, TransactionError};
use gobby_daemon::agent_workspaces::AgentWorkspaceBinding;
use gobby_templates::{AgentDefinitionIdentity, AgentDefinitionPin, AgentRegistryRevision};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use tempfile::TempDir;

use crate::fixture_database::migrated_database;

#[path = "agent_workspaces_persistent.rs"]
mod persistent;

pub(super) const PROJECT: &str = "a1000000-0000-4000-8000-000000000001";
const OTHER_PROJECT: &str = "a1000000-0000-4000-8000-000000000002";
pub(super) const SESSION: &str = "a2000000-0000-4000-8000-000000000001";
pub(super) const OTHER_SESSION: &str = "a2000000-0000-4000-8000-000000000002";
pub(super) const NAME: &str = "_fixture-workspaces";
pub(super) const DEFINITION: &str = "fixture-editor.v2";

pub(super) struct Fixture {
    pub(super) pool: Arc<Pool>,
    temp: TempDir,
}

impl Fixture {
    pub(super) fn root(&self) -> PathBuf {
        self.temp.path().join("workspaces")
    }

    pub(super) async fn bind(
        &self,
        root: &Path,
        request: &DefinitionBindingRequest,
    ) -> Result<String, WorkspaceUnavailable> {
        let binding = AgentWorkspaceBinding::new(root.to_path_buf());
        self.pool
            .transaction(None, async |tx| {
                Ok::<_, TransactionError>(binding.bind_unchanged(tx, request).await)
            })
            .await
            .expect("workspace binding transaction")
    }

    async fn rebind(
        &self,
        root: &Path,
        request: &DefinitionBindingRequest,
    ) -> Result<String, WorkspaceUnavailable> {
        let binding = AgentWorkspaceBinding::new(root.to_path_buf());
        self.pool
            .transaction(None, async |tx| {
                Ok::<_, TransactionError>(binding.rebind(tx, request).await.map(|bound| bound.dir))
            })
            .await
            .expect("workspace rebind transaction")
    }

    async fn assert_refused(&self, root: &Path, request: &DefinitionBindingRequest, case: &str) {
        assert!(
            self.bind(root, request).await.is_err(),
            "bind_unchanged accepted {case}"
        );
        assert!(
            self.rebind(root, request).await.is_err(),
            "rebind accepted {case}"
        );
    }
}

pub(super) fn fixture(test: impl AsyncFnOnce(Fixture)) {
    let url = database_url_for_tests().expect("isolated hub URL");
    let guard =
        check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None).expect("isolated hub");
    let database = migrated_database(&guard).expect("migrate the workspace fixture");
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-agent-workspaces".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )
    .expect("workspace fixture pool");
    let temp = tempfile::tempdir().expect("temporary workspace root");
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("workspace fixture runtime")
        .block_on(async {
            seed(&pool).await;
            test(Fixture {
                pool: Arc::new(pool),
                temp,
            })
            .await;
        });
    database.teardown().expect("drop the workspace fixture");
}

async fn seed(pool: &Pool) {
    pool.get()
        .await
        .expect("workspace fixture connection")
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash)
               VALUES ('a3000000-0000-4000-8000-000000000001', 'workspaces@example.test', 'Synthetic', 'synthetic');
             INSERT INTO machines (id, hostname, owner_user_id)
               VALUES ('a4000000-0000-4000-8000-000000000001', 'workspace-fixture', 'a3000000-0000-4000-8000-000000000001');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', '{NAME}');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
               VALUES ('{SESSION}', 'workspace-first', 'a4000000-0000-4000-8000-000000000001', 'claude', '{PROJECT}', 7, 'active'),
                      ('{OTHER_SESSION}', 'workspace-second', 'a4000000-0000-4000-8000-000000000001', 'claude', '{PROJECT}', 8, 'active');"
        ))
        .await
        .expect("seed project and sessions");
}

fn request() -> DefinitionBindingRequest {
    DefinitionBindingRequest {
        session_id: SESSION.into(),
        machine_id: String::new(),
        project_id: PROJECT.into(),
        seq_num: 7,
        definition: None,
        persistent: false,
    }
}

pub(super) fn named_request() -> DefinitionBindingRequest {
    DefinitionBindingRequest {
        definition: Some(AgentDefinitionPin {
            identity: AgentDefinitionIdentity {
                id: "a5000000-0000-4000-8000-000000000001".into(),
                name: DEFINITION.into(),
                project_id: Some(PROJECT.into()),
                step_workflow_id: None,
            },
            revision: AgentRegistryRevision {
                agents: 1,
                agent_step_workflows: 1,
            },
            definition_hash: "fixture-definition".into(),
        }),
        ..request()
    }
}

fn receipt_path(root: &Path) -> PathBuf {
    root.join(format!("{NAME}.git"))
        .join("workspace-project.json")
}

fn write_receipt(root: &Path, contents: &str) -> PathBuf {
    let path = receipt_path(root);
    fs::create_dir_all(path.parent().expect("receipt directory"))
        .expect("create receipt directory");
    fs::write(&path, contents).expect("write existing receipt");
    path
}

fn expected_receipt() -> Value {
    json!({"project_id": PROJECT, "name": NAME})
}

#[test]
fn workspace_rebind_creates_ephemeral_folder_and_receipt() {
    fixture(async |fixture| {
        let root = fixture.root();
        let expected = root.join(NAME).join(DEFINITION).join("session-7");
        let dir = fixture
            .rebind(&root, &named_request())
            .await
            .expect("first bind");
        assert_eq!(dir, expected.to_str().expect("UTF-8 fixture path"));
        assert!(expected.is_dir());
        let marker = receipt_path(&root);
        let original = fs::read(&marker).expect("written receipt");
        assert_eq!(
            serde_json::from_slice::<Value>(&original).expect("receipt JSON"),
            expected_receipt()
        );
        assert_eq!(
            fixture
                .rebind(&root, &named_request())
                .await
                .expect("second bind"),
            dir
        );
        assert_eq!(fs::read(marker).expect("read receipt again"), original);
    });
}

#[test]
fn workspace_reuses_a_python_spaced_receipt_and_normalizes_root_text() {
    fixture(async |fixture| {
        let root = fixture.root();
        let contents = format!(r#"{{"project_id": "{PROJECT}", "name": "{NAME}"}}"#);
        let marker = write_receipt(&root, &contents);
        let supplied = PathBuf::from(format!("{}/./", root.display()));
        let expected = root.join(NAME).join("default/session-7");
        let dir = fixture
            .bind(&supplied, &request())
            .await
            .expect("bind with Python receipt");
        assert_eq!(dir, expected.to_str().expect("UTF-8 fixture path"));
        assert!(expected.is_dir());
        assert_eq!(
            fs::read_to_string(marker).expect("read existing receipt"),
            contents
        );
    });
}

#[test]
fn workspace_preserves_session_files_and_gives_another_session_its_own_folder() {
    fixture(async |fixture| {
        let root = fixture.root();
        let first = fixture
            .bind(&root, &request())
            .await
            .expect("first session bind");
        let note = Path::new(&first).join("notes.txt");
        fs::write(&note, "keep this session's files").expect("write first session note");
        assert_eq!(
            fixture
                .bind(&root, &request())
                .await
                .expect("same session bind"),
            first
        );
        let other = DefinitionBindingRequest {
            session_id: OTHER_SESSION.into(),
            seq_num: 8,
            ..request()
        };
        let second = fixture
            .bind(&root, &other)
            .await
            .expect("second session bind");
        assert_eq!(
            Path::new(&second),
            root.join(NAME).join("default/session-8")
        );
        assert!(!Path::new(&second).join("notes.txt").exists());
        assert_eq!(
            fs::read_to_string(note).expect("read first note"),
            "keep this session's files"
        );
    });
}

#[test]
fn workspace_refuses_unsafe_or_unregistered_project_names_before_creating_paths() {
    fixture(async |fixture| {
        let root = fixture.root();
        let unregistered = DefinitionBindingRequest {
            project_id: OTHER_PROJECT.into(),
            ..request()
        };
        fixture
            .assert_refused(&root, &unregistered, "unregistered project")
            .await;
        let client = fixture
            .pool
            .get()
            .await
            .expect("workspace fixture connection");
        for name in [
            "",
            ".hidden",
            "../escaped",
            "bad/name",
            "bad\\name",
            "folder.GIT",
            "11111111111141118111111111111111",
            "11111111-1111-4111-8111-111111111111",
        ] {
            client
                .execute(
                    "UPDATE projects SET name = $1 WHERE id = $2::text::uuid",
                    &[&name, &PROJECT],
                )
                .await
                .expect("seed unsafe project name");
            fixture
                .assert_refused(&root, &request(), &format!("project name {name:?}"))
                .await;
            assert!(!root.exists(), "{name:?} created a workspace root");
        }
        assert!(!fixture.temp.path().join("escaped").exists());
    });
}

#[test]
fn workspace_refuses_case_collisions_without_creating_paths() {
    fixture(async |fixture| {
        fixture
            .pool
            .get()
            .await
            .expect("workspace fixture connection")
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
                &[&OTHER_PROJECT, &NAME.to_ascii_uppercase()],
            )
            .await
            .expect("seed case-colliding project");
        let root = fixture.root();
        fixture
            .assert_refused(&root, &request(), "case-colliding project")
            .await;
        assert!(!root.exists());
    });
}

#[test]
fn workspace_refuses_a_folder_without_a_receipt() {
    fixture(async |fixture| {
        let root = fixture.root();
        let existing = root.join(NAME);
        fs::create_dir_all(&existing).expect("existing project folder");
        let note = existing.join("notes.txt");
        fs::write(&note, "unowned workspace").expect("write note");
        fixture
            .assert_refused(&root, &request(), "project folder without receipt")
            .await;
        assert_eq!(
            fs::read_to_string(note).expect("read note"),
            "unowned workspace"
        );
        assert!(!receipt_path(&root).exists());
        assert!(!existing.join("default").exists());
    });
}

#[test]
fn workspace_refuses_foreign_or_invalid_receipts_without_rewriting_them() {
    fixture(async |fixture| {
        let root = fixture.root();
        let foreign = json!({"project_id": OTHER_PROJECT, "name": NAME}).to_string();
        let unexpected = json!({"project_id": PROJECT, "name": NAME, "extra": true}).to_string();
        for contents in [&foreign, &unexpected, "{ broken JSON"] {
            let marker = write_receipt(&root, contents);
            fixture.assert_refused(&root, &request(), contents).await;
            assert_eq!(
                fs::read_to_string(marker).expect("read untouched receipt"),
                contents
            );
            assert!(!root.join(NAME).exists());
        }
    });
}

#[test]
fn workspace_replaces_a_null_receipt_when_the_project_folder_is_absent() {
    fixture(async |fixture| {
        let root = fixture.root();
        let marker = write_receipt(&root, "null");
        let dir = fixture
            .bind(&root, &request())
            .await
            .expect("bind over null receipt");
        assert_eq!(Path::new(&dir), root.join(NAME).join("default/session-7"));
        assert!(Path::new(&dir).is_dir());
        let receipt = fs::read(marker).expect("read replacement receipt");
        assert_eq!(
            serde_json::from_slice::<Value>(&receipt).expect("receipt JSON"),
            expected_receipt()
        );
    });
}

#[test]
fn workspace_preserves_a_null_receipt_when_the_project_folder_exists() {
    fixture(async |fixture| {
        let root = fixture.root();
        let marker = write_receipt(&root, "null");
        let existing = root.join(NAME);
        fs::create_dir(&existing).expect("existing project folder");
        let note = existing.join("notes.txt");
        fs::write(&note, "existing files").expect("write note");
        fixture
            .assert_refused(
                &root,
                &request(),
                "null receipt with an existing project folder",
            )
            .await;
        assert_eq!(
            fs::read_to_string(marker).expect("read untouched receipt"),
            "null"
        );
        assert_eq!(
            fs::read_to_string(note).expect("read note"),
            "existing files"
        );
        assert!(!existing.join("default").exists());
    });
}

#[cfg(unix)]
#[test]
fn workspace_refuses_symlinked_project_paths_and_receipts() {
    use std::os::unix::fs::symlink;

    fixture(async |fixture| {
        let outside = fixture.temp.path().join("outside");
        fs::create_dir(&outside).expect("create outside directory");
        let note = outside.join("notes.txt");
        fs::write(&note, "outside files").expect("write outside note");
        let root = fixture.root();
        symlink(&outside, &root).expect("symlink workspace root");
        fixture
            .assert_refused(&root, &request(), "symlinked root")
            .await;
        fs::remove_file(&root).expect("remove root symlink");
        fs::create_dir(&root).expect("create real root");
        let git_dir = root.join(format!("{NAME}.git"));
        symlink(&outside, &git_dir).expect("symlink project Git directory");
        fixture
            .assert_refused(&root, &request(), "symlinked project Git directory")
            .await;
        assert!(git_dir.is_symlink());
        fs::remove_file(git_dir).expect("remove Git directory symlink");

        let contents = expected_receipt().to_string();
        let receipt = write_receipt(&root, &contents);
        let project_dir = root.join(NAME);
        symlink(&outside, &project_dir).expect("symlink project folder with valid receipt");
        fixture
            .assert_refused(&root, &request(), "symlinked project folder")
            .await;
        assert!(project_dir.is_symlink());
        fs::remove_file(project_dir).expect("remove project folder symlink");

        fs::remove_file(&receipt).expect("remove real receipt");
        let outside_receipt = outside.join("valid-receipt.json");
        fs::write(&outside_receipt, &contents).expect("write valid outside receipt");
        symlink(&outside_receipt, &receipt).expect("symlink receipt");
        fixture
            .assert_refused(&root, &request(), "symlinked project receipt")
            .await;
        assert!(receipt.is_symlink());
        assert_eq!(
            fs::read_to_string(outside_receipt).expect("read outside receipt"),
            contents
        );
        assert_eq!(
            fs::read_to_string(note).expect("read outside note"),
            "outside files"
        );
        assert_eq!(fs::read_dir(outside).expect("outside directory").count(), 2);
    });
}

#[cfg(unix)]
#[test]
fn workspace_refuses_symlinks_at_the_session_folder_and_its_parent() {
    use std::os::unix::fs::symlink;

    fixture(async |fixture| {
        let root = fixture.root();
        let contents = expected_receipt().to_string();
        let receipt = write_receipt(&root, &contents);
        let outside = fixture.temp.path().join("outside");
        let project_dir = root.join(NAME);
        fs::create_dir(&outside).expect("create outside directory");
        fs::create_dir(&project_dir).expect("create project folder");
        let definition_dir = project_dir.join("default");
        symlink(&outside, &definition_dir).expect("symlink definition folder");
        fixture
            .assert_refused(&root, &request(), "symlinked definition folder")
            .await;
        assert!(definition_dir.is_symlink());
        assert_eq!(
            fs::read_dir(&outside).expect("outside directory").count(),
            0
        );

        fs::remove_file(&definition_dir).expect("remove definition symlink");
        fs::create_dir(&definition_dir).expect("create real definition folder");
        let note = outside.join("notes.txt");
        fs::write(&note, "outside files").expect("write outside note");
        let session_dir = definition_dir.join("session-7");
        symlink(&outside, &session_dir).expect("symlink session folder");
        fixture
            .assert_refused(&root, &request(), "symlinked session folder")
            .await;
        assert_eq!(
            fs::read_link(&session_dir).expect("read session symlink"),
            outside
        );
        assert_eq!(
            fs::read_dir(&outside).expect("outside directory").count(),
            1
        );
        assert_eq!(
            fs::read_to_string(note).expect("read outside note"),
            "outside files"
        );
        assert_eq!(
            fs::read_to_string(receipt).expect("read untouched receipt"),
            contents
        );
    });
}

#[test]
fn workspace_refuses_unsafe_definition_names() {
    fixture(async |fixture| {
        let root = fixture.root();
        let project_dir = root.join(NAME);
        for name in ["../escaped", ".hidden", "_hidden", "bad/name", "bad\\name"] {
            let mut request = named_request();
            request
                .definition
                .as_mut()
                .expect("synthetic pin")
                .identity
                .name = name.into();
            fixture
                .assert_refused(&root, &request, &format!("definition name {name:?}"))
                .await;
            assert!(
                !project_dir.exists()
                    || fs::read_dir(&project_dir)
                        .expect("inspect project folder")
                        .next()
                        .is_none(),
                "{name:?} created a directory under the project"
            );
            assert!(
                !root.join("escaped").exists(),
                "{name:?} escaped the project"
            );
        }
    });
}

async fn spawn_grants(
    fixture: &Fixture,
    request: &DefinitionBindingRequest,
    extra: &[PathBuf],
    allow_external_checkout: bool,
    read_all_workspaces: bool,
) -> Result<gobby_agents::workspaces::spawn_grants::SpawnWorkspaceGrants, WorkspaceUnavailable> {
    use gobby_agents::workspaces::spawn_grants::SpawnWorkspaceRequest;

    let binding = AgentWorkspaceBinding::new(fixture.root());
    let request = SpawnWorkspaceRequest {
        binding: request,
        local_machine_id: "a4000000-0000-4000-8000-000000000001".parse().unwrap(),
        allow_external_checkout,
        read_all_workspaces,
        allow_managed_binaries: false,
        extra_write_paths: extra,
    };
    fixture
        .pool
        .transaction(None, async |tx| {
            Ok::<_, TransactionError>(binding.bind_spawn(tx, &request).await)
        })
        .await
        .expect("spawn workspace transaction")
}

#[test]
fn spawn_workspace_binds_seat_and_clears_stale_epic_authority() {
    fixture(async |fixture| {
        let root = fixture.root();
        let project = root.join(NAME);
        let seat = project.join("default/session-7");
        let stale_epic = project.join("epics/epic-11");
        let unrelated = fixture.temp.path().join("build-cache");
        let client = fixture.pool.get().await.expect("fixture connection");
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables)
                 VALUES ($1::text::uuid, $2)",
                &[
                    &SESSION,
                    &json!({"_agent_workspace_epic_dir": stale_epic, "keep": 1}),
                ],
            )
            .await
            .expect("seed stale workspace scope");
        drop(client);

        let grants = spawn_grants(
            &fixture,
            &request(),
            &[stale_epic.clone(), unrelated.clone(), unrelated.clone()],
            false,
            false,
        )
        .await
        .expect("an admitted fresh seat receives workspace grants");
        assert!(seat.is_dir());
        assert!(!stale_epic.exists());
        assert_eq!(grants.reads, [seat.clone(), project.join("README.md")]);
        assert_eq!(grants.writes.as_slice(), std::slice::from_ref(&seat));
        assert_eq!(grants.extra_write_paths, [unrelated, seat.clone()]);
        let client = fixture.pool.get().await.expect("fixture connection");
        let row = client
            .query_one(
                "SELECT variables FROM session_variables WHERE session_id = $1::text::uuid",
                &[&SESSION],
            )
            .await
            .expect("read authoritative workspace binding");
        assert_eq!(
            row.get::<_, Value>(0),
            json!({
                "_agent_workspace_dir": seat,
                "_agent_workspace_epic_dir": null,
                "_agent_workspace_persistent": false,
                "_agent_workspace_definition": "default",
                "_agent_workspace_injected": false,
                "keep": 1,
            })
        );
    });
}

#[cfg(unix)]
#[test]
fn spawn_workspace_rejects_aliased_project_read_without_widening_writes() {
    fixture(async |fixture| {
        let root = fixture.root();
        let project = root.join(NAME);
        let request = named_request();
        fixture
            .bind(&root, &request)
            .await
            .expect("seed project workspace");
        let outside = fixture.temp.path().join("private-readme");
        fs::write(&outside, "outside the workspace").unwrap();
        let readme = project.join("README.md");
        std::os::unix::fs::symlink(&outside, &readme).unwrap();
        assert!(
            spawn_grants(&fixture, &request, &[], false, false)
                .await
                .is_err()
        );
        fs::remove_file(&readme).unwrap();

        let grants = spawn_grants(&fixture, &request, &[], false, true)
            .await
            .expect("admitted broad read capability supplies only broad read scope");
        let seat = project.join(DEFINITION).join("session-7");
        assert_eq!(grants.reads, [root]);
        assert_eq!(grants.writes.as_slice(), std::slice::from_ref(&seat));
        assert_eq!(grants.extra_write_paths, [seat]);
    });
}

#[test]
fn spawn_workspace_grants_only_the_registered_checkout_with_external_authority() {
    fixture(async |fixture| {
        let checkout = fixture.temp.path().canonicalize().unwrap().join("checkout");
        fs::create_dir(&checkout).unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(&checkout)
                .status()
                .unwrap()
                .success()
        );
        let client = fixture.pool.get().await.expect("fixture connection");
        client
            .batch_execute(&format!(
                "INSERT INTO tasks (id, project_id, title, seq_num)
                 VALUES ('a6000000-0000-4000-8000-000000000001', '{PROJECT}', 'Checkout fixture', 1);"
            ))
            .await
            .expect("seed checkout task");
        client
            .execute(
                "INSERT INTO worktrees (id, project_id, machine_id, task_id, worktree_path)
                 VALUES ('a7000000-0000-4000-8000-000000000001', $1::text::uuid,
                     'a4000000-0000-4000-8000-000000000001', 'a6000000-0000-4000-8000-000000000001', $2)",
                &[&PROJECT, &checkout.to_str().unwrap()],
            )
            .await
            .expect("seed registered checkout");
        client
            .batch_execute(&format!(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                     provider, prompt, task_id, worktree_id)
                 VALUES ('a8000000-0000-4000-8000-000000000001', 'a4000000-0000-4000-8000-000000000001',
                     '{OTHER_SESSION}', '{SESSION}', 'claude', 'fixture',
                     'a6000000-0000-4000-8000-000000000001', 'a7000000-0000-4000-8000-000000000001');
                 UPDATE sessions SET agent_run_id = 'a8000000-0000-4000-8000-000000000001'
                 WHERE id = '{SESSION}';"
            ))
            .await
            .expect("bind the session to the registered run checkout");
        drop(client);

        let request = request();
        let restricted = spawn_grants(&fixture, &request, &[], false, false)
            .await
            .expect("bind a seat without external checkout grants");
        assert!(!restricted.extra_write_paths.contains(&checkout));
        let admitted = spawn_grants(&fixture, &request, &[], true, false)
            .await
            .expect("bind a seat with external checkout grants");
        assert!(admitted.extra_write_paths.contains(&checkout));
        assert!(!admitted.reads.contains(&checkout));
        assert!(!admitted.writes.contains(&checkout));

        #[cfg(unix)]
        {
            let alias = checkout.with_file_name("checkout-alias");
            std::os::unix::fs::symlink(&checkout, &alias).unwrap();
            for path in [&alias, &checkout] {
                let connection = fixture.pool.get().await.unwrap();
                connection
                    .execute(
                        "UPDATE worktrees SET worktree_path = $1 WHERE id = 'a7000000-0000-4000-8000-000000000001'",
                        &[&path.to_str().unwrap()],
                    )
                    .await
                    .unwrap();
                drop(connection);
                if path == &alias {
                    let aliased = spawn_grants(&fixture, &request, &[], true, false)
                        .await
                        .unwrap();
                    assert_eq!(aliased, restricted);
                }
            }
        }

        let connection = fixture.pool.get().await.unwrap();
        connection
            .batch_execute(
                "INSERT INTO machines (id, hostname, owner_user_id)
                 SELECT 'a4000000-0000-4000-8000-000000000002', 'foreign-workspace-fixture', owner_user_id
                 FROM machines WHERE id = 'a4000000-0000-4000-8000-000000000001';
                 UPDATE worktrees SET machine_id = 'a4000000-0000-4000-8000-000000000002'
                 WHERE id = 'a7000000-0000-4000-8000-000000000001';",
            )
            .await
            .unwrap();
        drop(connection);
        let foreign = spawn_grants(&fixture, &request, &[], true, false)
            .await
            .unwrap();
        assert!(!foreign.extra_write_paths.contains(&checkout));

        let connection = fixture.pool.get().await.unwrap();
        connection
            .execute(
                "UPDATE worktrees SET status = 'merged', machine_id = 'a4000000-0000-4000-8000-000000000001' WHERE id = 'a7000000-0000-4000-8000-000000000001'",
                &[],
            )
            .await
            .unwrap();
        drop(connection);
        let stale = spawn_grants(&fixture, &request, &[], true, false)
            .await
            .unwrap();
        assert!(!stale.extra_write_paths.contains(&checkout));
    });
}

#[test]
fn spawn_workspace_uses_the_persistent_owner_and_read_only_history() {
    fixture(async |fixture| {
        let mut request = named_request();
        request.persistent = true;
        let project = fixture.root().join(NAME);
        let definition = project.join(DEFINITION);
        let current = definition.join("current");
        let history = definition.join("history");
        fixture
            .bind(&fixture.root(), &request)
            .await
            .expect("seed persistent owner via the definition binder");
        fs::create_dir_all(&history).unwrap();
        let grants = spawn_grants(&fixture, &request, &[], false, false)
            .await
            .expect("the same seat reuses its persistent owner");
        assert_eq!(
            grants.reads,
            [current.clone(), project.join("README.md"), history]
        );
        assert_eq!(grants.writes.as_slice(), std::slice::from_ref(&current));
        assert_eq!(grants.extra_write_paths, [current]);
    });
}
