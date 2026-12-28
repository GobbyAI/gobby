//! Install trees are real, but these process facts never read a live pane.
use super::cases::{BASE, BUSY, Foreground, SPINNER, UNCONFIRMED, foreground, frame};
use super::*;
use crate::terminal_tools::target_gate::foreground::Process;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

const GROUP: u32 = 4321;
const CHILD: u32 = 4322;

impl Process {
    fn new(pid: u32, binary: PathBuf) -> Self {
        Self {
            pid,
            group: GROUP,
            binary,
            script: None,
            birth: 1.0,
        }
    }
}

pub(super) fn default_scene(root: &Path, process: Foreground) -> Result<Option<Processes>> {
    let cli = match process {
        Foreground::Provider => "claude",
        Foreground::Shell => "zsh",
        Foreground::Other(name) => name,
        Foreground::Unreadable | Foreground::MissingGroup => return Ok(None),
    };
    let binary = file(root.join("installed").join(cli))?;
    if process == Foreground::Provider {
        link(&binary, &root.join("bin").join(cli))?;
    }
    Ok(Some(setup(root, binary)))
}

pub(super) struct Processes {
    pub(super) path: PathBuf,
    pub(super) runner: PathBuf,
    pub(super) leader: Process,
    pub(super) child: Option<Process>,
    pub(super) seat: Option<u32>,
}

fn file(path: PathBuf) -> Result<PathBuf> {
    fs::create_dir_all(path.parent().expect("fixture parent"))?;
    fs::write(&path, "fixture")?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
    Ok(path)
}

fn link(target: &Path, path: &Path) -> Result<()> {
    fs::create_dir_all(path.parent().expect("launcher parent"))?;
    symlink(target, path)?;
    Ok(())
}

fn setup(root: &Path, leader: PathBuf) -> Processes {
    Processes {
        path: root.join("bin"),
        runner: root.join("srt/runner.mjs"),
        leader: Process::new(GROUP, leader),
        child: None,
        seat: Some(GROUP),
    }
}

async fn check(
    pool: &Arc<Pool>,
    context: &ToolContext,
    id: &str,
    processes: Processes,
    case: Case,
    failures: &mut Vec<String>,
) -> Result<()> {
    let mut request = RequestCase::new(case, true);
    request.processes = Some(processes);
    let result = run(pool, caller(context.clone()), request).await?;
    if let Err(error) = result.check(id, case.expected(true)) {
        failures.push(error.to_string());
    }
    Ok(())
}

fn admission(admit: bool, busy: bool) -> Case {
    if !admit {
        foreground("unconfirmed", UNCONFIRMED, Foreground::Other("node"))
    } else if busy {
        frame("busy", BUSY, SPINNER)
    } else {
        BASE
    }
}

fn node(root: &Path, script: &str, seat: &str, srt: bool) -> Processes {
    let installed = root.join("npm/claude-code/cli.js");
    let planted = root.join("planted/cli.js");
    let linked = root.join("bin/claude");
    let path = match script {
        "installed" => installed,
        "linked" => linked,
        "declared-package" => planted,
        "missing" => root.join("missing/cli.js"),
        _ => unreachable!(),
    };
    let mut processes = setup(root, root.join("node"));
    if srt {
        processes.leader.script = Some(processes.runner.clone());
        let mut child = Process::new(CHILD, root.join("node"));
        child.script = Some(path);
        processes.seat = Some(CHILD);
        processes.child = Some(child);
    } else {
        processes.leader.script = Some(path);
    }
    let provider = processes.child.as_mut().unwrap_or(&mut processes.leader);
    match seat {
        "own" => (),
        "unrecorded" => processes.seat = None,
        "another-process" => processes.seat = Some(CHILD + 1),
        "impostor" => provider.birth = 2.0,
        "background" => provider.group += 1,
        _ => unreachable!(),
    }
    processes
}

fn node_cases(srt: bool) -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let installed = file(root.join("npm/claude-code/cli.js"))?;
    link(&installed, &root.join("bin/claude"))?;
    file(root.join("planted/cli.js"))?;
    fs::write(
        root.join("planted/package.json"),
        r#"{"name":"@anthropic-ai/claude-code","bin":{"claude":"cli.js"}}"#,
    )?;
    file(root.join("node"))?;
    file(root.join("srt/runner.mjs"))?;
    with_bound_terminal(|pool, context| async move {
        let mut failures = Vec::new();
        let mut ids = std::collections::BTreeSet::new();
        let seats: &[&str] = if srt {
            &["own", "impostor", "another-process"]
        } else {
            &["own", "unrecorded", "impostor", "background"]
        };
        for script in ["installed", "linked", "declared-package", "missing"] {
            for seat in seats {
                for busy in [false, true] {
                    if srt && busy {
                        continue;
                    }
                    let id = format!("{script}/{seat}/{busy}");
                    assert!(ids.insert(id.clone()));
                    let admit = matches!(script, "installed" | "linked") && *seat == "own";
                    check(
                        &pool,
                        &context,
                        &id,
                        node(&root, script, seat, srt),
                        admission(admit, busy),
                        &mut failures,
                    )
                    .await?;
                }
            }
        }
        assert_eq!(ids.len(), if srt { 12 } else { 32 });
        ensure!(failures.is_empty(), "{}", failures.join("\n"));
        Ok(())
    })
}

#[test]
fn foreground_node_matrix() {
    let outcome = node_cases(false);
    assert!(outcome.is_ok(), "{outcome:?}");
}

#[test]
fn foreground_srt_node_matrix() {
    let outcome = node_cases(true);
    assert!(outcome.is_ok(), "{outcome:?}");
}

#[test]
fn foreground_install_tree() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    with_bound_terminal(|pool, context| async move {
        let mut failures = Vec::new();
        let grok = root.join("grok");
        let installed = file(grok.join(".grok/downloads/grok-1.0.78-macos-aarch64"))?;
        link(&installed, &grok.join("bin/grok"))?;
        for (id, relative, admit) in [
            (
                "installed",
                ".grok/downloads/grok-1.0.78-macos-aarch64",
                true,
            ),
            (
                "older-sibling",
                ".grok/downloads/grok-1.0.77-macos-aarch64",
                true,
            ),
            ("unversioned", ".grok/downloads/grok-macos-aarch64", false),
            (
                "look-alike-tree",
                "tmp/.grok/downloads/grok-1.0.77-macos-aarch64",
                false,
            ),
            ("wrong-dir", ".grok/bin/grok-1.0.77-macos-aarch64", false),
        ] {
            let running = file(grok.join(relative))?;
            let missing = grok
                .join("missing")
                .join(running.file_name().expect("build name"));
            check(
                &pool,
                &context,
                id,
                setup(&grok, running),
                admission(admit, false),
                &mut failures,
            )
            .await?;
            check(
                &pool,
                &context,
                &format!("{id}/missing"),
                setup(&grok, missing),
                admission(false, false),
                &mut failures,
            )
            .await?;
        }
        let suffix = "claude.app/Contents/MacOS/claude";
        for (id, launcher, running, admit) in [
            ("direct", "direct", "2.1.348", true),
            ("legacy", "bundle", "2.1.348", true),
            ("older-bundle", "bundle", "bundles/2.1.348@aaa.bbb", true),
            ("newer-bundle", "bundle", "bundles/2.1.350@eee.fff", true),
            ("missing-version-link", "unlinked", "2.1.348", false),
            (
                "direct-with-bundle",
                "direct",
                "bundles/2.1.348@aaa.bbb",
                false,
            ),
            (
                "foreign-bundle",
                "bundle",
                "../other/versions/bundles/2.1.348@aaa.bbb",
                false,
            ),
            (
                "foreign-version",
                "bundle",
                "../other/versions/2.1.348",
                false,
            ),
            ("superseded-version", "direct", "2.1.347", true),
            ("other-tree", "direct", "../other/2.1.347", false),
            ("non-version-name", "direct", "current", false),
            (
                "look-alike-tree",
                "direct",
                "../other/claude/versions/2.1.347",
                false,
            ),
        ] {
            let fixture = root.join(id);
            let versions = fixture.join("versions");
            let running = versions.join(running);
            let running = if running.to_string_lossy().contains("/bundles/") {
                running.join(suffix)
            } else {
                running
            };
            let running = file(running)?;
            let installed = if launcher == "direct" {
                file(versions.join("2.1.348"))?
            } else {
                let current = file(versions.join("bundles/2.1.349@ccc.ddd").join(suffix))?;
                let version_link = versions.join("2.1.349");
                link(&current, &version_link)?;
                if launcher == "bundle" {
                    version_link
                } else {
                    current
                }
            };
            link(&installed, &fixture.join("bin/claude"))?;
            check(
                &pool,
                &context,
                id,
                setup(&fixture, running),
                admission(admit, false),
                &mut failures,
            )
            .await?;
            if id == "superseded-version" {
                let old_alias = fixture.join("old");
                link(&versions.join("2.1.347"), &old_alias)?;
                check(
                    &pool,
                    &context,
                    "superseded-symlink",
                    setup(&fixture, old_alias),
                    BASE,
                    &mut failures,
                )
                .await?;
                check(
                    &pool,
                    &context,
                    "missing-version",
                    setup(&fixture, versions.join("2.1.340")),
                    admission(false, false),
                    &mut failures,
                )
                .await?;
            }
        }
        for cli in ["agy", "claude", "codex", "droid", "grok"] {
            let fixture = root.join("names").join(cli);
            let installed = file(fixture.join("installed").join(cli))?;
            let planted = file(fixture.join("planted").join(cli))?;
            let linked = fixture.join("linked").join(cli);
            link(&installed, &fixture.join("bin").join(cli))?;
            link(&planted, &linked)?;
            for (label, binary, admit) in [
                ("installed", installed, true),
                ("planted", planted, false),
                ("linked", linked, false),
                ("short-name", PathBuf::from(cli), false),
            ] {
                check(
                    &pool,
                    &context,
                    &format!("{cli}/{label}"),
                    setup(&fixture, binary),
                    admission(admit, false),
                    &mut failures,
                )
                .await?;
            }
        }
        ensure!(failures.is_empty(), "{}", failures.join("\n"));
        Ok(())
    })
}

#[test]
fn foreground_srt_native_matrix() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let build = file(root.join("versions/2.1.349"))?;
    link(&build, &root.join("bin/claude"))?;
    let runner = file(root.join("srt/runner.mjs"))?;
    let copy = file(root.join("other/runner.mjs"))?;
    let node = file(root.join("node"))?;
    let shell = file(root.join("zsh"))?;
    let foreign = file(root.join("other/2.1.349"))?;
    with_bound_terminal(|pool, context| async move {
        let mut failures = Vec::new();
        for (id, case) in [
            ("native-child", BASE),
            ("unrecorded", admission(false, false)),
            ("impostor", admission(false, false)),
            ("another-process", admission(false, false)),
            ("none", admission(false, false)),
            ("shell", admission(false, false)),
            ("node", admission(false, false)),
            ("foreign-build", admission(false, false)),
            ("left-group", admission(false, false)),
            ("runner-copy", admission(false, false)),
            (
                "password",
                frame("password", cases::CREDENTIAL, "Password:"),
            ),
            (
                "human-draft",
                cases::composer("human-draft", Composer::Draft),
            ),
            ("live-turn", frame("live-turn", BUSY, SPINNER)),
        ] {
            let mut processes = setup(&root, node.clone());
            processes.leader.script = Some(if id == "runner-copy" {
                copy.clone()
            } else {
                runner.clone()
            });
            processes.seat = Some(CHILD);
            let mut child = Process::new(
                CHILD,
                match id {
                    "shell" => shell.clone(),
                    "node" => node.clone(),
                    "foreign-build" => foreign.clone(),
                    _ => build.clone(),
                },
            );
            match id {
                "unrecorded" => processes.seat = None,
                "impostor" => child.birth = 2.0,
                "another-process" => processes.seat = Some(CHILD + 1),
                "left-group" => child.group += 1,
                _ => (),
            }
            if id != "none" {
                processes.child = Some(child);
            }
            check(&pool, &context, id, processes, case, &mut failures).await?;
        }
        ensure!(failures.is_empty(), "{}", failures.join("\n"));
        Ok(())
    })
}
