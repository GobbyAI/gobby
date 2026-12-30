use super::{WorkspaceScope, checked_scope, paths, within};
use anyhow::Result;
use std::{fs, os::unix::fs::symlink, path::Path};

#[test]
fn read_grants_exclude_foreign_aliases_and_globs() -> Result<()> {
    let root = Path::new("/home/agents_workspaces").to_path_buf();
    let own = root.join("project/synthetic-seat/session-7");
    let scope = WorkspaceScope {
        root,
        reads: vec![own.clone()],
        writes: vec![own.clone()],
    };
    let reads = [
        "/home/agents_workspaces",
        "/home/agents_workspaces/foreign",
        "/home",
        "/HOME/AGENTS_WORKSPACES/foreign",
        "/home/agents_workspaces/project/*",
        "/outside",
    ]
    .map(str::to_owned)
    .to_vec();
    assert_eq!(
        scope.restrict(reads, &[paths::text(&own)])?,
        vec!["/outside".to_owned(), paths::text(&own)]
    );
    assert!(within(
        Path::new("/Straße/AGENTS_WORKSPACES/x"),
        Path::new("/STRASSE/agents_workspaces")
    ));
    Ok(())
}

#[test]
fn read_all_does_not_authorize_workspace_writes() -> Result<()> {
    let root = Path::new("/home/agents_workspaces").to_path_buf();
    let own = root.join("project/synthetic-seat/session-7");
    let scope = WorkspaceScope {
        root: root.clone(),
        reads: vec![root.clone()],
        writes: vec![own.clone()],
    };
    assert_eq!(
        scope.restrict(Vec::new(), &[paths::text(&own)])?,
        vec![paths::text(&root)]
    );
    for denied in [
        root,
        own.parent().unwrap().to_path_buf(),
        own.with_file_name("session-8"),
    ] {
        let error = scope
            .restrict(Vec::new(), &[paths::text(&denied)])
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("write grant exceeds agent workspace scope")
        );
    }
    Ok(())
}

#[test]
fn concrete_scope_refuses_globs_and_symlink_redirection() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?.join("agents_workspaces");
    fs::create_dir(&root)?;
    let checked = checked_scope(vec![root.clone()], &root, &root)?;
    assert_eq!(paths::text(&checked[0]), paths::text(&root));
    for component in ["*", "?", "[ab]", "{a,b}"] {
        let error = checked_scope(vec![root.join(component)], &root, &root).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("workspace scope contains glob syntax")
        );
    }
    let foreign = root.join("foreign");
    fs::create_dir(&foreign)?;
    let own = root.join("own");
    symlink(&foreign, &own)?;
    let error = checked_scope(vec![own], &root, &root).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("workspace scope follows an alias")
    );
    Ok(())
}
#[test]
fn write_grants_never_cover_shared_workspace_folders() -> Result<()> {
    use super::super::PolicyInputs;
    use crate::node_commands::{Sandbox, SandboxBackend, SandboxMode};

    let home = tempfile::tempdir()?;
    let gobby_home = home.path().canonicalize()?;
    let source = gobby_home.join("checkout");
    let inputs = PolicyInputs {
        provider: "codex".into(),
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
        source_root: source.clone(),
        project_id: "fixture-project-id".into(),
        project_name: "fixture-project".into(),
        session_id: "fixture-session".into(),
        workspace: source,
        home: gobby_home.clone(),
        gobby_home: gobby_home.clone(),
        build_root: gobby_home.join("build"),
        operator_bootstrap: None,
        credential_authority_roots: Vec::new(),
        env: Default::default(),
        explicit_provider_controls: Default::default(),
        provider_executable: None,
        allow_run_unix_sockets: false,
        daemon_port: 1,
        websocket_port: 2,
        run_id: "fixture-run".into(),
        prewarm_pre_commit_store: false,
        platform: std::env::consts::OS.into(),
        darwin_user_dirs: None,
        definition: Some("fixture-seat".into()),
        session_seq: Some(12),
        epic_seq: None,
        persistent_workspace: false,
        read_all_agent_workspaces: false,
        predecessor_workspace_folders: Vec::new(),
        endpoint_host: None,
    };
    let mut inputs = inputs;
    let root = gobby_home.join("agents_workspaces");
    let project = root.join("fixture-project");
    let definition = project.join("fixture-seat");
    let owners = root.join("fixture-project.git");
    let history = definition.join("history");

    for persistent in [false, true] {
        for epic in [None, Some(42)] {
            inputs.persistent_workspace = persistent;
            inputs.epic_seq = epic;
            let scope = WorkspaceScope::resolve(&inputs)?;
            let folder = if persistent { "current" } else { "session-12" };
            let mut expected = vec![definition.join(folder)];
            if epic.is_some() {
                expected.push(project.join("epics/epic-42"));
            }
            assert_eq!(
                scope.writes, expected,
                "persistent={persistent}, epic={epic:?}"
            );
            for denied in [&root, &project, &definition, &owners, &history] {
                assert!(
                    scope.writes.iter().all(|grant| !within(denied, grant)),
                    "write grant covered {denied:?}"
                );
            }
        }
    }
    Ok(())
}
