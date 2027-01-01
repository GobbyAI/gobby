use super::*;
use gobby_core::admission::Confinement;
use serde_json::{Value, json};
use std::path::Path;
use uuid::Uuid;

const PENDING: &str = "/api/source-control/merge/operator/pending";
const START: &str = "/api/source-control/merge/operator/start";
const RESOLVE: &str = "/api/source-control/merge/operator/resolve";
const APPLY: &str = "/api/source-control/merge/operator/apply";
const ABORT: &str = "/api/source-control/merge/operator/abort";

#[tokio::test]
async fn merge_operator_claims_only_admit_api_keys_and_break_glass() -> Result<()> {
    let family = source_family()?;
    let state = unconfigured_state(PEER)?;
    assert_eq!(family.default_backend(), RouteBackend::Proxy);
    for (method, path) in [
        (Method::GET, PENDING),
        (Method::POST, START),
        (Method::POST, RESOLVE),
        (Method::POST, APPLY),
        (Method::POST, ABORT),
    ] {
        let claims = family.route_claims();
        let claim = claims
            .iter()
            .find(|claim| claim.matches(&method, path, false))
            .ok_or_else(|| anyhow!("missing claim for {method} {path}"))?;
        assert_eq!(claim.path, PathMatch::Exact(path));
        assert_eq!(claim.method.as_ref(), Some(&method));
        assert_eq!(claim.gate, Gate::AfterRefusal);
        assert_eq!(claim.credential, Credential::AfterAuthenticate);
        assert!(!claim.matches(&method, &format!("{path}/other"), false));

        for (caller, admitted) in [
            (
                Caller::ApiKey {
                    user_id: OWNER.into(),
                    machine_id: LOCAL_MACHINE.into(),
                    key_id: IDENTITY.into(),
                },
                true,
            ),
            (Caller::BreakGlass, true),
            (
                Caller::Browser {
                    user_id: OWNER.into(),
                },
                false,
            ),
            (
                Caller::BrowserConfined(Confinement {
                    user_id: OWNER.into(),
                    project_id: PROJECT.into(),
                    session_id: None,
                    run_id: None,
                    expires_at: i64::MAX,
                }),
                false,
            ),
            (Caller::Agent(agent_claims()), false),
        ] {
            let mut request = Request::builder()
                .method(method.clone())
                .uri(path)
                .body(Body::empty())?;
            request.extensions_mut().insert(Admission::Admitted(caller));
            match family.serve_claim(&state, PEER, request).await {
                Ok(_) => assert!(admitted, "unexpected admission for {path}"),
                Err(response) => {
                    assert!(!admitted, "unexpected refusal for {path}");
                    assert_eq!(response.status(), StatusCode::FORBIDDEN);
                }
            }
        }
    }
    Ok(())
}

async fn seed_worktree(
    pool: &Pool,
    root: &Path,
    project: &str,
    machine: &str,
    branch: &str,
) -> Result<Uuid> {
    let id = Uuid::new_v4();
    let root = root.to_str().expect("fixture root is UTF-8");
    pool.get()
        .await?
        .execute(
            "INSERT INTO worktrees (id,project_id,machine_id,worktree_path,branch_name,status)
             VALUES ($1,$2::text::uuid,$3::text::uuid,$4,$5,'active')",
            &[&id, &project, &machine, &root, &branch],
        )
        .await?;
    Ok(id)
}

struct OperatorKey;

impl KeyResolver for OperatorKey {
    fn resolve<'a>(&'a self, _key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async {
            Ok(Some(KeyIdentity {
                user_id: OWNER.into(),
                machine_id: LOCAL_MACHINE.into(),
                key_id: IDENTITY.into(),
            }))
        })
    }
}

fn operator_state(addr: SocketAddr) -> Result<FrontDoorState> {
    let auth = AuthState::new(
        "merge-operator-fixture-auth".into(),
        Some(Arc::new(OperatorKey)),
        Default::default(),
    )?;
    Ok(FrontDoorState::new(
        addr,
        BackendState::Down,
        Arc::new(auth),
    ))
}

fn request(method: Method, path: &str, query: &[(&str, &str)], body: Value) -> Result<Request> {
    let target = if query.is_empty() {
        path.to_owned()
    } else {
        let suffix = reqwest::Url::parse_with_params("http://fixture/", query)?;
        format!("{path}?{}", suffix.query().expect("fixture query"))
    };
    let mut request = source_request(method, &target, "")?;
    *request.body_mut() = Body::from(body.to_string());
    Ok(request)
}

async fn ok_json(response: Response<Body>) -> Result<Value> {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 16_384).await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    Ok(serde_json::from_slice(&bytes)?)
}

#[test]
fn merge_operator_start_inserts_or_reuses_without_running_git() -> Result<()> {
    with_checkout_database(|pool| async move {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let git = |args: &[&str]| -> Result<Vec<u8>> {
            let output = std::process::Command::new("git")
                .current_dir(&root)
                .args(args)
                .output()?;
            anyhow::ensure!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(output.stdout)
        };
        git(&["init", "-b", "main"])?;
        std::fs::write(root.join("tracked"), "original\n")?;
        git(&["add", "tracked"])?;
        git(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "fixture",
        ])?;
        let head = git(&["rev-parse", "HEAD"])?;
        let index = std::fs::read(root.join(".git/index"))?;
        seed_project(&pool, PROJECT, "merge-start", false).await?;
        let worktree = seed_worktree(&pool, &root, PROJECT, LOCAL_MACHINE, "main").await?;
        let foreign_directory = tempfile::tempdir()?;
        let foreign = foreign_directory.path().canonicalize()?;
        let remote = foreign.join("remote");
        let unregistered = foreign.join("unregistered");
        std::fs::create_dir(&remote)?;
        std::fs::create_dir(&unregistered)?;
        seed_project(&pool, OTHER, "merge-wrong-project", false).await?;
        seed_worktree(&pool, &remote, PROJECT, REMOTE_MACHINE, "main").await?;
        arm_checkout_fence(&pool).await?;
        let (addr, mut proxy) = stub_backend().await?;
        let door = native_door(started_family(pool.clone()).await?, operator_state(addr)?);
        let payload = json!({
            "project_id": PROJECT, "cwd": root, "source_branch": "absent-topic",
            "target_branch": "main", "strategy": "human",
        });
        let call = || request(Method::POST, START, &[], payload.clone());
        let first = ok_json(door.handle(call()?, PEER, false).await).await?;
        let second = ok_json(door.handle(call()?, PEER, false).await).await?;
        assert_eq!(first["resolution"], second["resolution"]);
        assert_eq!(first["resolution"]["status"], "pending");
        assert_eq!(first["resolution"]["tier_used"], "human");
        assert_eq!(first["resolution"]["worktree_id"], worktree.to_string());
        for (project, cwd) in [(OTHER, &root), (PROJECT, &remote), (PROJECT, &unregistered)] {
            for path in [START, RESOLVE, APPLY, ABORT] {
                let mut wrong_scope = match path {
                    START => payload.clone(),
                    RESOLVE => json!({"file_path": "tracked", "strategy": "human"}),
                    _ => json!({}),
                };
                wrong_scope["project_id"] = json!(project);
                wrong_scope["cwd"] = json!(cwd);
                let request = request(Method::POST, path, &[], wrong_scope)?;
                let response = door.handle(request, PEER, false).await;
                assert!(
                    matches!(
                        response.status(),
                        StatusCode::FORBIDDEN | StatusCode::NOT_FOUND
                    ),
                    "{path} did not refuse {project} {cwd:?}: {}",
                    response.status()
                );
            }
        }
        let row = pool
            .get()
            .await?
            .query_one(
                "SELECT count(*), count(git_operation), count(*) FILTER (WHERE status='pending')
                 FROM merge_resolutions",
                &[],
            )
            .await?;
        assert_eq!(row.get::<_, i64>(0), 1);
        assert_eq!(row.get::<_, i64>(1), 0);
        assert_eq!(row.get::<_, i64>(2), 1);
        assert_eq!(git(&["rev-parse", "HEAD"])?, head);
        assert_eq!(std::fs::read(root.join(".git/index"))?, index);
        assert_eq!(std::fs::read_to_string(root.join("tracked"))?, "original\n");
        assert!(!root.join(".git/MERGE_HEAD").exists());
        assert!(proxy.try_recv().is_err(), "merge start reached the worker");
        Ok(())
    })
}

#[test]
fn merge_operator_pending_order_and_file_selection_stay_in_current_checkout() -> Result<()> {
    with_checkout_database(|pool| async move {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?.join("checkout");
        let other = root.with_file_name("checkout-other");
        std::fs::create_dir_all(root.join("nested"))?;
        std::fs::create_dir(&other)?;
        seed_project(&pool, PROJECT, "merge-pending", false).await?;
        let worktree = seed_worktree(&pool, &root, PROJECT, LOCAL_MACHINE, "main").await?;
        let other_worktree = seed_worktree(&pool, &other, PROJECT, LOCAL_MACHINE, "other").await?;
        let mut resolutions = Vec::new();
        let mut conflicts = Vec::new();
        let db = pool.get().await?;
        for (rank, checkout, status, path) in [
            (1_i32, worktree, "pending", "same.txt"),
            (2, worktree, "pending", "same.txt"),
            (3, worktree, "pending", "different.txt"),
            (4, other_worktree, "pending", "same.txt"),
            (5, worktree, "completed", "same.txt"),
        ] {
            let resolution = Uuid::new_v4();
            let conflict = Uuid::new_v4();
            db.execute(
                "INSERT INTO merge_resolutions (id,worktree_id,source_branch,target_branch,status,created_at)
                 VALUES ($1,$2,$3,'main',$4,now()+make_interval(secs => $5::integer))",
                &[&resolution, &checkout, &format!("topic-{rank}"), &status, &rank],
            ).await?;
            db.execute(
                "INSERT INTO merge_conflicts (id,resolution_id,file_path,created_at)
                 VALUES ($1,$2,$3,now()+make_interval(secs => $4::integer))",
                &[&conflict, &resolution, &path, &rank],
            )
            .await?;
            resolutions.push(resolution.to_string());
            conflicts.push(conflict.to_string());
        }
        drop(db);
        let (addr, mut proxy) = stub_backend().await?;
        let door = native_door(started_family(pool).await?, operator_state(addr)?);
        let cwd = root.join("nested");
        let query = [
            ("project_id", PROJECT),
            ("cwd", cwd.to_str().expect("fixture path")),
        ];
        let get = request(Method::GET, PENDING, &query, Value::Null)?;
        let pending = ok_json(door.handle(get, PEER, false).await).await?;
        let rows = pending["resolutions"].as_array().expect("pending rows");
        let ids: Vec<_> = rows
            .iter()
            .map(|row| row["id"].as_str().expect("resolution id"))
            .collect();
        assert_eq!(
            ids,
            [
                resolutions[2].as_str(),
                resolutions[1].as_str(),
                resolutions[0].as_str()
            ]
        );
        assert_eq!(rows[1]["conflicts"][0]["id"], conflicts[1]);

        let resolve = request(
            Method::POST,
            RESOLVE,
            &[],
            json!({
                "project_id": PROJECT, "cwd": cwd, "file_path": "same.txt", "strategy": "human",
            }),
        )?;
        let selected = ok_json(door.handle(resolve, PEER, false).await).await?;
        assert_eq!(selected["conflict"]["id"], conflicts[1]);
        assert_eq!(selected["conflict"]["status"], "pending");
        assert!(
            proxy.try_recv().is_err(),
            "merge operator reached the worker"
        );
        Ok(())
    })
}

#[cfg(unix)]
#[test]
fn merge_operator_fast_forward_abort_and_unavailable_provider() -> Result<()> {
    with_checkout_database(|pool| async move {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let git = |args: &[&str]| -> Result<String> {
            let output = std::process::Command::new("git")
                .current_dir(&root)
                .args([
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.test",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()?;
            anyhow::ensure!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
        };
        git(&["init", "-b", "main"])?;
        git(&["commit", "--allow-empty", "-m", "base"])?;
        git(&["switch", "-c", "topic"])?;
        std::fs::write(root.join("tracked.txt"), "topic\n")?;
        git(&["add", "tracked.txt"])?;
        git(&["commit", "-m", "topic"])?;
        let tip = git(&["rev-parse", "HEAD"])?;
        seed_project(&pool, PROJECT, "merge-effects", false).await?;
        let worktree = seed_worktree(&pool, &root, PROJECT, LOCAL_MACHINE, "topic").await?;
        arm_checkout_fence(&pool).await?;
        let (addr, mut proxy) = stub_backend().await?;
        let door = native_door(started_family(pool.clone()).await?, operator_state(addr)?);
        let call = |path, body| request(Method::POST, path, &[], body);
        let scope = json!({"project_id": PROJECT, "cwd": root});
        for (route, message) in [
            (APPLY, "Error: No active merge operation found."),
            (ABORT, "Error: No active merge operation to abort."),
        ] {
            let result =
                ok_json(door.handle(call(route, scope.clone())?, PEER, false).await).await?;
            assert_eq!(result["cli_error"], message);
        }
        let db = pool.get().await?;
        let apply_id = Uuid::new_v4();
        let seed =
            "INSERT INTO merge_resolutions (id,worktree_id,source_branch,target_branch,status)
                    VALUES ($1,$2,'topic','main','pending')";
        db.execute(seed, &[&apply_id, &worktree]).await?;
        drop(db);
        let applied = ok_json(door.handle(call(APPLY, scope.clone())?, PEER, false).await).await?;
        assert_eq!(applied["resolution_id"], apply_id.to_string());
        assert_eq!(applied["result"]["success"], true);
        assert_eq!(applied["result"]["merge_strategy"], "ff-only");
        assert_eq!(applied["result"]["merge_sha"], tip);
        assert_eq!(git(&["rev-parse", "main"])?, tip);
        assert_eq!(git(&["branch", "--show-current"])?, "topic");
        assert!(git(&["status", "--porcelain"])?.is_empty());

        let abort_id = Uuid::new_v4();
        let conflict_id = Uuid::new_v4();
        let db = pool.get().await?;
        db.execute(seed, &[&abort_id, &worktree]).await?;
        db.execute(
            "INSERT INTO merge_conflicts (id,resolution_id,file_path) VALUES ($1,$2,'tracked.txt')",
            &[&conflict_id, &abort_id],
        )
        .await?;
        drop(db);
        let mut payload = scope.clone();
        payload["file_path"] = json!("tracked.txt");
        payload["strategy"] = json!("ai");
        let unavailable = ok_json(door.handle(call(RESOLVE, payload)?, PEER, false).await).await?;
        assert_eq!(unavailable["provider_unavailable"], true);
        let db = pool.get().await?;
        let status = db
            .query_one(
                "SELECT status FROM merge_conflicts WHERE id=$1",
                &[&conflict_id],
            )
            .await?;
        assert_eq!(status.get::<_, &str>(0), "pending");
        drop(db);
        let aborted = ok_json(door.handle(call(ABORT, scope)?, PEER, false).await).await?;
        assert_eq!(aborted["result"]["success"], true);
        assert_eq!(aborted["resolution_id"], abort_id.to_string());
        let db = pool.get().await?;
        for (table, id) in [
            ("merge_resolutions", abort_id),
            ("merge_conflicts", conflict_id),
        ] {
            let row = db
                .query_opt(&format!("SELECT id FROM {table} WHERE id=$1"), &[&id])
                .await?;
            assert!(row.is_none(), "abort did not remove {table} row");
        }
        assert_eq!(git(&["rev-parse", "HEAD"])?, tip);
        assert!(git(&["status", "--porcelain"])?.is_empty());
        assert!(
            proxy.try_recv().is_err(),
            "merge effects reached the worker"
        );
        Ok(())
    })
}

#[cfg(unix)]
#[test]
fn merge_operator_finishes_persisted_git_operation_and_reconciles_commit_failure() -> Result<()> {
    use gobby_core::git_checkout::CheckoutIdentity;

    with_checkout_database(|pool| async move {
        seed_project(&pool, PROJECT, "merge-continuation", false).await?;
        arm_checkout_fence(&pool).await?;
        let (addr, mut proxy) = stub_backend().await?;
        let door = native_door(started_family(pool.clone()).await?, operator_state(addr)?);
        let session = Uuid::new_v4();
        pool.get()
            .await?
            .execute(
                "INSERT INTO sessions (id,external_id,machine_id,source,project_id,status)
             VALUES ($1,'merge-operator-fixture',$2::text::uuid,'codex',$3::text::uuid,'active')",
                &[&session, &LOCAL_MACHINE, &PROJECT],
            )
            .await?;
        for (verb, branch) in [(ABORT, "abort-topic"), (APPLY, "apply-topic")] {
            let directory = tempfile::tempdir()?;
            let root = directory.path().canonicalize()?;
            let command = |args: &[&str]| -> Result<String> {
                let output = std::process::Command::new("git")
                    .current_dir(&root)
                    .args(args)
                    .output()?;
                anyhow::ensure!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
            };
            command(&["init", "-b", "main"])?;
            command(&["config", "user.name", "Fixture"])?;
            command(&["config", "user.email", "fixture@example.test"])?;
            command(&["config", "commit.gpgsign", "false"])?;
            command(&["commit", "--allow-empty", "-m", "base"])?;
            command(&["branch", branch])?;
            std::fs::write(root.join("incoming"), "incoming\n")?;
            command(&["add", "incoming"])?;
            command(&["commit", "-m", "incoming"])?;
            let target = command(&["rev-parse", "HEAD"])?;
            command(&["switch", branch])?;
            command(&["commit", "--allow-empty", "-m", "topic"])?;
            let head = command(&["rev-parse", "HEAD"])?;
            command(&["merge", "--no-ff", "--no-commit", "main"])?;
            let worktree = seed_worktree(&pool, &root, PROJECT, LOCAL_MACHINE, branch).await?;
            let resolution = Uuid::new_v4();
            let status = command(&["status", "--porcelain=v1", "-z", "--untracked-files=all"])?;
            let operation = json!({
                "phase": "active", "attempt_id": Uuid::new_v4(), "project_id": PROJECT,
                "worktree_id": worktree, "checkout": CheckoutIdentity::at_path(&root)?.directory_ids(),
                "branch": branch, "target_branch": "main", "head": head, "target": target,
                "index": command(&["hash-object", "--no-filters", "--", ".git/index"])?,
                "status": status.split_terminator('\0').collect::<Vec<_>>(), "files": {},
                "session_id": session, "machine_id": LOCAL_MACHINE, "user_id": OWNER,
            });
            let db = pool.get().await?;
            db.execute(
                "UPDATE worktrees SET agent_session_id=$2 WHERE id=$1",
                &[&worktree, &session],
            )
            .await?;
            db.execute(
                "INSERT INTO merge_resolutions (id,worktree_id,source_branch,target_branch,status,git_operation)
                 VALUES ($1,$2,$3,'main','pending',$4)",
                &[&resolution, &worktree, &branch, &operation],
            ).await?;
            let call = || {
                request(
                    Method::POST,
                    verb,
                    &[],
                    json!({"project_id": PROJECT, "cwd": root}),
                )
            };
            let commit = if verb == APPLY {
                // Use the fixture owner for DDL only. The request runs as the daemon role.
                db.batch_execute(
                    "SET LOCAL ROLE NONE;
                     CREATE FUNCTION fail_merge_commit() RETURNS trigger LANGUAGE plpgsql AS $$
                       BEGIN RAISE EXCEPTION 'fixture finalization failure' USING ERRCODE='23514'; END;
                     $$;
                     CREATE CONSTRAINT TRIGGER fail_merge_commit AFTER UPDATE ON merge_resolutions
                     DEFERRABLE INITIALLY DEFERRED FOR EACH ROW WHEN (NEW.status='resolved')
                     EXECUTE FUNCTION fail_merge_commit();",
                ).await?;
                let failed = door.handle(call()?, PEER, false).await;
                assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
                let row = db
                    .query_one(
                        "SELECT status FROM merge_resolutions WHERE id=$1",
                        &[&resolution],
                    )
                    .await?;
                assert_eq!(row.get::<_, &str>(0), "pending");
                let commit = command(&["rev-parse", "HEAD"])?;
                assert_eq!(
                    command(&["rev-list", "--parents", "-1", &commit])?,
                    format!("{commit} {head} {target}")
                );
                db.batch_execute(
                    "SET LOCAL ROLE NONE;
                     DROP TRIGGER fail_merge_commit ON merge_resolutions;
                     DROP FUNCTION fail_merge_commit();",
                )
                .await?;
                Some(commit)
            } else {
                None
            };
            let result = ok_json(door.handle(call()?, PEER, false).await).await?;
            assert_eq!(result["result"]["success"], true);
            assert_eq!(result["resolution_id"], resolution.to_string());
            assert!(!root.join(".git/MERGE_HEAD").exists());
            assert!(command(&["status", "--porcelain"])?.is_empty());
            let row = db
                .query_opt(
                    "SELECT status FROM merge_resolutions WHERE id=$1",
                    &[&resolution],
                )
                .await?;
            if let Some(commit) = commit {
                assert_eq!(result["result"]["commit_sha"], commit);
                assert_eq!(command(&["rev-parse", "HEAD"])?, commit);
                assert_eq!(row.expect("resolved row").get::<_, &str>(0), "resolved");
            } else {
                assert_eq!(command(&["rev-parse", "HEAD"])?, head);
                assert!(!root.join("incoming").exists());
                assert!(row.is_none());
            }
        }
        assert!(
            proxy.try_recv().is_err(),
            "merge continuations reached the worker"
        );
        Ok(())
    })
}

#[cfg(unix)]
#[test]
fn merge_operator_refusal_and_partial_staging_both_allow_abort() -> Result<()> {
    with_checkout_database(|pool| async move {
        seed_project(&pool, PROJECT, "merge-staging", false).await?;
        arm_checkout_fence(&pool).await?;
        let (addr, mut proxy) = stub_backend().await?;
        let door = native_door(started_family(pool.clone()).await?, operator_state(addr)?);
        for (branch, partial) in [("refused-topic", false), ("partial-topic", true)] {
            let directory = tempfile::tempdir()?;
            let root = directory.path().canonicalize()?;
            let git = |args: &[&str]| -> Result<std::process::Output> {
                Ok(std::process::Command::new("git")
                    .current_dir(&root)
                    .args(args)
                    .output()?)
            };
            let command = |args: &[&str]| -> Result<String> {
                let output = git(args)?;
                anyhow::ensure!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
            };
            command(&["init", "-b", "main"])?;
            command(&["config", "user.name", "Fixture"])?;
            command(&["config", "user.email", "fixture@example.test"])?;
            command(&["config", "commit.gpgsign", "false"])?;
            std::fs::write(root.join("conflict"), "base\n")?;
            std::fs::write(root.join("unrelated"), "base\n")?;
            command(&["add", "conflict", "unrelated"])?;
            command(&["commit", "-m", "base"])?;
            command(&["branch", branch])?;
            std::fs::write(root.join("conflict"), "incoming\n")?;
            command(&["commit", "-am", "incoming"])?;
            command(&["switch", branch])?;
            std::fs::write(root.join("conflict"), "topic\n")?;
            command(&["commit", "-am", "topic"])?;
            let head = command(&["rev-parse", "HEAD"])?;
            assert_eq!(
                git(&["merge", "--no-commit", "main"])?.status.code(),
                Some(1)
            );
            assert!(root.join(".git/MERGE_HEAD").exists());
            let worktree = seed_worktree(&pool, &root, PROJECT, LOCAL_MACHINE, branch).await?;
            let resolution = Uuid::new_v4();
            let db = pool.get().await?;
            db.execute(
                "INSERT INTO merge_resolutions (id,worktree_id,source_branch,target_branch,status)
                 VALUES ($1,$2,$3,'main','pending')",
                &[&resolution, &worktree, &branch],
            )
            .await?;
            db.execute(
                "INSERT INTO merge_conflicts (id,resolution_id,file_path,status,resolved_content)
                 VALUES (gen_random_uuid(),$1,'conflict','resolved','combined' || chr(10))",
                &[&resolution],
            )
            .await?;
            if partial {
                db.batch_execute(
                    "SET LOCAL ROLE NONE;
                     CREATE FUNCTION fail_staging_commit() RETURNS trigger LANGUAGE plpgsql AS $$
                       BEGIN RAISE EXCEPTION 'fixture staging failure' USING ERRCODE='23514'; END;
                     $$;
                     CREATE CONSTRAINT TRIGGER fail_staging_commit AFTER UPDATE ON merge_resolutions
                     DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
                     WHEN (NEW.git_operation ->> 'phase' = 'operator_applying')
                     EXECUTE FUNCTION fail_staging_commit();",
                )
                .await?;
            } else {
                std::fs::write(root.join("unrelated"), "keep\n")?;
                command(&["add", "unrelated"])?;
            }
            let index = std::fs::read(root.join(".git/index"))?;
            let before = std::fs::read_to_string(root.join("conflict"))?;
            let call = |route| {
                request(
                    Method::POST,
                    route,
                    &[],
                    json!({"project_id":PROJECT,"cwd":root}),
                )
            };
            let failed = door.handle(call(APPLY)?, PEER, false).await;
            let row = db
                .query_one(
                    "SELECT git_operation FROM merge_resolutions WHERE id=$1",
                    &[&resolution],
                )
                .await?;
            let intent: Option<Value> = row.try_get(0)?;
            if partial {
                assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
                assert_eq!(intent.expect("durable intent")["phase"], "operator_staging");
                assert_eq!(
                    std::fs::read_to_string(root.join("conflict"))?,
                    "combined\n"
                );
                assert!(command(&["ls-files", "-u"])?.is_empty());
                db.batch_execute(
                    "SET LOCAL ROLE NONE;
                     DROP TRIGGER fail_staging_commit ON merge_resolutions;
                     DROP FUNCTION fail_staging_commit();",
                )
                .await?;
                std::fs::write(root.join("conflict"), "independently staged\n")?;
                command(&["add", "conflict"])?;
                std::fs::write(root.join("conflict"), "combined\n")?;
                let independent_index = std::fs::read(root.join(".git/index"))?;
                let refused = door.handle(call(ABORT)?, PEER, false).await;
                assert_eq!(refused.status(), StatusCode::FORBIDDEN);
                assert_eq!(std::fs::read(root.join(".git/index"))?, independent_index);
                assert_eq!(command(&["show", ":conflict"])?, "independently staged");
                assert_eq!(
                    std::fs::read_to_string(root.join("conflict"))?,
                    "combined\n"
                );
                assert!(root.join(".git/MERGE_HEAD").exists());
                let row = db
                    .query_one(
                        "SELECT git_operation ->> 'phase' FROM merge_resolutions WHERE id=$1",
                        &[&resolution],
                    )
                    .await?;
                assert_eq!(row.get::<_, &str>(0), "operator_staging");
                command(&["add", "conflict"])?;
            } else {
                assert_eq!(failed.status(), StatusCode::FORBIDDEN);
                assert!(intent.is_none());
                assert_eq!(std::fs::read(root.join(".git/index"))?, index);
                assert_eq!(std::fs::read_to_string(root.join("conflict"))?, before);
                assert_eq!(std::fs::read_to_string(root.join("unrelated"))?, "keep\n");
                command(&[
                    "restore",
                    "--source=HEAD",
                    "--staged",
                    "--worktree",
                    "unrelated",
                ])?;
            }
            let aborted = ok_json(door.handle(call(ABORT)?, PEER, false).await).await?;
            assert_eq!(aborted["result"]["success"], true);
            assert_eq!(command(&["rev-parse", "HEAD"])?, head);
            assert_eq!(std::fs::read_to_string(root.join("conflict"))?, "topic\n");
            assert!(!root.join(".git/MERGE_HEAD").exists());
            let row = db
                .query_opt(
                    "SELECT id FROM merge_resolutions WHERE id=$1",
                    &[&resolution],
                )
                .await?;
            assert!(row.is_none());
        }
        assert!(
            proxy.try_recv().is_err(),
            "merge recovery reached the worker"
        );
        Ok(())
    })
}
