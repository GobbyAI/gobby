use std::path::Path;
use std::process::Command;

use anyhow::{Result, ensure};
use gobby_core::family::{FramePublisher, PublishRefused};
use gobby_core::session_variables::{SessionVariableMutation, advisory_lock_keys};
use gobby_tasks::close::envelope::{
    CloseEnvelope, finalize_close_envelope, prepare_close_envelope,
};

use super::await_window::{Gated, Seen};
use super::{
    CALLER, CHILD, Checkout, Client, GUARDED, MACHINE, Mutex, OPERATOR, PROJECT, Scripted, Value,
    closed, fs, json, with_close_database,
};

fn git(checkout: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .current_dir(checkout)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(args)
        .output()?;
    ensure!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
}

async fn checkout(client: &Client) -> Result<Checkout> {
    let root = std::env::temp_dir().join(format!("gobby-close-envelope-{}", uuid::Uuid::new_v4()));
    let mut checkout = Checkout(root);
    fs::create_dir(&checkout.0)?;
    checkout.0 = checkout.0.canonicalize()?;
    git(&checkout.0, &["init", "--initial-branch=trunk"])?;
    client
        .execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path)
         VALUES ($1::text::uuid, $2::text::uuid, $3)",
            &[&MACHINE, &PROJECT, &checkout.0.to_str().unwrap()],
        )
        .await?;
    Ok(checkout)
}

fn envelope<'a>() -> CloseEnvelope<'a> {
    CloseEnvelope {
        task_id: CHILD,
        session_id: Some(CALLER),
        machine_id: MACHINE,
        reason: "done",
        commit_sha: None,
        project_path: None,
        superseded_by: None,
        expected_closure_revision: None,
    }
}

async fn configured_close_policy(
    client: &Client,
    project: Option<&str>,
    name: &str,
    branch: Value,
) -> Result<()> {
    let definition = json!({
        "effects": [{
            "type": "set_variable",
            "variable": "project_policy",
            "value": {"integration_branch": branch}
        }]
    });
    client
        .execute(
            "INSERT INTO rule_definitions
               (id, project_id, name, enabled, priority, definition_json, source)
             VALUES (gen_random_uuid(), $1::text::uuid, $2, true, 10, $3, 'installed')",
            &[&project, &name, &definition],
        )
        .await?;
    Ok(())
}

async fn close_branch_fixture(client: &Client) -> Result<(Checkout, String, String)> {
    let checkout = checkout(client).await?;
    let repo = &checkout.0;
    git(repo, &["commit", "--allow-empty", "-m", "base"])?;
    let base = git(repo, &["rev-parse", "HEAD"])?;
    fs::write(repo.join("delivered.txt"), "linked change\n")?;
    git(repo, &["add", "delivered.txt"])?;
    git(repo, &["commit", "-m", "deliver"])?;
    let linked = git(repo, &["rev-parse", "HEAD"])?;
    client
        .execute(
            "UPDATE tasks SET commits = $2 WHERE id = $1::text::uuid",
            &[&CHILD, &json!([&linked])],
        )
        .await?;
    Ok((checkout, base, linked))
}

#[test]
fn configured_close_branch_ignores_checkout_and_same_name_tag() -> Result<()> {
    with_close_database(async |client, pool| {
        let (checkout, base, linked) = close_branch_fixture(&client).await?;
        let repo = &checkout.0;
        git(repo, &["branch", "delivery", &linked])?;
        git(repo, &["branch", "default-delivery", &base])?;
        git(repo, &["tag", "delivery", &base])?;
        configured_close_policy(
            &client,
            None,
            "synthetic-integration",
            json!("default-delivery"),
        )
        .await?;
        configured_close_policy(
            &client,
            Some(PROJECT),
            "synthetic-integration",
            json!("delivery"),
        )
        .await?;
        configured_close_policy(
            &client,
            Some(super::FOREIGN_PROJECT),
            "synthetic-foreign",
            json!("absent"),
        )
        .await?;
        configured_close_policy(
            &client,
            Some(PROJECT),
            "synthetic-disabled-integration",
            json!("absent"),
        )
        .await?;
        client
            .execute(
                "UPDATE rule_definitions SET enabled = false WHERE name = $1",
                &[&"synthetic-disabled-integration"],
            )
            .await?;
        let mut request = envelope();
        request.project_path = Some(repo);
        request.commit_sha = Some(&linked);
        git(repo, &["checkout", "--detach", &base])?;
        let detached = prepare_close_envelope(&pool, &request).await?;
        assert_eq!(detached.snapshot.facts["integration_ancestry"], true);
        assert_eq!(
            detached.snapshot.facts["candidate_paths"],
            json!(["delivered.txt"])
        );

        git(repo, &["checkout", "-b", "unrelated", &base])?;
        let attached = prepare_close_envelope(&pool, &request).await?;
        assert_eq!(attached.snapshot.facts["integration_ancestry"], true);
        assert_eq!(
            attached.snapshot.facts["candidate_paths"],
            detached.snapshot.facts["candidate_paths"]
        );
        client
            .execute(
                "UPDATE rule_definitions SET deleted_at = now()
                 WHERE project_id = $1::text::uuid AND name = $2",
                &[&PROJECT, &"synthetic-integration"],
            )
            .await?;
        git(repo, &["checkout", "trunk"])?;
        let global = prepare_close_envelope(&pool, &request).await?;
        assert_eq!(global.snapshot.facts["integration_ancestry"], false);
        Ok(())
    })
}

#[test]
fn unconfigured_close_branch_preserves_attached_and_detached_behavior() -> Result<()> {
    with_close_database(async |client, pool| {
        let (checkout, _, linked) = close_branch_fixture(&client).await?;
        let repo = &checkout.0;
        let mut request = envelope();
        request.project_path = Some(repo);
        request.commit_sha = Some(&linked);
        for name in ["synthetic-disabled", "synthetic-deleted"] {
            configured_close_policy(&client, Some(PROJECT), name, json!("absent")).await?;
        }
        client
            .batch_execute(
                "UPDATE rule_definitions SET enabled = false WHERE name = 'synthetic-disabled';
                 UPDATE rule_definitions SET deleted_at = now() WHERE name = 'synthetic-deleted'",
            )
            .await?;
        let attached = prepare_close_envelope(&pool, &request).await?;
        assert_eq!(attached.snapshot.facts["integration_ancestry"], true);
        client
            .execute(
                "INSERT INTO rule_definitions
                   (id, project_id, name, enabled, priority, definition_json, source)
                 VALUES (gen_random_uuid(), $1::text::uuid, 'synthetic-other-policy',
                         true, 10, $2, 'installed')",
                &[
                    &PROJECT,
                    &json!({"effects": [{
                        "type": "set_variable",
                        "variable": "project_policy",
                        "value": {"security_paths": []}
                    }]}),
                ],
            )
            .await?;
        let missing_key = prepare_close_envelope(&pool, &request).await?;
        assert_eq!(
            missing_key.snapshot.facts["project_policy"],
            json!({"security_paths": []})
        );
        assert_eq!(missing_key.snapshot.facts["integration_ancestry"], true);
        git(repo, &["checkout", "--detach", &linked])?;
        let detached = prepare_close_envelope(&pool, &request).await?;
        assert_eq!(detached.snapshot.facts["integration_ancestry"], false);
        Ok(())
    })
}

#[test]
fn configured_close_branch_requires_linked_ancestry_in_that_branch() -> Result<()> {
    with_close_database(async |client, pool| {
        let (checkout, base, linked) = close_branch_fixture(&client).await?;
        let repo = &checkout.0;
        git(repo, &["branch", "delivery", &base])?;
        configured_close_policy(
            &client,
            Some(PROJECT),
            "synthetic-integration",
            json!("delivery"),
        )
        .await?;
        let mut request = envelope();
        request.project_path = Some(repo);
        request.commit_sha = Some(&linked);
        let preview = prepare_close_envelope(&pool, &request).await?;
        assert_eq!(
            preview.snapshot.facts["candidate_covers_linked_commits"],
            true
        );
        assert_eq!(preview.snapshot.facts["integration_ancestry"], false);
        Ok(())
    })
}

#[test]
fn configured_close_branch_refuses_malformed_or_unresolvable_authority() -> Result<()> {
    with_close_database(async |client, pool| {
        let (checkout, _, linked) = close_branch_fixture(&client).await?;
        let repo = &checkout.0;
        let mut request = envelope();
        request.project_path = Some(repo);
        request.commit_sha = Some(&linked);
        git(repo, &["tag", "delivery", &linked])?;
        git(
            repo,
            &["update-ref", "refs/remotes/origin/delivery", &linked],
        )?;
        configured_close_policy(
            &client,
            Some(PROJECT),
            "synthetic-integration",
            json!("delivery"),
        )
        .await?;
        let unresolved = prepare_close_envelope(&pool, &request).await;
        assert!(matches!(
            unresolved,
            Err(super::CloseRefusal::SnapshotUnavailable(
                "The configured integration branch does not resolve to a local branch."
            ))
        ));
        Ok(())
    })
}

#[test]
fn configured_close_branch_refuses_malformed_values() -> Result<()> {
    with_close_database(async |client, pool| {
        let (checkout, _, linked) = close_branch_fixture(&client).await?;
        let mut request = envelope();
        request.project_path = Some(&checkout.0);
        request.commit_sha = Some(&linked);
        for value in [
            json!("bad..name"),
            json!(null),
            json!(12),
            json!(""),
            json!("-delivery"),
            json!("refs/heads/delivery"),
        ] {
            configured_close_policy(
                &client,
                Some(PROJECT),
                "synthetic-integration",
                value.clone(),
            )
            .await?;
            let malformed = prepare_close_envelope(&pool, &request).await;
            assert!(
                matches!(
                    malformed,
                    Err(super::CloseRefusal::SnapshotUnavailable(
                        "The configured integration branch is not a valid local branch name."
                    ))
                ),
                "expected malformed branch refusal for {value}"
            );
            client
                .execute(
                    "DELETE FROM rule_definitions WHERE name = $1",
                    &[&"synthetic-integration"],
                )
                .await?;
        }
        Ok(())
    })
}

#[test]
fn configured_close_branch_refuses_conflicting_policy() -> Result<()> {
    with_close_database(async |client, pool| {
        let (checkout, _, linked) = close_branch_fixture(&client).await?;
        let repo = &checkout.0;
        git(repo, &["branch", "delivery", &linked])?;
        for (name, branch) in [("synthetic-one", "delivery"), ("synthetic-two", "trunk")] {
            configured_close_policy(&client, Some(PROJECT), name, json!(branch)).await?;
        }
        let mut request = envelope();
        request.project_path = Some(repo);
        request.commit_sha = Some(&linked);
        let conflict = prepare_close_envelope(&pool, &request).await;
        assert!(matches!(
            conflict,
            Err(super::CloseRefusal::SnapshotUnavailable(
                "The installed project policy is unavailable for integration branch resolution."
            ))
        ));
        Ok(())
    })
}

#[test]
fn configured_close_branch_move_during_decision_stales_close() -> Result<()> {
    with_close_database(async |client, pool| {
        let (checkout, _, linked) = close_branch_fixture(&client).await?;
        let repo = &checkout.0;
        git(repo, &["branch", "delivery", &linked])?;
        git(repo, &["commit", "--allow-empty", "-m", "branch advance"])?;
        let advanced = git(repo, &["rev-parse", "HEAD"])?;
        configured_close_policy(
            &client,
            Some(PROJECT),
            "synthetic-integration",
            json!("delivery"),
        )
        .await?;
        let mut request = envelope();
        request.project_path = Some(repo);
        request.commit_sha = Some(&linked);
        let fixture = repo.clone();
        let evaluator = Scripted::new(move |snapshot| {
            if super::task_id(snapshot) == CHILD {
                git(&fixture, &["update-ref", "refs/heads/delivery", &advanced]).unwrap();
            }
            Ok(super::allow(snapshot))
        });
        let outcome = finalize_close_envelope(&pool, &request, &evaluator, None).await;
        assert!(
            matches!(outcome, Err(super::CloseRefusal::Stale(_))),
            "{outcome:?}"
        );
        assert!(!closed(&client, CHILD).await?.0);
        Ok(())
    })
}

#[test]
fn configured_close_branch_policy_change_during_decision_stales_close() -> Result<()> {
    with_close_database(async |client, pool| {
        let (checkout, _, linked) = close_branch_fixture(&client).await?;
        // Let Git rehydration see the changed setting before an ancestor can replay the leaf.
        client
            .execute(
                "UPDATE tasks SET parent_task_id = NULL WHERE id = $1::text::uuid",
                &[&CHILD],
            )
            .await?;
        let repo = &checkout.0;
        git(repo, &["branch", "delivery", &linked])?;
        git(repo, &["branch", "new-delivery", &linked])?;
        configured_close_policy(
            &client,
            Some(PROJECT),
            "synthetic-integration",
            json!("delivery"),
        )
        .await?;
        let mut request = envelope();
        request.project_path = Some(repo);
        request.commit_sha = Some(&linked);
        // A retarget to the same tip and a retarget to an invalid setting both stale the
        // old decision. The latter would be a malformed-setting refusal on a fresh close.
        for value in ["'\"new-delivery\"'", "'null'"] {
            let evaluator = Gated::write(
                &client,
                &pool,
                1,
                format!(
                    "UPDATE rule_definitions
                     SET definition_json = jsonb_set(definition_json,
                         '{{effects,0,value,integration_branch}}', {value})
                     WHERE name = 'synthetic-integration'"
                ),
            );
            let outcome = finalize_close_envelope(&pool, &request, &evaluator, None).await;
            assert_eq!(evaluator.seen(), Some(Seen::Write(Ok(1))));
            assert!(
                matches!(outcome, Err(super::CloseRefusal::Stale(_))),
                "changed to {value}: {outcome:?}"
            );
            assert!(!closed(&client, CHILD).await?.0);
        }
        Ok(())
    })
}

/// The HTTP close applies no task protections; this path keeps them.
#[test]
fn a_caller_bound_by_protections_may_not_close_a_protected_task() -> Result<()> {
    with_close_database(async |client, pool| {
        let checkout = checkout(&client).await?;
        fs::create_dir(checkout.0.join(".gobby"))?;
        fs::write(
            checkout.0.join(".gobby/project.json"),
            r#"{"task_protection_policy":{"labels":["synthetic-guard"]}}"#,
        )?;
        client
            .execute(
                "UPDATE tasks SET labels = $1 WHERE id = $2::text::uuid",
                &[&json!(["synthetic-guard"]), &CHILD],
            )
            .await?;
        let evaluator = Scripted::allowing();
        let guarded = CloseEnvelope {
            session_id: Some(GUARDED),
            ..envelope()
        };
        let refusal = finalize_close_envelope(&pool, &guarded, &evaluator, None)
            .await
            .expect_err("a protected task closed");
        assert_eq!(refusal.code(), "task_protected", "{refusal}");
        assert!(evaluator.evaluated().is_empty());
        assert!(!closed(&client, CHILD).await?.0);
        Ok(())
    })
}

#[test]
fn close_fences_a_distinct_claimants_missing_ledger_through_the_write() -> Result<()> {
    with_close_database(async |client, pool| {
        let claimant = OPERATOR.parse()?;
        client
            .execute(
                "UPDATE tasks SET claimed_by_session_id = $2 WHERE id = $1::text::uuid",
                &[&CHILD, &claimant],
            )
            .await?;
        assert!(
            client
                .query_opt(
                    "SELECT 1 FROM session_variables WHERE session_id = $1",
                    &[&claimant],
                )
                .await?
                .is_none()
        );
        let [key]: [String; 1] = advisory_lock_keys(&SessionVariableMutation {
            session_id: claimant,
        })
        .try_into()
        .expect("one session ledger key");
        // At the exact write boundary, the first ledger insert must still be excluded.
        client
            .batch_execute(&format!(
                r"
            CREATE FUNCTION assert_claimant_ledger_fenced() RETURNS trigger LANGUAGE plpgsql AS $$
            DECLARE owner_key bigint := hashtext('{key}');
            BEGIN
                IF NOT EXISTS (
                    SELECT 1 FROM pg_locks WHERE pid = pg_backend_pid()
                     AND locktype = 'advisory' AND granted AND mode = 'ExclusiveLock'
                     AND objsubid = 1 AND classid = ((owner_key >> 32) & 4294967295)::oid
                     AND objid = (owner_key & 4294967295)::oid
                ) THEN
                    RAISE EXCEPTION 'claimant ledger is writable during close';
                END IF;
                RETURN NEW;
            END;
            $$;
            CREATE TRIGGER assert_claimant_ledger_fenced BEFORE UPDATE OF closed_at ON tasks
            FOR EACH ROW WHEN (OLD.id = '{CHILD}' AND NEW.closed_at IS NOT NULL)
            EXECUTE FUNCTION assert_claimant_ledger_fenced();
        "
            ))
            .await?;
        let outcome =
            finalize_close_envelope(&pool, &envelope(), &Scripted::allowing(), None).await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert!(closed(&client, CHILD).await?.0);
        Ok(())
    })
}

#[test]
fn preview_uses_per_commit_scope_and_attributed_dirty_paths() -> Result<()> {
    with_close_database(async |client, pool| {
        let checkout = checkout(&client).await?;
        let repo = &checkout.0;
        fs::write(repo.join("tracked.txt"), "base\n")?;
        git(repo, &["add", "tracked.txt"])?;
        git(repo, &["commit", "-m", "base"])?;
        fs::write(repo.join("tracked.txt"), "change\n")?;
        git(repo, &["commit", "-am", "change"])?;
        let first = git(repo, &["rev-parse", "--short", "HEAD"])?;
        fs::write(repo.join("tracked.txt"), "base\n")?;
        fs::write(repo.join("survives.txt"), "added\n")?;
        git(repo, &["add", "tracked.txt", "survives.txt"])?;
        git(repo, &["commit", "-m", "follow-up"])?;
        let full = git(repo, &["rev-parse", "HEAD"])?;
        let short = git(repo, &["rev-parse", "--short", "HEAD"])?;
        client
            .execute(
                "UPDATE tasks SET commits = $2 WHERE id = $1::text::uuid",
                &[&CHILD, &json!([&first])],
            )
            .await?;
        fs::write(
            repo.join("tracked.txt"),
            "uncommitted edit on linked path\n",
        )?;
        let mut request = envelope();
        request.project_path = Some(repo);
        request.commit_sha = Some(&short);
        let preview = prepare_close_envelope(&pool, &request).await?;
        assert_eq!(preview.snapshot.task["commits"], json!([&first, &short]));
        let facts = &preview.snapshot.facts;
        assert_eq!(facts["candidate_commit_sha"], json!(full));
        assert_eq!(facts["candidate_covers_linked_commits"], true);
        assert_eq!(facts["integration_ancestry"], true);
        assert_eq!(facts["candidate_paths_available"], true);
        assert_eq!(
            facts["candidate_paths"],
            json!(["survives.txt", "tracked.txt"])
        );
        assert_eq!(facts["attribution_complete"], true);
        assert_eq!(facts["task_files_clean"], false);
        assert_eq!(
            facts["dirty_checkouts"][repo.to_str().unwrap()],
            json!(["tracked.txt"])
        );
        assert!(!closed(&client, CHILD).await?.0);

        let revision = |snapshot: &super::ClosureSnapshot| {
            use super::{Digest, Sha256, hex};
            hex(&Sha256::digest(serde_json::to_vec(snapshot).unwrap()))
        };
        let expected = revision(&preview.snapshot);
        let evaluator = Scripted::new(move |snapshot| {
            let mut decision = super::allow(snapshot);
            decision.snapshot_revision = revision(snapshot);
            Ok(decision)
        });
        request.expected_closure_revision = Some(&expected);
        fs::write(repo.join("tracked.txt"), "base\n")?;
        let outcome = finalize_close_envelope(&pool, &request, &evaluator, None).await;
        assert!(
            matches!(outcome, Err(super::CloseRefusal::Stale(_))),
            "{outcome:?}"
        );
        assert!(!closed(&client, CHILD).await?.0);
        Ok(())
    })
}

/// RED (#27453): the gate reads no shell entry. A completed call of the attribution owner that
/// still owes its file credit makes the attribution incomplete and is named by its call id and
/// checkout. A credit removes the entry, and ten minutes after the completion, or without a usable
/// completion time, no credit can come any more, so none of these states blocks a close. A call in
/// flight has no completion time.
#[test]
fn an_uncredited_shell_call_blocks_the_close_until_its_credit_or_its_time_ends() -> Result<()> {
    const ROOT: &str = "/fixture/checkout";
    with_close_database(async |client, pool| {
        client
            .execute(
                "UPDATE tasks SET claimed_by_session_id = $2::text::uuid WHERE id = $1::text::uuid",
                &[&CHILD, &CALLER],
            )
            .await?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs_f64();
        let running = json!({"exec-1": {"root": ROOT, "started_at": now}});
        let completed = |at: Value| {
            let mut call = running.clone();
            call["exec-1"]["completed_at"] = at;
            call
        };
        // The task's own step of the credit is owed on the snapshot entry.
        let adoption = json!({"exec-1": {"checkout_root": ROOT, "completed_at": now}});
        let mut seen = Vec::new();
        for (calls, snapshots) in [
            (completed(json!(now)), Value::Null),
            (Value::Null, adoption),
            (running.clone(), Value::Null),
            (completed(json!(now - 601.0)), Value::Null),
            (completed(json!(now + 3_600.0)), Value::Null),
            (completed(json!("unreadable")), Value::Null),
            (completed(Value::Null), Value::Null),
            (Value::Null, Value::Null),
        ] {
            let stored =
                json!({"worktree_shell_calls": calls, "claimed_shell_snapshots": snapshots});
            client
                .execute(
                    "UPDATE session_variables SET variables = variables || $2
                     WHERE session_id = $1::text::uuid",
                    &[&CALLER, &stored],
                )
                .await?;
            let preview = prepare_close_envelope(&pool, &envelope()).await?;
            let facts = &preview.snapshot.facts;
            seen.push((
                facts["attribution_complete"].clone(),
                facts.get("uncredited_calls").cloned(),
            ));
        }
        let clear = (json!(true), Some(json!({})));
        let blocked = (json!(false), Some(json!({ROOT: ["exec-1"]})));
        let mut expected = vec![blocked; 2];
        expected.resize(8, clear);
        assert_eq!(
            seen, expected,
            "credit owed, adoption owed; in flight, time ended, in the future, unreadable, null, \
             credited"
        );
        Ok(())
    })
}

#[derive(Default)]
struct RecordingPublisher(Mutex<Vec<Value>>);

impl FramePublisher for RecordingPublisher {
    fn publish_frames(&self, message: &Value, frames: Vec<String>) -> Result<(), PublishRefused> {
        assert_eq!(frames, [message.to_string()]);
        self.0.lock().unwrap().push(message.clone());
        Ok(())
    }
}

#[test]
fn committed_close_notifies_the_parent_once() -> Result<()> {
    with_close_database(async |client, pool| {
        let row = client
            .query_one(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, status,
                                     prompt, task_id)
             VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, 'codex', 'running',
                     'fixture', $3::text::uuid)
             RETURNING id::text",
                &[&MACHINE, &OPERATOR, &CHILD],
            )
            .await?;
        let run: String = row.try_get(0)?;
        let row = client
            .query_one(
                "SELECT seq_num FROM tasks WHERE id = $1::text::uuid",
                &[&CHILD],
            )
            .await?;
        let number: Option<i32> = row.try_get(0)?;
        let reference = number.map_or_else(|| CHILD.to_owned(), |number| format!("#{number}"));
        let publisher = RecordingPublisher::default();
        let request = envelope();
        prepare_close_envelope(&pool, &request).await?;
        assert!(publisher.0.lock().unwrap().is_empty());
        assert!(
            finalize_close_envelope(&pool, &request, &Scripted::blocking(), Some(&publisher))
                .await
                .is_err()
        );
        assert!(!closed(&client, CHILD).await?.0);
        assert!(publisher.0.lock().unwrap().is_empty());

        finalize_close_envelope(&pool, &request, &Scripted::allowing(), Some(&publisher)).await?;
        assert!(closed(&client, CHILD).await?.0);
        finalize_close_envelope(&pool, &request, &Scripted::allowing(), Some(&publisher)).await?;
        let mut frames = publisher.0.lock().unwrap().clone();
        assert_eq!(
            frames.len(),
            1,
            "one notice for the newly closed task with a live run"
        );
        let timestamp = frames[0]["timestamp"].take();
        assert!(
            timestamp
                .as_str()
                .is_some_and(|stamp| stamp.ends_with("+00:00"))
        );
        assert_eq!(
            frames[0],
            json!({
                "type": "task_event", "event": "task_progress", "task_id": CHILD,
                "timestamp": null, "state": "closed", "ref": reference,
                "parent_session_id": OPERATOR, "run_id": run,
            })
        );
        Ok(())
    })
}

#[test]
fn preview_admits_only_the_reproduced_legacy_version_receipt() -> Result<()> {
    with_close_database(async |client, pool| {
        let checkout = checkout(&client).await?;
        let repo = &checkout.0;
        git(repo, &["symbolic-ref", "HEAD", "refs/heads/0.5.0"])?;
        fs::create_dir_all(repo.join("crates/gcode/src"))?;
        fs::create_dir_all(repo.join("src/gobby/install"))?;
        fs::write(
            repo.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\n",
        )?;
        let release_files = [
            (
                "Cargo.lock",
                "version = 4\n\n[[package]]\nname = \"gobby-code\"\nversion = \"1.2.3\"\n",
            ),
            (
                "crates/gcode/Cargo.toml",
                "[package]\nname = \"gobby-code\"\nversion = \"1.2.3\"\n",
            ),
            (
                "src/gobby/install/version_pins.py",
                "MANAGED_BIN_VERSION_PINS = {\"gcode\": \"1.2.3\"}\n",
            ),
        ];
        for (path, contents) in release_files {
            fs::write(repo.join(path), contents)?;
        }
        fs::write(repo.join("crates/gcode/src/main.rs"), "fn main() {}\n")?;
        git(repo, &["add", "-A"])?;
        git(repo, &["commit", "-m", "base"])?;
        let base = git(repo, &["rev-parse", "HEAD"])?;
        fs::write(
            repo.join("crates/gcode/src/main.rs"),
            "fn main() { println!(\"new\"); }\n",
        )?;
        git(repo, &["commit", "-am", "reviewed change"])?;
        let reviewed = git(repo, &["rev-parse", "HEAD"])?;
        for (path, contents) in release_files {
            fs::write(repo.join(path), contents.replace("1.2.3", "1.2.4"))?;
        }
        let trailer = format!("Gobby-Version-Base: {base}\nGobby-Version-Candidate: {reviewed}");
        git(
            repo,
            &["commit", "-am", "Bump managed version", "-m", &trailer],
        )?;
        let valid = git(repo, &["rev-parse", "HEAD"])?;
        fs::write(
            repo.join("crates/gcode/src/main.rs"),
            "fn main() { println!(\"unexpected\"); }\n",
        )?;
        git(repo, &["commit", "-am", "wrong source tree"])?;
        let tree = git(repo, &["rev-parse", "HEAD^{tree}"])?;
        let forged = git(
            repo,
            &[
                "commit-tree",
                &tree,
                "-p",
                &reviewed,
                "-m",
                "Bump managed version",
                "-m",
                &trailer,
            ],
        )?;
        for bump in [&valid, &forged] {
            let receipt = json!({
                "kind": "landing", "commit_sha": reviewed,
                "facts": {
                    "branch": "0.5.0", "reviewed_sha": reviewed, "integration_base": base,
                    "version_source_commit": reviewed, "version_bump_commit": bump,
                    "landed_tip": bump, "verified_version_transform": true,
                },
            })
            .to_string();
            client
                .execute(
                    "INSERT INTO task_comments (id, task_id, author, author_type, body)
                 VALUES (gen_random_uuid(), $1::text::uuid, 'fixture', 'close_receipt', $2)",
                    &[&CHILD, &receipt],
                )
                .await?;
        }
        let mut request = envelope();
        request.project_path = Some(repo);
        let preview = prepare_close_envelope(&pool, &request).await?;
        let receipts = preview.snapshot.facts["landing_receipts"]
            .as_array()
            .unwrap();
        assert_eq!(
            receipts.len(),
            1,
            "the altered source tree must invalidate its receipt"
        );
        assert_eq!(receipts[0]["facts"]["version_bump_commit"], json!(valid));
        assert_eq!(receipts[0]["facts"]["verified_version_transform"], true);
        Ok(())
    })
}
