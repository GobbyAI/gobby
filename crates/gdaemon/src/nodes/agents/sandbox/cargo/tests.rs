//! Replays `tests/agents/test_sandbox_cargo.py` for the files and env the launcher writes. The
//! runner's own target selection stays covered there: the shim execs the same asset bytes.

use super::{CARGO_RUNNER, CargoLaunch, CargoLaunchError, sandbox_cargo_environment};
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};
use tempfile::TempDir;

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Python's `shlex.quote`.
fn quote(value: &str) -> String {
    let safe = !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c));
    if safe {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\"'\"'"))
    }
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// A run with a fake cargo on its search path and a node whose spelling needs quoting.
struct Run {
    _root: TempDir,
    bin: PathBuf,
    node: PathBuf,
    assets: PathBuf,
    workspace: PathBuf,
    target: PathBuf,
}

impl Run {
    fn new() -> Self {
        let root = TempDir::new().unwrap();
        let bin = root.path().join("bin");
        let node_dir = root.path().join("node dir");
        let assets = root.path().join("run").join("assets");
        let workspace = root.path().join("workspace");
        let target = root.path().join("run").join("cargo-target");
        for dir in [&bin, &node_dir, &assets, &workspace, &target] {
            fs::create_dir_all(dir).unwrap();
        }
        let cargo = bin.join("cargo");
        fs::write(&cargo, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();
        let node = node_dir.join("node");
        fs::write(&node, "").unwrap();
        Self {
            _root: root,
            bin,
            node,
            assets,
            workspace,
            target,
        }
    }

    fn prepare(
        &self,
        env: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, String>, CargoLaunchError> {
        sandbox_cargo_environment(&CargoLaunch {
            assets: &self.assets,
            node: &self.node,
            workspace: &self.workspace,
            target: &self.target,
            env,
        })
    }

    fn path_env(&self, path: String) -> BTreeMap<String, String> {
        BTreeMap::from([("PATH".to_string(), path)])
    }
}

#[test]
fn launcher_absent_without_cargo() {
    let run = Run::new();
    let empty = run.bin.parent().unwrap().join("empty-bin");
    fs::create_dir_all(&empty).unwrap();
    let env = run.prepare(&run.path_env(text(&empty))).unwrap();
    assert!(env.is_empty(), "{env:?}");
    assert!(!run.assets.join("cargo-bin").exists());
}

#[test]
fn launcher_writes_runner_and_launcher_with_modes() {
    let run = Run::new();
    let env = run.prepare(&run.path_env(text(&run.bin))).unwrap();
    let directory = run.assets.join("cargo-bin");
    let runner = run.assets.join("cargo-runner.mjs");
    let launcher = directory.join("cargo");
    let workspace = fs::canonicalize(&run.workspace).unwrap();

    assert_eq!(
        env.get("PATH"),
        Some(&format!("{}:{}", text(&directory), text(&run.bin)))
    );
    assert_eq!(
        env.get("GOBBY_SANDBOX_CARGO_WORKSPACE"),
        Some(&text(&workspace))
    );
    assert_eq!(
        env.get("GOBBY_SANDBOX_CARGO_TARGET"),
        Some(&text(&run.target))
    );
    assert_eq!(fs::read(&runner).unwrap(), CARGO_RUNNER);
    assert_eq!(mode(&runner), 0o400);
    assert_eq!(mode(&directory), 0o700);
    assert_eq!(mode(&launcher), 0o500);
    let arguments = [
        text(&run.node),
        text(&runner),
        text(&run.bin.join("cargo")),
        text(&workspace),
        text(&run.target),
    ]
    .iter()
    .map(|argument| quote(argument))
    .collect::<Vec<_>>()
    .join(" ");
    assert_eq!(
        fs::read_to_string(&launcher).unwrap(),
        format!("#!/bin/sh\nexec {arguments} \"$@\"\n")
    );

    // A repeated preparation of the same run replaces its read-only assets.
    let again = run.prepare(&run.path_env(text(&run.bin))).unwrap();
    assert_eq!(again, env);
}

#[test]
fn launcher_drops_previous_run_shim_from_path() {
    let run = Run::new();
    let previous = run
        .bin
        .parent()
        .unwrap()
        .join("previous")
        .join("assets")
        .join("cargo-bin");
    let unrelated = run.bin.parent().unwrap().join("tools").join("cargo-bin");
    let inherited = format!(
        "{}:{}:{}",
        text(&previous),
        text(&unrelated),
        text(&run.bin)
    );
    let env = run.prepare(&run.path_env(inherited)).unwrap();
    let path = env.get("PATH").cloned().unwrap_or_default();
    let entries: Vec<&str> = path.split(':').collect();
    assert_eq!(
        entries,
        [
            text(&run.assets.join("cargo-bin")),
            text(&unrelated),
            text(&run.bin)
        ],
        "a previous run's shim is dropped; another cargo-bin stays"
    );
}

#[test]
fn launcher_requires_absolute_node() {
    let run = Run::new();
    let result = sandbox_cargo_environment(&CargoLaunch {
        assets: &run.assets,
        node: Path::new("node"),
        workspace: &run.workspace,
        target: &run.target,
        env: &run.path_env(text(&run.bin)),
    });
    let error = result.expect_err("a relative node spelling is refused");
    assert!(matches!(error, CargoLaunchError::RelativeNode), "{error:?}");
    assert_eq!(
        error.to_string(),
        "Node.js executable must have an absolute PATH spelling"
    );
}

#[test]
fn shell_overlay_restores_launcher() {
    let run = Run::new();
    let mut inherited = run.path_env(text(&run.bin));
    inherited.insert("BASH_ENV".into(), "/opt/user env/bashrc".into());
    inherited.insert("ZDOTDIR".into(), "/opt/zdot".into());
    let env = run.prepare(&inherited).unwrap();
    let shell = run.assets.join("cargo-shell");
    let bash_env = shell.join("bash-env");
    let directory = run.assets.join("cargo-bin");

    assert_eq!(env.get("BASH_ENV"), Some(&text(&bash_env)));
    assert_eq!(env.get("ZDOTDIR"), Some(&text(&shell)));
    assert_eq!(
        env.get("GOBBY_CARGO_ORIGINAL_BASH_ENV").map(String::as_str),
        Some("/opt/user env/bashrc")
    );
    assert_eq!(
        env.get("GOBBY_CARGO_ORIGINAL_ZDOTDIR").map(String::as_str),
        Some("/opt/zdot")
    );
    assert_eq!(mode(&shell), 0o700);

    let restore_path = format!("export PATH={}:\"$PATH\"\n", quote(&text(&directory)));
    let restore_bash = format!("export BASH_ENV={}\n", quote(&text(&bash_env)));
    assert_eq!(
        fs::read_to_string(&bash_env).unwrap(),
        format!(
            "if [ -r '/opt/user env/bashrc' ]; then . '/opt/user env/bashrc'; fi\n{restore_path}{restore_bash}"
        )
    );
    for name in [".zshenv", ".zprofile", ".zshrc", ".zlogin", ".zlogout"] {
        let original = format!("\"${{GOBBY_CARGO_ORIGINAL_ZDOTDIR:-$HOME}}/{name}\"");
        let mut expected = format!(
            "if [ -n \"$GOBBY_CARGO_ORIGINAL_ZDOTDIR\" ]; then\n  export ZDOTDIR=\"$GOBBY_CARGO_ORIGINAL_ZDOTDIR\"\nelse\n  unset ZDOTDIR\nfi\nif [ -r {original} ]; then . {original}; fi\nexport GOBBY_CARGO_ORIGINAL_ZDOTDIR=\"${{ZDOTDIR-}}\"\n"
        );
        if name != ".zlogout" {
            expected += &format!(
                "{restore_path}export ZDOTDIR={}\n{restore_bash}",
                quote(&text(&shell))
            );
        }
        let file = shell.join(name);
        assert_eq!(fs::read_to_string(&file).unwrap(), expected, "{name}");
        assert_eq!(mode(&file), 0o400, "{name}");
    }

    // A resumed run keeps the operator's originals, not this run's overlay.
    let mut resumed = inherited.clone();
    resumed.extend(env.clone());
    let again = run.prepare(&resumed).unwrap();
    assert_eq!(
        again.get("GOBBY_CARGO_ORIGINAL_BASH_ENV"),
        env.get("GOBBY_CARGO_ORIGINAL_BASH_ENV")
    );
    assert_eq!(
        again.get("GOBBY_CARGO_ORIGINAL_ZDOTDIR"),
        env.get("GOBBY_CARGO_ORIGINAL_ZDOTDIR")
    );
}

/// A live run's launcher keeps its inode across preparations with the same bytes: a deferred
/// Gatekeeper exec scan of the previous launcher must not find its path deleted and recreated.
/// Changed bytes are still rewritten.
#[test]
fn repeated_preparation_keeps_unchanged_assets_in_place() {
    use std::os::unix::fs::MetadataExt;

    let run = Run::new();
    run.prepare(&run.path_env(text(&run.bin))).unwrap();
    let launcher = run.assets.join("cargo-bin").join("cargo");
    let runner = run.assets.join("cargo-runner.mjs");
    let inode = |path: &Path| fs::symlink_metadata(path).unwrap().ino();
    let (launcher_inode, runner_inode) = (inode(&launcher), inode(&runner));

    run.prepare(&run.path_env(text(&run.bin))).unwrap();
    assert_eq!(inode(&launcher), launcher_inode);
    assert_eq!(inode(&runner), runner_inode);
    assert_eq!(mode(&launcher), 0o500);
    assert_eq!(mode(&runner), 0o400);

    let moved = run.bin.parent().unwrap().join("moved-bin");
    fs::create_dir_all(&moved).unwrap();
    fs::copy(run.bin.join("cargo"), moved.join("cargo")).unwrap();
    fs::set_permissions(moved.join("cargo"), fs::Permissions::from_mode(0o755)).unwrap();
    run.prepare(&run.path_env(text(&moved))).unwrap();
    assert!(
        fs::read_to_string(&launcher)
            .unwrap()
            .contains(&quote(&text(&moved.join("cargo"))))
    );
    assert_eq!(mode(&launcher), 0o500);
}
