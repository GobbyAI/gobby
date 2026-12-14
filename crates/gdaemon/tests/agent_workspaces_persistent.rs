//! Persistent definition workspace contracts through the daemon binding.

use super::{
    DEFINITION, Fixture, NAME, OTHER_PROJECT, OTHER_SESSION, PROJECT, SESSION, expected_receipt,
    fixture, named_request, write_receipt,
};
use gobby_agents::workspaces::definition_binding::{
    DefinitionBindingRequest, DefinitionWorkspaceBinding, WorkspaceUnavailable,
};
use gobby_core::postgres_pool::TransactionError;
use gobby_daemon::agent_workspaces::AgentWorkspaceBinding;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

const THIRD_SESSION: &str = "a2000000-0000-4000-8000-000000000003";
const OTHER_NAME: &str = "fixture-other-workspaces";

struct Workspace {
    root: PathBuf,
    definition: PathBuf,
    owner_file: PathBuf,
}

impl Workspace {
    fn new(root: PathBuf, project: &str) -> Self {
        Self {
            definition: root.join(project).join(DEFINITION),
            owner_file: root
                .join(format!("{project}.git"))
                .join("workspace-owners")
                .join(format!("{DEFINITION}.json")),
            root,
        }
    }

    fn seed_project_receipt(&self) {
        write_receipt(&self.root, &expected_receipt().to_string());
    }

    fn current(&self) -> PathBuf {
        self.definition.join("current")
    }

    fn archive(&self, name: &str) -> PathBuf {
        self.definition.join("history").join(name)
    }

    fn seed_owner(&self, state: &Value) {
        self.seed_owner_text(&state.to_string());
    }

    fn seed_owner_text(&self, text: &str) {
        fs::create_dir_all(self.owner_file.parent().expect("owner file parent"))
            .expect("create owner file parent");
        fs::write(&self.owner_file, text).expect("write owner file");
    }

    fn assert_owner(&self, session: &str, seq: i32) {
        let data = fs::read(&self.owner_file).expect("read owner file");
        let actual: Value = serde_json::from_slice(&data).expect("parse owner file");
        assert_eq!(actual, owner(session, seq));
    }
}

fn request(session: &str, seq_num: i32) -> DefinitionBindingRequest {
    DefinitionBindingRequest {
        session_id: session.into(),
        seq_num,
        persistent: true,
        ..named_request()
    }
}

fn owner(session: &str, seq: i32) -> Value {
    json!({"owner": session, "seq": seq})
}

fn pending(archive: &str, next_owner: &str, seq: i32) -> Value {
    json!({
        "owner": SESSION,
        "seq": 7,
        "pending": {"archive": archive, "owner": next_owner, "seq": seq}
    })
}

fn write_note(dir: &Path, text: &str) {
    fs::create_dir_all(dir).expect("create note folder");
    fs::write(dir.join("notes.txt"), text).expect("write workspace note");
}

fn assert_note(dir: &Path, text: &str) {
    assert_eq!(
        fs::read_to_string(dir.join("notes.txt")).expect("read workspace note"),
        text,
        "note in {}",
        dir.display()
    );
}

async fn seed_session(fixture: &Fixture, session: &str, project: &str, seq_num: i32) {
    fixture.pool.get().await.expect("workspace fixture connection")
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
             VALUES ($1::text::uuid, $1, 'a4000000-0000-4000-8000-000000000001', 'claude', $2::text::uuid, $3, 'active')",
            &[&session, &project, &seq_num],
        )
        .await
        .expect("seed additional workspace session");
}

async fn set_status(fixture: &Fixture, session: &str, status: &str) {
    fixture
        .pool
        .get()
        .await
        .expect("workspace fixture connection")
        .execute(
            "UPDATE sessions SET status = $2 WHERE id = $1::text::uuid",
            &[&session, &status],
        )
        .await
        .expect("update workspace session status");
}

async fn claim(
    fixture: &Fixture,
    root: &Path,
    request: &DefinitionBindingRequest,
) -> Result<String, WorkspaceUnavailable> {
    let binding = AgentWorkspaceBinding::new(root.to_path_buf());
    fixture
        .pool
        .transaction(None, async |tx| {
            let result = binding.rebind(tx, request).await;
            if let Ok(bound) = &result {
                // The activation caller publishes authority in the same transaction as the bind.
                let variables = json!({
                    "_agent_type": DEFINITION,
                    "_agent_workspace_dir": bound.dir,
                });
                tx.execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, $2)
                 ON CONFLICT (session_id) DO UPDATE SET variables = EXCLUDED.variables",
                &[&request.session_id, &variables],
            ).await?;
            }
            Ok::<_, TransactionError>(result.map(|bound| bound.dir))
        })
        .await
        .expect("commit persistent workspace activation")
}

#[test]
fn concurrent_binds_admit_only_one_live_owner() {
    fixture(async |fixture| {
        let workspace = Workspace::new(fixture.root(), NAME);
        let first = request(SESSION, 7);
        let second = request(OTHER_SESSION, 8);
        let (a, b) = tokio::join!(
            claim(&fixture, &workspace.root, &first),
            claim(&fixture, &workspace.root, &second),
        );
        assert_eq!(
            usize::from(a.is_ok()) + usize::from(b.is_ok()),
            1,
            "{a:?}, {b:?}"
        );
        let (winner, session, seq, loser) = if a.is_ok() {
            (a, SESSION, 7, second)
        } else {
            (b, OTHER_SESSION, 8, first)
        };
        assert_eq!(
            Path::new(&winner.expect("winning bind")),
            workspace.current()
        );
        workspace.assert_owner(session, seq);
        fixture
            .assert_refused(
                &workspace.root,
                &loser,
                "concurrent loser while winner is live",
            )
            .await;
    });
}

#[test]
fn owners_in_different_projects_resume_in_separate_current_folders() {
    fixture(async |fixture| {
        fixture
            .pool
            .get()
            .await
            .expect("workspace fixture connection")
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
                &[&OTHER_PROJECT, &OTHER_NAME],
            )
            .await
            .expect("seed separate project");
        seed_session(&fixture, THIRD_SESSION, OTHER_PROJECT, 7).await;
        let first = Workspace::new(fixture.root(), NAME);
        let second = Workspace::new(fixture.root(), OTHER_NAME);
        let a = request(SESSION, 7);
        let mut b = request(THIRD_SESSION, 7);
        b.project_id = OTHER_PROJECT.into();
        b.definition
            .as_mut()
            .expect("synthetic pin")
            .identity
            .project_id = Some(OTHER_PROJECT.into());
        let first_dir = claim(&fixture, &first.root, &a)
            .await
            .expect("first project owns its folder");
        let second_dir = claim(&fixture, &second.root, &b)
            .await
            .expect("second project owns its folder");
        assert_eq!(Path::new(&first_dir), first.current());
        assert_eq!(Path::new(&second_dir), second.current());
        write_note(&first.current(), "first project");
        write_note(&second.current(), "second project");
        assert_eq!(
            fixture
                .bind(&first.root, &a)
                .await
                .expect("resume first owner"),
            first_dir
        );
        assert_eq!(
            fixture
                .bind(&second.root, &b)
                .await
                .expect("resume second owner"),
            second_dir
        );
        assert_note(&first.current(), "first project");
        assert_note(&second.current(), "second project");
        first.assert_owner(SESSION, 7);
        second.assert_owner(THIRD_SESSION, 7);
    });
}

#[test]
fn live_owner_is_refused_then_rotation_preserves_the_archive() {
    fixture(async |fixture| {
        let workspace = Workspace::new(fixture.root(), NAME);
        let first = request(SESSION, 7);
        let second = request(OTHER_SESSION, 8);
        claim(&fixture, &workspace.root, &first)
            .await
            .expect("initial owner binds");
        write_note(&workspace.current(), "first owner's file");
        fixture
            .assert_refused(&workspace.root, &second, "a live owner")
            .await;
        workspace.assert_owner(SESSION, 7);
        assert_note(&workspace.current(), "first owner's file");
        assert!(!workspace.archive("session-7").exists());

        set_status(&fixture, SESSION, "closed").await;
        let dir = claim(&fixture, &workspace.root, &second)
            .await
            .expect("rotation after owner closes");
        assert_eq!(Path::new(&dir), workspace.current());
        workspace.assert_owner(OTHER_SESSION, 8);
        assert_note(&workspace.archive("session-7"), "first owner's file");
        assert_eq!(
            fs::read_dir(workspace.current())
                .expect("read new current")
                .count(),
            0
        );
    });
}

#[test]
fn pending_rotation_replays_from_every_filesystem_stage() {
    fixture(async |fixture| {
        for stage in ["before-rename", "after-rename", "after-new-current"] {
            let workspace = Workspace::new(fixture.root().join(stage), NAME);
            workspace.seed_project_receipt();
            workspace.seed_owner(&pending("session-7", OTHER_SESSION, 8));
            let archive = workspace.archive("session-7");
            match stage {
                "before-rename" => write_note(&workspace.current(), stage),
                "after-rename" => write_note(&archive, stage),
                _ => {
                    write_note(&archive, stage);
                    fs::create_dir(workspace.current()).expect("seed empty current");
                }
            }
            let next = request(OTHER_SESSION, 8);
            let dir = fixture
                .bind(&workspace.root, &next)
                .await
                .expect("recover pending rotation");
            assert_eq!(Path::new(&dir), workspace.current(), "{stage}");
            workspace.assert_owner(OTHER_SESSION, 8);
            assert_note(&archive, stage);
            assert_eq!(
                fixture
                    .bind(&workspace.root, &next)
                    .await
                    .expect("resume after replay"),
                dir
            );
            assert_eq!(
                fs::read_dir(archive.parent().expect("history"))
                    .expect("read history")
                    .count(),
                1
            );
            assert_eq!(
                fs::read_dir(workspace.current())
                    .expect("read current")
                    .count(),
                0
            );
        }
    });
}

#[test]
fn replay_for_another_session_is_followed_by_the_requesters_rotation() {
    fixture(async |fixture| {
        seed_session(&fixture, THIRD_SESSION, PROJECT, 9).await;
        let workspace = Workspace::new(fixture.root(), NAME);
        workspace.seed_project_receipt();
        workspace.seed_owner(&pending("session-7", OTHER_SESSION, 8));
        write_note(&workspace.current(), "first owner's file");

        let dir = fixture
            .bind(&workspace.root, &request(THIRD_SESSION, 9))
            .await
            .expect("replay and rotate again");
        assert_eq!(Path::new(&dir), workspace.current());
        workspace.assert_owner(THIRD_SESSION, 9);
        assert_note(&workspace.archive("session-7"), "first owner's file");
        assert!(workspace.archive("session-8").is_dir());
        assert_eq!(
            fs::read_dir(workspace.archive("session-8"))
                .expect("replayed owner's archive")
                .count(),
            0
        );
    });
}

#[test]
fn returning_owner_keeps_each_prior_archive() {
    fixture(async |fixture| {
        seed_session(&fixture, THIRD_SESSION, PROJECT, 9).await;
        let workspace = Workspace::new(fixture.root(), NAME);
        let rotations = [
            (SESSION, 7, "A first"),
            (OTHER_SESSION, 8, "B first"),
            (SESSION, 7, "A second"),
            (THIRD_SESSION, 9, "C first"),
            (SESSION, 7, "A third"),
            (OTHER_SESSION, 8, "B second"),
        ];
        for (index, (session, seq, note)) in rotations.into_iter().enumerate() {
            set_status(&fixture, session, "active").await;
            let dir = claim(&fixture, &workspace.root, &request(session, seq))
                .await
                .expect("bind rotating owner");
            assert_eq!(Path::new(&dir), workspace.current());
            workspace.assert_owner(session, seq);
            if index == 3 {
                assert_note(&workspace.archive("session-7"), "A second");
                assert_note(&workspace.archive("session-7.1"), "A first");
            }
            write_note(&workspace.current(), note);
            set_status(&fixture, session, "closed").await;
        }
        assert_note(&workspace.archive("session-7"), "A third");
        assert_note(&workspace.archive("session-7.1"), "A first");
        assert_note(&workspace.archive("session-7.2"), "A second");
        assert_note(&workspace.archive("session-8"), "B first");
        assert_note(&workspace.archive("session-9"), "C first");
        assert_note(&workspace.current(), "B second");
    });
}

#[test]
fn rotation_refuses_non_integer_recorded_sequence_without_writing_pending() {
    fixture(async |fixture| {
        let workspace = Workspace::new(fixture.root(), NAME);
        workspace.seed_project_receipt();
        write_note(&workspace.current(), "preserve current");
        for seq in [
            json!("7"),
            json!(7.5),
            json!(true),
            json!(false),
            Value::Null,
        ] {
            let state = json!({"owner": SESSION, "seq": seq}).to_string();
            workspace.seed_owner_text(&state);
            fixture
                .assert_refused(
                    &workspace.root,
                    &request(OTHER_SESSION, 8),
                    &format!("recorded sequence {seq}"),
                )
                .await;
            assert_eq!(
                fs::read_to_string(&workspace.owner_file).expect("read owner file"),
                state
            );
            assert_note(&workspace.current(), "preserve current");
            assert!(!workspace.definition.join("history").exists());
        }
    });
}

#[test]
fn incomplete_pending_journals_leave_current_and_ownership_untouched() {
    fixture(async |fixture| {
        let workspace = Workspace::new(fixture.root(), NAME);
        workspace.seed_project_receipt();
        write_note(&workspace.current(), "preserve current");
        for (field, journal) in [
            ("missing owner", json!({"archive": "session-7", "seq": 8})),
            (
                "missing seq",
                json!({"archive": "session-7", "owner": OTHER_SESSION}),
            ),
            (
                "empty owner",
                json!({"archive": "session-7", "owner": "", "seq": 8}),
            ),
            (
                "numeric owner",
                json!({"archive": "session-7", "owner": 1, "seq": 8}),
            ),
            (
                "text seq",
                json!({"archive": "session-7", "owner": OTHER_SESSION, "seq": "8"}),
            ),
            (
                "true seq",
                json!({"archive": "session-7", "owner": OTHER_SESSION, "seq": true}),
            ),
            (
                "false seq",
                json!({"archive": "session-7", "owner": OTHER_SESSION, "seq": false}),
            ),
        ] {
            let state = json!({"owner": SESSION, "seq": 7, "pending": journal}).to_string();
            workspace.seed_owner_text(&state);
            fixture
                .assert_refused(&workspace.root, &request(OTHER_SESSION, 8), field)
                .await;
            assert_eq!(
                fs::read_to_string(&workspace.owner_file).expect("read owner file"),
                state
            );
            assert_note(&workspace.current(), "preserve current");
            assert!(!workspace.definition.join("history").exists());
        }
    });
}

#[test]
fn pending_replay_collision_keeps_both_copies() {
    fixture(async |fixture| {
        let workspace = Workspace::new(fixture.root(), NAME);
        workspace.seed_project_receipt();
        let state = pending("session-7", OTHER_SESSION, 8).to_string();
        workspace.seed_owner_text(&state);
        let archive = workspace.archive("session-7");
        write_note(&workspace.current(), "keep current");
        write_note(&archive, "keep archive");

        fixture
            .assert_refused(
                &workspace.root,
                &request(OTHER_SESSION, 8),
                "pending replay collision",
            )
            .await;
        assert_eq!(
            fs::read_to_string(&workspace.owner_file).expect("read owner file"),
            state
        );
        assert_note(&workspace.current(), "keep current");
        assert_note(&archive, "keep archive");
    });
}

#[test]
fn legacy_folder_collision_keeps_both_copies() {
    fixture(async |fixture| {
        let workspace = Workspace::new(fixture.root(), NAME);
        workspace.seed_project_receipt();
        workspace.seed_owner(&owner(SESSION, 7));
        let old = workspace.definition.join("session-8");
        let archive = workspace.archive("session-8");
        write_note(&old, "keep old folder");
        write_note(&archive, "keep existing archive");

        fixture
            .assert_refused(
                &workspace.root,
                &request(SESSION, 7),
                "legacy folder collision",
            )
            .await;
        workspace.assert_owner(SESSION, 7);
        assert_note(&old, "keep old folder");
        assert_note(&archive, "keep existing archive");
        assert!(!workspace.current().exists());
    });
}

#[test]
fn pending_replay_refuses_bad_archive_names() {
    fixture(async |fixture| {
        let workspace = Workspace::new(fixture.root(), NAME);
        workspace.seed_project_receipt();
        write_note(&workspace.current(), "keep current");
        for name in ["../escaped", "session-7.1", "not-an-archive"] {
            let state = pending(name, OTHER_SESSION, 8).to_string();
            workspace.seed_owner_text(&state);
            fixture
                .assert_refused(&workspace.root, &request(OTHER_SESSION, 8), name)
                .await;
            assert_note(&workspace.current(), "keep current");
            assert_eq!(
                fs::read_to_string(&workspace.owner_file).expect("read owner file"),
                state
            );
            assert!(!workspace.definition.join("history").exists());
            assert!(!workspace.definition.join("escaped").exists());
        }
    });
}

#[test]
fn pending_replay_refuses_when_both_current_and_archive_are_missing() {
    fixture(async |fixture| {
        let workspace = Workspace::new(fixture.root(), NAME);
        workspace.seed_project_receipt();
        let state = pending("session-7", OTHER_SESSION, 8).to_string();
        workspace.seed_owner_text(&state);
        fixture
            .assert_refused(
                &workspace.root,
                &request(OTHER_SESSION, 8),
                "missing replay source and archive",
            )
            .await;
        assert!(!workspace.current().exists());
        assert!(!workspace.archive("session-7").exists());
        assert_eq!(
            fs::read_to_string(&workspace.owner_file).expect("read owner file"),
            state
        );
    });
}

#[test]
fn invalid_ownership_files_are_refused_and_left_unchanged() {
    fixture(async |fixture| {
        let workspace = Workspace::new(fixture.root(), NAME);
        workspace.seed_project_receipt();
        write_note(&workspace.current(), "keep current");
        let archive = workspace.archive("session-6");
        write_note(&archive, "keep archive");
        for contents in ["null", "{ broken JSON"] {
            workspace.seed_owner_text(contents);
            fixture
                .assert_refused(&workspace.root, &request(OTHER_SESSION, 8), contents)
                .await;
            assert_eq!(
                fs::read_to_string(&workspace.owner_file).expect("read owner file"),
                contents
            );
            assert_note(&workspace.current(), "keep current");
            assert_note(&archive, "keep archive");
        }
    });
}

#[test]
fn unowned_current_with_files_is_refused_and_empty_current_is_claimed() {
    fixture(async |fixture| {
        let workspace = Workspace::new(fixture.root(), NAME);
        workspace.seed_project_receipt();
        let next = request(SESSION, 7);
        write_note(&workspace.current(), "unowned file");
        fixture
            .assert_refused(&workspace.root, &next, "non-empty unowned current")
            .await;
        assert_note(&workspace.current(), "unowned file");
        assert!(!workspace.owner_file.exists());
        fs::remove_file(workspace.current().join("notes.txt")).expect("empty the fixture current");

        let dir = fixture
            .bind(&workspace.root, &next)
            .await
            .expect("claim empty current");
        assert_eq!(Path::new(&dir), workspace.current());
        workspace.assert_owner(SESSION, 7);
        assert!(!workspace.definition.join("history").exists());
    });
}

#[test]
fn legacy_session_folders_move_to_history_and_other_entries_stay() {
    fixture(async |fixture| {
        let workspace = Workspace::new(fixture.root(), NAME);
        workspace.seed_project_receipt();
        let legacy_a = workspace.definition.join("session-4");
        let legacy_b = workspace.definition.join("session-5");
        let unrelated = workspace.definition.join("session-not-a-number");
        let plain_file = workspace.definition.join("session-6");
        write_note(&legacy_a, "first legacy folder");
        write_note(&legacy_b, "second legacy folder");
        write_note(&unrelated, "unrelated folder");
        fs::write(&plain_file, "regular file").expect("seed matching regular file");

        let dir = fixture
            .bind(&workspace.root, &request(SESSION, 7))
            .await
            .expect("migrate legacy folders");
        assert_eq!(Path::new(&dir), workspace.current());
        workspace.assert_owner(SESSION, 7);
        assert_note(&workspace.archive("session-4"), "first legacy folder");
        assert_note(&workspace.archive("session-5"), "second legacy folder");
        assert!(!legacy_a.exists());
        assert!(!legacy_b.exists());
        assert_note(&unrelated, "unrelated folder");
        assert_eq!(
            fs::read_to_string(plain_file).expect("read regular file"),
            "regular file"
        );
    });
}

#[cfg(unix)]
#[test]
fn persistent_workspace_refuses_symlinks_without_writing_behind_them() {
    use std::os::unix::fs::symlink;

    fixture(async |fixture| {
        for case in [
            "definition",
            "history",
            "current",
            "archive",
            "replay-archive",
            "legacy",
            "owners",
            "ownership-file",
        ] {
            let workspace = Workspace::new(fixture.root().join(case), NAME);
            workspace.seed_project_receipt();
            let outside = fixture.temp.path().join(format!("outside-{case}"));
            write_note(&outside, "outside file");
            let mut next = request(SESSION, 7);
            let mut outside_owner = None;
            let (link, target) = match case {
                "owners" | "ownership-file" => {
                    let file = outside.join(format!("{DEFINITION}.json"));
                    let state = owner(SESSION, 7).to_string();
                    fs::write(&file, &state).expect("write valid outside owner file");
                    outside_owner = Some((file.clone(), state));
                    if case == "owners" {
                        (
                            workspace
                                .owner_file
                                .parent()
                                .expect("owners folder")
                                .to_path_buf(),
                            outside.clone(),
                        )
                    } else {
                        (workspace.owner_file.clone(), file)
                    }
                }
                "definition" => {
                    workspace.seed_owner(&owner(SESSION, 7));
                    (workspace.definition.clone(), outside.clone())
                }
                "archive" => {
                    next = request(OTHER_SESSION, 8);
                    workspace.seed_owner(&owner(SESSION, 7));
                    write_note(&workspace.current(), "preserve old current");
                    (workspace.archive("session-7"), outside.clone())
                }
                "replay-archive" => {
                    next = request(OTHER_SESSION, 8);
                    workspace.seed_owner(&pending("session-7", OTHER_SESSION, 8));
                    fs::create_dir_all(workspace.current()).expect("create empty current");
                    (workspace.archive("session-7"), outside.clone())
                }
                _ => {
                    workspace.seed_owner(&owner(SESSION, 7));
                    let link = match case {
                        "history" => {
                            write_note(
                                &workspace.definition.join("session-6"),
                                "preserve legacy folder",
                            );
                            workspace.definition.join("history")
                        }
                        "current" => workspace.current(),
                        _ => workspace.definition.join("session-6"),
                    };
                    (link, outside.clone())
                }
            };
            fs::create_dir_all(link.parent().expect("symlink parent"))
                .expect("create symlink parent");
            symlink(&target, &link).expect("create workspace symlink");
            fixture.assert_refused(&workspace.root, &next, case).await;

            assert_eq!(
                fs::read_link(&link).expect("read preserved symlink"),
                target,
                "{case}"
            );
            assert_note(&outside, "outside file");
            assert_eq!(
                fs::read_dir(&outside).expect("read outside folder").count(),
                1 + usize::from(outside_owner.is_some()),
                "{case}"
            );
            if let Some((file, state)) = outside_owner {
                assert_eq!(
                    fs::read_to_string(file).expect("read outside owner file"),
                    state
                );
            } else if case == "replay-archive" {
                assert_eq!(
                    fs::read_to_string(&workspace.owner_file).expect("read pending journal"),
                    pending("session-7", OTHER_SESSION, 8).to_string()
                );
                assert_eq!(
                    fs::read_dir(workspace.current())
                        .expect("read current")
                        .count(),
                    0
                );
            } else {
                workspace.assert_owner(SESSION, 7);
            }
            if case == "history" {
                assert_note(
                    &workspace.definition.join("session-6"),
                    "preserve legacy folder",
                );
            }
            if case == "archive" {
                assert_note(&workspace.current(), "preserve old current");
            }
        }
    });
}

#[test]
fn transaction_rollback_preserves_rotation_and_the_next_bind_resumes() {
    fixture(async |fixture| {
        let workspace = Workspace::new(fixture.root(), NAME);
        workspace.seed_project_receipt();
        workspace.seed_owner(&owner(SESSION, 7));
        write_note(&workspace.current(), "old owner files");
        let next = request(OTHER_SESSION, 8);
        let binding = AgentWorkspaceBinding::new(workspace.root.clone());
        let result = fixture
            .pool
            .transaction(None, async |tx| {
                let rebind = binding
                    .rebind(tx, &next)
                    .await
                    .expect("bind before transaction rollback");
                assert_eq!(Path::new(&rebind.dir), workspace.current());
                Err::<(), _>(TransactionError::Aborted)
            })
            .await;
        assert!(matches!(result, Err(TransactionError::Aborted)));
        binding
            .rollback(())
            .await
            .expect("workspace rollback is a no-op");
        workspace.assert_owner(OTHER_SESSION, 8);
        let archive = workspace.archive("session-7");
        assert_note(&archive, "old owner files");
        assert!(workspace.current().is_dir());
        let resumed = fixture
            .bind(&workspace.root, &next)
            .await
            .expect("resume after rollback");
        assert_eq!(Path::new(&resumed), workspace.current());
        workspace.assert_owner(OTHER_SESSION, 8);
        assert_eq!(
            fs::read_dir(archive.parent().expect("history"))
                .expect("read history")
                .count(),
            1
        );
    });
}

#[test]
fn persistent_lock_is_held_until_the_callers_transaction_ends() {
    fixture(async |fixture| {
        let workspace = Workspace::new(fixture.root(), NAME);
        let binding = AgentWorkspaceBinding::new(workspace.root.clone());
        let session = request(SESSION, 7);
        let key = format!("persistent-workspace:{PROJECT}:{DEFINITION}");
        let contender = fixture
            .pool
            .get()
            .await
            .expect("checkout competing connection");
        let probe = "SELECT pg_try_advisory_xact_lock(hashtext($1))";
        fixture
            .pool
            .transaction(None, async |tx| {
                let dir = binding
                    .bind_unchanged(tx, &session)
                    .await
                    .expect("bind with caller transaction open");
                assert_eq!(Path::new(&dir), workspace.current());
                let acquired: bool = contender
                    .query_one(probe, &[&key])
                    .await
                    .expect("probe while binding transaction is open")
                    .get(0);
                assert!(!acquired);
                Ok::<_, TransactionError>(())
            })
            .await
            .expect("commit binding transaction");
        let acquired: bool = contender
            .query_one(probe, &[&key])
            .await
            .expect("probe after commit")
            .get(0);
        assert!(acquired);
    });
}

#[test]
fn live_owner_matches_either_identity_field_and_requires_a_folder() {
    fixture(async |fixture| {
        let workspace = Workspace::new(fixture.root(), NAME);
        workspace.seed_project_receipt();
        let next = request(SESSION, 7);
        let client = fixture
            .pool
            .get()
            .await
            .expect("workspace fixture connection");
        let upsert = "INSERT INTO session_variables (session_id, variables)
                      VALUES ($1::text::uuid, $2)
                      ON CONFLICT (session_id) DO UPDATE SET variables = EXCLUDED.variables";
        for (case, variables) in [
            (
                "matching definition",
                json!({
                    "_agent_type": DEFINITION,
                    "_agent_workspace_dir": "different-folder"
                }),
            ),
            (
                "matching folder",
                json!({
                    "_agent_type": "fixture-other-definition",
                    "_agent_workspace_dir": workspace.current().to_str().expect("UTF-8 fixture path")
                }),
            ),
        ] {
            client
                .execute(upsert, &[&OTHER_SESSION, &variables])
                .await
                .expect("seed live owner identity");
            fixture.assert_refused(&workspace.root, &next, case).await;
            assert!(!workspace.current().exists(), "{case}");
            assert!(!workspace.owner_file.exists(), "{case}");
        }
        let variables = json!({"_agent_type": DEFINITION});
        client
            .execute(upsert, &[&OTHER_SESSION, &variables])
            .await
            .expect("remove the live owner's folder variable");
        let dir = fixture
            .bind(&workspace.root, &next)
            .await
            .expect("live session without a workspace folder does not block");
        assert_eq!(Path::new(&dir), workspace.current());
        workspace.assert_owner(SESSION, 7);
    });
}

#[test]
fn unsafe_persistent_definition_names_are_refused_before_the_receipt() {
    fixture(async |fixture| {
        let root = fixture.root();
        for name in ["../escaped", ".hidden", "_hidden", "bad/name", "bad\\name"] {
            let mut request = request(SESSION, 7);
            request
                .definition
                .as_mut()
                .expect("synthetic pin")
                .identity
                .name = name.into();
            fixture
                .assert_refused(
                    &root,
                    &request,
                    &format!("persistent definition name {name:?}"),
                )
                .await;
            assert!(!root.exists(), "{name:?} created a workspace root");
        }
    });
}

#[cfg(unix)]
#[test]
fn returning_owner_skips_numbered_archive_symlinks() {
    use std::os::unix::fs::symlink;

    fixture(async |fixture| {
        let workspace = Workspace::new(fixture.root(), NAME);
        workspace.seed_project_receipt();
        workspace.seed_owner(&owner(SESSION, 7));
        let archive = workspace.archive("session-7");
        write_note(&workspace.current(), "current owner files");
        write_note(&archive, "older archive files");

        let outside = fixture.temp.path().join("outside-numbered-archive");
        let missing = fixture.temp.path().join("missing-numbered-archive");
        write_note(&outside, "outside file");
        let existing_link = workspace.archive("session-7.1");
        let dangling_link = workspace.archive("session-7.2");
        symlink(&outside, &existing_link).expect("symlink numbered archive");
        symlink(&missing, &dangling_link).expect("symlink to a missing target");

        let dir = fixture
            .bind(&workspace.root, &request(OTHER_SESSION, 8))
            .await
            .expect("rotate past both numbered symlinks");
        assert_eq!(Path::new(&dir), workspace.current());
        assert_eq!(
            fs::read_dir(workspace.current())
                .expect("read new current")
                .count(),
            0
        );
        workspace.assert_owner(OTHER_SESSION, 8);
        assert_note(&archive, "current owner files");
        assert_note(&workspace.archive("session-7.3"), "older archive files");
        assert_eq!(
            fs::read_link(existing_link).expect("read existing-target symlink"),
            outside
        );
        assert_eq!(
            fs::read_link(dangling_link).expect("read dangling symlink"),
            missing
        );
        assert_note(&outside, "outside file");
        assert_eq!(
            fs::read_dir(&outside)
                .expect("read outside directory")
                .count(),
            1
        );
        assert!(!missing.exists());
    });
}
