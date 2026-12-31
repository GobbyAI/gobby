use super::*;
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
    Ok(FrontDoorState::new(addr, BackendState::Down, Arc::new(auth)))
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
        for (project, cwd) in [
            (OTHER, &root),
            (PROJECT, &remote),
            (PROJECT, &unregistered),
        ] {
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
