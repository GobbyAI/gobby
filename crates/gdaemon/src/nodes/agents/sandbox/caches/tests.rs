use super::*;
use crate::node_commands::{SandboxBackend, SandboxMode};
use crate::nodes::agents::sandbox::compile_policy;
use anyhow::Context;
use std::os::unix::fs::symlink;

struct Fixture {
    dir: tempfile::TempDir,
    layout: RunLayout,
}

fn fixture() -> Result<Fixture> {
    let dir = tempfile::tempdir()?;
    let shared_cache = dir.path().join("gobby").join("cache").join("sandbox");
    fs::create_dir_all(&shared_cache)?;
    let run = dir.path().join("run");
    let layout = RunLayout {
        root: run.clone(),
        tmp: run.join("tmp"),
        hooks: run.join("hooks"),
        logs: run.join("logs"),
        cache: run.join("cache"),
        cargo_target: shared_cache.join("cargo-target").join("checkout"),
        build_sandbox: shared_cache.clone(),
        shared_cache,
        zig_system_dir: None,
    };
    Ok(Fixture { dir, layout })
}

fn granted(path: &Path) -> String {
    text(&resolve_nonstrict(path))
}

fn real_grants(layout: &RunLayout) -> Result<()> {
    fs::create_dir_all(layout.cargo_home())?;
    fs::create_dir_all(&layout.cargo_target)?;
    Ok(())
}

#[test]
fn recheck_refuses_a_cargo_home_swapped_for_a_link() -> Result<()> {
    let fixture = fixture()?;
    let layout = &fixture.layout;
    let outside = fixture.dir.path().join("outside");
    fs::create_dir_all(&outside)?;
    symlink(&outside, layout.cargo_home())?;
    fs::create_dir_all(&layout.cargo_target)?;
    let grants = [granted(&layout.cargo_home()), granted(&layout.cargo_target)];
    let error = recheck_cache_grants(layout, &grants)
        .err()
        .context("a cargo-home link must be refused")?;
    assert!(
        error
            .to_string()
            .contains("resolves outside the sandbox cache"),
        "{error}"
    );
    Ok(())
}

#[test]
fn recheck_refuses_a_cargo_target_swapped_for_a_link() -> Result<()> {
    let fixture = fixture()?;
    let layout = &fixture.layout;
    let outside = fixture.dir.path().join("outside");
    fs::create_dir_all(&outside)?;
    fs::create_dir_all(layout.cargo_home())?;
    let target_parent = layout
        .cargo_target
        .parent()
        .context("cargo target has a parent")?;
    fs::create_dir_all(target_parent)?;
    symlink(&outside, &layout.cargo_target)?;
    let grants = [granted(&layout.cargo_home()), granted(&layout.cargo_target)];
    let error = recheck_cache_grants(layout, &grants)
        .err()
        .context("a cargo-target link must be refused")?;
    assert!(
        error
            .to_string()
            .contains("resolves outside the sandbox cache"),
        "{error}"
    );
    Ok(())
}

#[test]
fn recheck_refuses_a_real_grant_the_rendered_policy_omits() -> Result<()> {
    let fixture = fixture()?;
    let layout = &fixture.layout;
    real_grants(layout)?;
    let grants = [granted(&layout.cargo_home())];
    let error = recheck_cache_grants(layout, &grants)
        .err()
        .context("a grant missing from the policy must be refused")?;
    assert!(error.to_string().contains("Sandbox cache grant"), "{error}");
    assert!(error.to_string().contains("cargo-target"), "{error}");
    Ok(())
}

#[test]
fn recheck_accepts_real_grants_the_rendered_policy_carries() -> Result<()> {
    let fixture = fixture()?;
    let layout = &fixture.layout;
    real_grants(layout)?;
    let grants = [granted(&layout.cargo_home()), granted(&layout.cargo_target)];
    recheck_cache_grants(layout, &grants)
}

/// The declared write roots come from project metadata read under its guard.
#[test]
fn project_write_paths_refuse_unreadable_project_metadata() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    for refusal in ["PendingRecovery", "LockDeadline", "Malformed", "NotObject"] {
        let root = tempfile::tempdir()?;
        let gobby = root.path().join(".gobby");
        fs::create_dir(&gobby)?;
        let project = gobby.join("project.json");
        fs::write(&project, r#"{"sandbox":{"extra_write_paths":["build"]}}"#)?;
        let mut held = None;
        match refusal {
            "PendingRecovery" => {
                let recovery = gobby.join(".project-update-recovery");
                fs::create_dir(&recovery)?;
                fs::set_permissions(&recovery, fs::Permissions::from_mode(0o700))?;
                fs::write(recovery.join("pending.json"), "{}")?;
            }
            "LockDeadline" => {
                held = Some(
                    gobby_core::project_metadata::lock(root.path(), std::time::Duration::ZERO)
                        .map_err(|refusal| anyhow!("{refusal:?}"))?,
                );
            }
            "Malformed" => fs::write(&project, "{")?,
            _ => fs::write(&project, "[]")?,
        }

        let outcome = project_write_paths(root.path());
        drop(held);

        let error = outcome.err().context(refusal)?;
        assert!(error.to_string().contains(refusal), "{error}");
    }
    Ok(())
}

#[test]
fn project_write_paths_read_declared_roots_and_absent_metadata() -> Result<()> {
    let root = tempfile::tempdir()?;
    assert!(project_write_paths(root.path())?.is_empty(), "no .gobby");
    fs::create_dir(root.path().join(".gobby"))?;
    assert!(
        project_write_paths(root.path())?.is_empty(),
        "no project.json"
    );
    fs::write(
        root.path().join(".gobby/project.json"),
        r#"{"sandbox":{"extra_write_paths":["build"]}}"#,
    )?;
    assert_eq!(
        project_write_paths(root.path())?,
        [granted(&root.path().join("build"))]
    );
    Ok(())
}

fn inputs_with_build_root(gobby_home: &Path, build_root: &Path, workspace: &Path) -> PolicyInputs {
    PolicyInputs {
        provider: "claude".into(),
        sandbox: Sandbox {
            enabled: true,
            backend: SandboxBackend::Srt,
            mode: SandboxMode::Restrictive,
            allow_network: false,
            extra_read_paths: Vec::new(),
            extra_write_paths: Vec::new(),
            extra_deny_read_paths: Vec::new(),
            extra_deny_write_paths: Vec::new(),
            allowed_domains: Vec::new(),
            denied_domains: Vec::new(),
            allow_git_network: false,
            allow_package_registries: false,
            allow_unix_sockets: Vec::new(),
        },
        source_root: workspace.to_owned(),
        project_id: "project-one".into(),
        project_name: "fixture-project".into(),
        session_id: "session-one".into(),
        workspace: workspace.to_owned(),
        home: gobby_home.join("home"),
        gobby_home: gobby_home.to_owned(),
        build_root: build_root.to_owned(),
        operator_bootstrap: Some(gobby_home.join("home/.gobby/bootstrap.yaml")),
        credential_authority_roots: Vec::new(),
        env: BTreeMap::new(),
        explicit_provider_controls: BTreeMap::new(),
        provider_executable: None,
        allow_run_unix_sockets: false,
        daemon_port: 1,
        websocket_port: 2,
        run_id: "run-one".into(),
        prewarm_pre_commit_store: false,
        platform: "darwin".into(),
        darwin_user_dirs: None,
        definition: None,
        session_seq: None,
        epic_seq: None,
        persistent_workspace: false,
        read_all_agent_workspaces: false,
        predecessor_workspace_folders: Vec::new(),
        endpoint_host: None,
    }
}

#[test]
fn cargo_targets_build_under_the_configured_build_root_not_the_gobby_cache() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let gobby_home = dir.path().join("gobby");
    let build_root = dir.path().join("GobbyBuild");
    let workspace = dir.path().join("checkout");
    fs::create_dir_all(&gobby_home)?;
    fs::create_dir_all(&build_root)?;
    fs::create_dir_all(&workspace)?;
    let build_root = build_root.canonicalize()?;
    let inputs = inputs_with_build_root(&gobby_home, &build_root, &workspace);

    let layout = run_layout(&inputs, &BTreeMap::new())?;

    assert!(
        layout
            .cargo_target
            .starts_with(build_root.join("sandbox").join("cargo-target")),
        "sandboxed target {} is outside the build root",
        layout.cargo_target.display()
    );
    assert_eq!(
        layout.shared_cache,
        gobby_home.join("cache").join("sandbox")
    );
    assert!(
        Path::new(&agent_cargo_target_dir(&inputs)).starts_with(build_root.join("cargo-target-v2")),
        "unsandboxed target is outside the build root"
    );
    Ok(())
}

#[test]
fn a_relative_build_root_is_refused_before_any_grant_is_rendered() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let gobby_home = dir.path().join("gobby");
    let workspace = dir.path().join("checkout");
    fs::create_dir_all(&gobby_home)?;
    fs::create_dir_all(&workspace)?;
    let inputs = inputs_with_build_root(&gobby_home, Path::new("GobbyBuild"), &workspace);

    let error = run_layout(&inputs, &BTreeMap::new())
        .err()
        .context("a relative build root must be refused")?;

    assert!(error.to_string().contains("not absolute"), "{error}");
    Ok(())
}

/// A native darwin srt spawn with the run tmp socket grant.
fn native_inputs(gobby_home: &Path, workspace: &Path) -> PolicyInputs {
    let mut inputs =
        inputs_with_build_root(gobby_home, Path::new("/gobby-test/GobbyBuild"), workspace);
    inputs.run_id = "r1".into();
    inputs.platform = if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }
    .into();
    inputs.allow_run_unix_sockets = true;
    inputs
        .env
        .insert(SESSION_ENV.to_string(), "session-one".to_string());
    inputs
}

/// The run layout of native run `r1` under `gobby_home`, built without touching the disk.
fn synthetic_layout(gobby_home: &Path) -> RunLayout {
    let run = gobby_home.join("run").join("sandbox").join("r1");
    let shared_cache = gobby_home.join("cache").join("sandbox");
    let build_sandbox = gobby_home.join("GobbyBuild").join("sandbox");
    RunLayout {
        root: run.clone(),
        tmp: run.join("tmp"),
        hooks: run.join("hooks"),
        logs: run.join("logs"),
        cache: run.join("cache"),
        cargo_target: build_sandbox.join("cargo-target").join("checkout"),
        build_sandbox,
        shared_cache,
        zig_system_dir: None,
    }
}

/// Agent Cargo builds are plain incremental builds. The launch environment sets only the
/// job limit: a set `CARGO_INCREMENTAL`, blank included, turns incremental off, and the
/// launch removes the wrapper keys at exec instead of blanking them.
fn plain_cargo_env() -> BTreeMap<String, String> {
    BTreeMap::from([("CARGO_BUILD_JOBS".to_string(), "4".to_string())])
}

#[test]
fn a_native_launch_sets_no_cargo_wrapper_or_incremental_key_and_keeps_the_socket_grant() {
    let gobby_home = Path::new("/gobby-test");
    let inputs = native_inputs(gobby_home, Path::new("/gobby-test/checkout"));

    let (socket_root, env) = native_cargo_grants(&inputs, &synthetic_layout(gobby_home));

    // The run tmp socket grant predates sccache (#21752) and stays.
    assert_eq!(
        socket_root.as_deref(),
        cfg!(target_os = "macos").then_some("/gobby-test/run/sandbox/r1/tmp")
    );
    assert_eq!(env, plain_cargo_env());
}

#[test]
fn a_native_launch_without_the_socket_grant_gets_no_socket_root() {
    let gobby_home = Path::new("/gobby-test");
    let mut inputs = native_inputs(gobby_home, Path::new("/gobby-test/checkout"));
    inputs.allow_run_unix_sockets = false;

    let (socket_root, env) = native_cargo_grants(&inputs, &synthetic_layout(gobby_home));

    assert_eq!(socket_root, None);
    assert_eq!(env, plain_cargo_env());
}

#[test]
fn a_compiled_native_policy_builds_plain_incremental() -> Result<()> {
    for socket_granted in [true, false] {
        let dir = tempfile::tempdir()?;
        let gobby_home = dir.path().join("gobby");
        let workspace = dir.path().join("checkout");
        let build_root = dir.path().join("GobbyBuild");
        fs::create_dir_all(&gobby_home)?;
        fs::create_dir_all(&workspace)?;
        fs::create_dir_all(&build_root)?;
        let mut inputs = native_inputs(&gobby_home, &workspace);
        inputs.build_root = build_root.canonicalize()?;
        inputs.allow_run_unix_sockets = socket_granted;
        let _short_tmp = ShortTmp(gobby_home.join("run/sandbox/r1/tmp-path"));

        let policy = compile_policy(&inputs, &[], &[])?;
        let run_tmp = text(&resolve_nonstrict(Path::new(&policy.env["TMPDIR"])));

        for key in [
            "CARGO_INCREMENTAL",
            "RUSTC_WRAPPER",
            "SCCACHE_DIR",
            "SCCACHE_SERVER_UDS",
        ] {
            assert!(
                !policy.env.contains_key(key),
                "{key} (socket {socket_granted})"
            );
        }
        assert_eq!(
            policy.env.get("CARGO_BUILD_JOBS").map(String::as_str),
            Some("4")
        );
        assert_eq!(
            policy.sandbox.allow_unix_sockets.contains(&run_tmp),
            socket_granted && cfg!(target_os = "macos")
        );
    }
    Ok(())
}

/// Removes the short run tmp a layout registered in this `tmp-path` file.
struct ShortTmp(PathBuf);

impl Drop for ShortTmp {
    fn drop(&mut self) {
        if let Ok(path) = fs::read_to_string(&self.0) {
            // Only an empty folder goes, so a wrong registration cannot remove anything else.
            let _ = fs::remove_dir(path);
        }
    }
}

/// Native inputs over real folders, with the socket grant.
fn short_tmp_inputs(dir: &Path) -> Result<PolicyInputs> {
    let (gobby_home, workspace) = (dir.join("gobby"), dir.join("checkout"));
    let build_root = dir.join("GobbyBuild");
    for path in [&gobby_home, &workspace, &build_root] {
        fs::create_dir_all(path)?;
    }
    let mut inputs = native_inputs(&gobby_home, &workspace);
    inputs.build_root = build_root.canonicalize()?;
    Ok(inputs)
}

/// `prepare_short_run_tmp`: a Unix socket path is limited to about 100 bytes, so a run with the
/// socket grant gets a short folder outside the Gobby home, whatever that home's length.
#[test]
fn a_socket_granted_run_keeps_one_registered_short_tmp() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir()?;
    let inputs = short_tmp_inputs(dir.path())?;
    let registration = inputs.gobby_home.join("run/sandbox/r1/tmp-path");
    let _short_tmp = ShortTmp(registration.clone());
    let mode = |path: &Path| -> Result<u32> {
        Ok(fs::symlink_metadata(path)?.permissions().mode() & 0o777)
    };

    let tmp = run_layout(&inputs, &BTreeMap::new())?.tmp;

    let temp_root = std::env::temp_dir().canonicalize()?;
    assert_eq!(tmp.parent(), Some(temp_root.as_path()));
    let name = text(Path::new(tmp.file_name().context("a folder name")?));
    assert!(name.starts_with("gobby-") && name.len() == 14, "{name}");
    assert_eq!(fs::read_to_string(&registration)?, text(&tmp));
    assert_eq!((mode(&tmp)?, mode(&registration)?), (0o700, 0o600));

    // A launch lays out twice, and a resumed run finds its folder already removed.
    assert_eq!(run_layout(&inputs, &BTreeMap::new())?.tmp, tmp);
    fs::remove_dir(&tmp)?;
    assert_eq!(run_layout(&inputs, &BTreeMap::new())?.tmp, tmp);
    assert_eq!(mode(&tmp)?, 0o700);
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn a_run_without_the_socket_grant_keeps_its_tmp_under_the_root() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut inputs = short_tmp_inputs(dir.path())?;
    inputs.allow_run_unix_sockets = false;

    let layout = run_layout(&inputs, &BTreeMap::new())?;

    assert_eq!(layout.tmp, layout.root.join("tmp"));
    assert!(!layout.root.join("tmp-path").exists());
    Ok(())
}

#[test]
fn a_foreign_tmp_registration_refuses_the_layout() -> Result<()> {
    for linked in [false, true] {
        let dir = tempfile::tempdir()?;
        let inputs = short_tmp_inputs(dir.path())?;
        let root = inputs.gobby_home.join("run/sandbox/r1");
        fs::create_dir_all(&root)?;
        let foreign = dir.path().join("foreign");
        fs::create_dir(&foreign)?;
        fs::write(foreign.join("kept.txt"), b"kept")?;
        let registration = root.join("tmp-path");
        // A path the layout would accept, free again once its folder is dropped, so only the
        // link itself can refuse.
        let valid = tempfile::Builder::new()
            .prefix("gobby-")
            .rand_bytes(8)
            .tempdir_in(std::env::temp_dir().canonicalize()?)?
            .path()
            .to_path_buf();
        let _short_tmp = ShortTmp(registration.clone());
        if linked {
            let target = dir.path().join("registration");
            fs::write(&target, text(&valid))?;
            symlink(&target, &registration)?;
        } else {
            fs::write(&registration, text(&foreign))?;
        }

        let layout = run_layout(&inputs, &BTreeMap::new());

        assert!(layout.is_err(), "linked {linked}: the layout must refuse");
        assert!(!valid.exists(), "linked {linked}: the folder was created");
        assert_eq!(fs::read(foreign.join("kept.txt"))?, b"kept");
    }
    Ok(())
}

#[test]
fn a_missing_build_root_is_refused_and_not_created() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let gobby_home = dir.path().join("gobby");
    let workspace = dir.path().join("checkout");
    fs::create_dir_all(&gobby_home)?;
    fs::create_dir_all(&workspace)?;
    let build_root = dir.path().join("GobbyBuild");
    let inputs = inputs_with_build_root(&gobby_home, &build_root, &workspace);

    let error = run_layout(&inputs, &BTreeMap::new())
        .err()
        .context("a missing build root must be refused")?;

    assert!(error.to_string().contains("is missing"), "{error}");
    assert!(
        !build_root.exists(),
        "the node created the missing build root"
    );
    Ok(())
}

#[test]
fn a_fresh_gobby_home_gets_its_default_build_root() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let gobby_home = root.join("gobby");
    let workspace = root.join("checkout");
    fs::create_dir_all(&gobby_home)?;
    fs::create_dir_all(&workspace)?;
    let build_root = gobby_home.join("cache");
    let inputs = inputs_with_build_root(&gobby_home, &build_root, &workspace);

    let layout = run_layout(&inputs, &BTreeMap::new())?;

    assert!(build_root.is_dir());
    assert_eq!(layout.build_sandbox, build_root.join("sandbox"));
    Ok(())
}

#[test]
fn a_build_root_on_an_unmounted_volume_is_refused_without_creating_the_mount_point() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let gobby_home = dir.path().join("gobby");
    let workspace = dir.path().join("checkout");
    fs::create_dir_all(&gobby_home)?;
    fs::create_dir_all(&workspace)?;
    let mount_parent = dir.path().join("Volumes");
    let build_root = mount_parent.join("GobbyBuild");
    let inputs = inputs_with_build_root(&gobby_home, &build_root, &workspace);

    let error = run_layout(&inputs, &BTreeMap::new())
        .err()
        .context("a build root on an absent volume must be refused")?;

    assert!(error.to_string().contains("volume"), "{error}");
    assert!(
        !mount_parent.exists(),
        "the node created the absent volume's mount point"
    );
    Ok(())
}

#[test]
fn a_non_canonical_build_root_is_refused() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let gobby_home = dir.path().join("gobby");
    let workspace = dir.path().join("checkout");
    let build_root = dir.path().join("GobbyBuild");
    fs::create_dir_all(&gobby_home)?;
    fs::create_dir_all(&workspace)?;
    fs::create_dir_all(&build_root)?;
    let canonical = build_root.canonicalize()?;
    let name = canonical.file_name().context("the build root has a name")?;
    let spelled = canonical.join("..").join(name);
    let inputs = inputs_with_build_root(&gobby_home, &spelled, &workspace);

    let error = run_layout(&inputs, &BTreeMap::new())
        .err()
        .context("a non-canonical build root must be refused")?;

    assert!(error.to_string().contains("not canonical"), "{error}");
    Ok(())
}

#[test]
fn a_symlinked_build_root_is_refused_and_never_followed() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let gobby_home = dir.path().join("gobby");
    let workspace = dir.path().join("checkout");
    let real = dir.path().join("GobbyBuild");
    fs::create_dir_all(&gobby_home)?;
    fs::create_dir_all(&workspace)?;
    fs::create_dir_all(&real)?;
    let link = dir.path().join("linked-build");
    symlink(&real, &link)?;
    let inputs = inputs_with_build_root(&gobby_home, &link, &workspace);

    let error = run_layout(&inputs, &BTreeMap::new())
        .err()
        .context("a symlinked build root must be refused")?;

    assert!(error.to_string().contains("symbolic link"), "{error}");
    Ok(())
}

#[test]
fn a_native_launch_write_grants_follow_the_configured_build_root() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let gobby_home = dir.path().join("gobby");
    let workspace = dir.path().join("checkout");
    let build_root = dir.path().join("GobbyBuild");
    fs::create_dir_all(&gobby_home)?;
    fs::create_dir_all(&workspace)?;
    fs::create_dir_all(&build_root)?;
    let mut inputs = native_inputs(&gobby_home, &workspace);
    inputs.build_root = build_root.canonicalize()?;
    let sandbox_target = run_layout(&inputs, &BTreeMap::new())?.cargo_target;

    let policy = compile_policy(&inputs, &[], &[])?;

    assert_eq!(policy.env["CARGO_TARGET_DIR"], text(&sandbox_target));
    assert!(
        policy
            .sandbox
            .extra_write_paths
            .contains(&text(&sandbox_target))
    );
    // Every cargo-target write grant names the configured root, never the gobby cache.
    let stray: Vec<&String> = policy
        .sandbox
        .extra_write_paths
        .iter()
        .filter(|path| {
            path.contains("cargo-target") && !Path::new(path).starts_with(&inputs.build_root)
        })
        .collect();
    assert!(
        stray.is_empty(),
        "a cargo-target grant escapes the build root: {stray:?}"
    );
    Ok(())
}

#[test]
fn a_seat_grant_cannot_reach_the_unsandboxed_cargo_target_root() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let gobby_home = dir.path().join("gobby");
    let workspace = dir.path().join("checkout");
    let build_root = dir.path().join("GobbyBuild");
    fs::create_dir_all(&gobby_home)?;
    fs::create_dir_all(&workspace)?;
    fs::create_dir_all(&build_root)?;
    let mut inputs = native_inputs(&gobby_home, &workspace);
    inputs.build_root = build_root.canonicalize()?;
    // The unsandboxed trust domain's target root; a sandboxed seat must never be granted into it.
    let unsandboxed = inputs.build_root.join("cargo-target-v2");

    let policy = compile_policy(&inputs, &[], &[])?;

    let reaching: Vec<&String> = policy
        .sandbox
        .extra_write_paths
        .iter()
        .filter(|path| Path::new(path).starts_with(&unsandboxed))
        .collect();
    assert!(
        reaching.is_empty(),
        "a seat grant reaches the unsandboxed cargo target root: {reaching:?}"
    );
    Ok(())
}

#[test]
fn a_seat_grant_never_covers_the_spawn_env_cargo_home() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let gobby_home = dir.path().join("gobby");
    let workspace = dir.path().join("checkout");
    let build_root = dir.path().join("GobbyBuild");
    fs::create_dir_all(&gobby_home)?;
    fs::create_dir_all(&workspace)?;
    fs::create_dir_all(&build_root)?;
    let gobby_home = gobby_home.canonicalize()?;
    let mut inputs = native_inputs(&gobby_home, &workspace);
    inputs.build_root = build_root.canonicalize()?;
    // The spawn env's CARGO_HOME is the unsandboxed trust domain's shared cargo home.
    let unsandboxed = shared_cargo_home(&gobby_home);

    let policy = compile_policy(&inputs, &[], &[])?;

    let reaching: Vec<&String> = policy
        .sandbox
        .extra_write_paths
        .iter()
        .filter(|path| Path::new(path).starts_with(&unsandboxed))
        .collect();
    assert!(
        reaching.is_empty(),
        "a seat grant reaches the unsandboxed cargo home: {reaching:?}"
    );
    Ok(())
}

#[test]
fn a_seat_grant_never_includes_the_unsandboxed_session_uv_cache() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let gobby_home = dir.path().join("gobby");
    let workspace = dir.path().join("checkout");
    let build_root = dir.path().join("GobbyBuild");
    let temp = dir.path().join("tmp");
    fs::create_dir_all(&gobby_home)?;
    fs::create_dir_all(&workspace)?;
    fs::create_dir_all(&build_root)?;
    let mut inputs = native_inputs(&gobby_home, &workspace);
    inputs.build_root = build_root.canonicalize()?;
    inputs.env.insert("TMPDIR".to_string(), text(&temp));
    // Unsandboxed agents install into each session's uv cache under this root, so no sandbox may
    // write any of them.
    let unsandboxed = temp.join("gobby").join("uv-cache");
    // The sandboxed uv cache is the run's own, which the run layout already grants.
    let run_cache = gobby_home
        .join("run")
        .join("sandbox")
        .join("r1")
        .join("cache");

    let policy = compile_policy(&inputs, &[], &[])?;

    let reaching: Vec<&String> = policy
        .sandbox
        .extra_write_paths
        .iter()
        .filter(|path| Path::new(path).starts_with(&unsandboxed))
        .collect();
    assert!(
        reaching.is_empty(),
        "a seat grant reaches the unsandboxed session uv cache: {reaching:?}"
    );
    assert_eq!(
        policy.env[UV_CACHE_DIR],
        text(&run_cache.join("uv-cache-dir"))
    );
    assert!(
        policy.sandbox.extra_write_paths.contains(&text(&run_cache)),
        "the run cache holding the sandboxed uv cache is not granted"
    );
    Ok(())
}

#[test]
fn a_launch_drops_the_per_session_toolchain_grants_the_run_supersedes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let gobby_home = dir.path().join("gobby");
    let workspace = dir.path().join("checkout");
    let build_root = dir.path().join("GobbyBuild");
    let temp = dir.path().join("tmp");
    fs::create_dir_all(&gobby_home)?;
    fs::create_dir_all(&workspace)?;
    fs::create_dir_all(&build_root)?;
    let mut inputs = native_inputs(&gobby_home, &workspace);
    inputs.build_root = build_root.canonicalize()?;
    inputs.env.insert("TMPDIR".to_string(), text(&temp));

    // The spawn env carries each per-session toolchain cache, as `fill_spawn_env` materializes it.
    let mut spawn_env = inputs.env.clone();
    let spawned = spawn_grants(inputs.sandbox.clone(), &[], &mut spawn_env, &inputs)?;
    let per_session: Vec<String> = SANDBOX_CACHE_POLICY
        .iter()
        .map(|(name, _)| spawn_env[*name].clone())
        .collect();
    for path in &per_session {
        assert!(
            spawned.extra_write_paths.contains(path),
            "the spawn level must keep {path}"
        );
    }

    // The run's env points each of these at its own cache, so the launch must not grant them.
    let policy = compile_policy(&inputs, &[], &[])?;
    let kept: Vec<&String> = policy
        .sandbox
        .extra_write_paths
        .iter()
        .filter(|path| per_session.contains(path))
        .collect();
    assert!(
        kept.is_empty(),
        "a launch keeps per-session toolchain grants the run supersedes: {kept:?}"
    );
    Ok(())
}

#[test]
fn a_spawn_without_a_session_id_is_refused_before_any_grant() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let gobby_home = dir.path().join("gobby");
    let workspace = dir.path().join("checkout");
    let build_root = dir.path().join("GobbyBuild");
    fs::create_dir_all(&gobby_home)?;
    fs::create_dir_all(&workspace)?;
    fs::create_dir_all(&build_root)?;
    let mut inputs = native_inputs(&gobby_home, &workspace);
    inputs.build_root = build_root.canonicalize()?;
    inputs.env.remove(SESSION_ENV);

    let error = compile_policy(&inputs, &[], &[])
        .err()
        .context("a spawn without a session id must be refused")?;

    assert!(error.to_string().contains(SESSION_ENV), "{error}");
    Ok(())
}

#[test]
fn a_session_id_with_no_safe_characters_is_refused() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let gobby_home = dir.path().join("gobby");
    let workspace = dir.path().join("checkout");
    let build_root = dir.path().join("GobbyBuild");
    fs::create_dir_all(&gobby_home)?;
    fs::create_dir_all(&workspace)?;
    fs::create_dir_all(&build_root)?;
    let mut inputs = native_inputs(&gobby_home, &workspace);
    inputs.build_root = build_root.canonicalize()?;
    inputs
        .env
        .insert(SESSION_ENV.to_string(), "///".to_string());

    let error = compile_policy(&inputs, &[], &[])
        .err()
        .context("a session id with no safe characters must be refused")?;

    assert!(error.to_string().contains("safe characters"), "{error}");
    Ok(())
}

/// A run root kept for the exec grace is never reused: a new or resumed run under the same id
/// removes the kept root first, without following links, and lays out a fresh one, whichever
/// root (the policy directory or a managed execution) it lands in. Ruling 31474235.
#[test]
fn a_root_kept_for_the_exec_grace_is_removed_before_a_fresh_layout() -> Result<()> {
    use crate::nodes::agents::sandbox::reaper::EXEC_GRACE_MARKER;

    let dir = tempfile::tempdir()?;
    let gobby_home = dir.path().join("gobby");
    let build_root = dir.path().join("GobbyBuild");
    let workspace = dir.path().join("checkout");
    for path in [&gobby_home, &build_root, &workspace] {
        fs::create_dir_all(path)?;
    }
    let build_root = build_root.canonicalize()?;
    let inputs = inputs_with_build_root(&gobby_home, &build_root, &workspace);
    let outside = tempfile::tempdir()?;
    fs::write(outside.path().join("kept.txt"), b"kept")?;
    let kept = |root: &Path| -> Result<()> {
        let hook = root.join("cache/xdg-cache-home/pre-commit/repo1/bin/hook");
        fs::create_dir_all(hook.parent().context("hook has a parent")?)?;
        fs::write(&hook, b"#!/bin/sh\n")?;
        fs::create_dir_all(root.join("assets/cargo-bin"))?;
        symlink(outside.path(), root.join("assets/cargo-bin/escape"))?;
        fs::write(root.join(EXEC_GRACE_MARKER), b"")?;
        Ok(())
    };
    let policy_root = gobby_home.join("run").join("sandbox").join("run-one");
    kept(&policy_root)?;

    let layout = run_layout(&inputs, &BTreeMap::new())?;
    assert_eq!(layout.root, policy_root);
    assert!(
        fs::symlink_metadata(&policy_root).is_err(),
        "kept root reused"
    );

    let managed = resolve_nonstrict(&gobby_home.join("runtime").join("managed-executions"));
    let execution = managed.join("execution-one");
    kept(&execution)?;
    let env = BTreeMap::from([(
        "GOBBY_MANAGED_EXECUTION_BOOTSTRAP".to_string(),
        text(&execution.join("bootstrap.json")),
    )]);
    let layout = run_layout(&inputs, &env)?;
    assert_eq!(layout.root, execution);
    assert!(
        fs::symlink_metadata(&execution).is_err(),
        "kept root reused"
    );
    assert_eq!(fs::read(outside.path().join("kept.txt"))?, b"kept");

    // Born passing: an unmarked root is a live run's and stays.
    fs::create_dir_all(policy_root.join("assets"))?;
    fs::write(policy_root.join("assets/settings.json"), b"{}")?;
    run_layout(&inputs, &BTreeMap::new())?;
    assert!(policy_root.join("assets/settings.json").exists());
    Ok(())
}

/// A resumed managed run reuses its execution id, and its credential reissue writes the
/// launch files into the kept root before launch. The removal takes only what the grace
/// kept (both exec subtrees, then the marker), so the launch files survive with the root.
#[test]
fn a_resumed_runs_launch_files_survive_the_kept_root_removal() -> Result<()> {
    use crate::nodes::agents::sandbox::reaper::EXEC_GRACE_MARKER;

    let dir = tempfile::tempdir()?;
    let gobby_home = dir.path().join("gobby");
    let build_root = dir.path().join("GobbyBuild");
    let workspace = dir.path().join("checkout");
    for path in [&gobby_home, &build_root, &workspace] {
        fs::create_dir_all(path)?;
    }
    let build_root = build_root.canonicalize()?;
    let inputs = inputs_with_build_root(&gobby_home, &build_root, &workspace);
    let outside = tempfile::tempdir()?;
    fs::write(outside.path().join("kept.txt"), b"kept")?;
    let managed = resolve_nonstrict(&gobby_home.join("runtime").join("managed-executions"));
    let execution = managed.join("execution-two");
    let hook = execution.join("cache/xdg-cache-home/pre-commit/repo1/bin/hook");
    fs::create_dir_all(hook.parent().context("hook has a parent")?)?;
    fs::write(&hook, b"#!/bin/sh\n")?;
    fs::create_dir_all(execution.join("assets/cargo-bin"))?;
    symlink(outside.path(), execution.join("assets/cargo-bin/escape"))?;
    fs::write(execution.join(EXEC_GRACE_MARKER), b"")?;
    // The reissue after the mark.
    fs::write(
        execution.join("bootstrap.json"),
        b"{\"credential_generation\":2}",
    )?;
    fs::write(execution.join("grant.json"), b"{\"grant\":2}")?;
    let env = BTreeMap::from([(
        "GOBBY_MANAGED_EXECUTION_BOOTSTRAP".to_string(),
        text(&execution.join("bootstrap.json")),
    )]);

    let layout = run_layout(&inputs, &env)?;

    assert_eq!(layout.root, execution);
    assert!(execution.is_dir(), "the root holding launch files stays");
    assert_eq!(
        fs::read(execution.join("bootstrap.json"))?,
        b"{\"credential_generation\":2}"
    );
    assert_eq!(fs::read(execution.join("grant.json"))?, b"{\"grant\":2}");
    for gone in [EXEC_GRACE_MARKER, "cache", "assets"] {
        assert!(
            fs::symlink_metadata(execution.join(gone)).is_err(),
            "{gone} survived the kept root removal"
        );
    }
    assert_eq!(fs::read(outside.path().join("kept.txt"))?, b"kept");
    Ok(())
}
