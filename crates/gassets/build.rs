mod build_support;

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use build_support::{
    asset_members, git, portable_key, require_git_success, require_manifest_member, resolve_member,
};

// Relative to the workspace, as declared in package.metadata.gobby.embedded.
const ASSET_ROOT: &str = "src/gobby/install/shared";

fn main() -> io::Result<()> {
    let workspace = cargo_path("CARGO_MANIFEST_DIR")?
        .join("../..")
        .canonicalize()?;
    let output = cargo_path("OUT_DIR")?;
    let shared = collect_assets(&workspace, Path::new(ASSET_ROOT))?;
    write_bundle(&output.join("assets.rs"), shared)?;

    let mut providers = Vec::new();
    for provider in ["claude", "droid"] {
        let root = Path::new("src/gobby/install").join(provider);
        providers.extend(collect_assets(&workspace, &root)?.into_iter().filter_map(
            |(key, target)| {
                (key.starts_with("commands/") || key.starts_with("prompts/"))
                    .then(|| (format!("{provider}/{key}"), target))
            },
        ));
    }
    write_bundle(&output.join("provider_assets.rs"), providers)
}

fn collect_assets(workspace: &Path, asset_root: &Path) -> io::Result<Vec<(String, PathBuf)>> {
    let members = asset_members(workspace, asset_root)?;
    let source_root = workspace.join(asset_root);
    let root = source_root.canonicalize()?;
    watch(&source_root)?;
    watch_git_inputs(workspace, asset_root)?;

    let mut entries = Vec::with_capacity(members.len());
    for member in &members {
        require_manifest_member(&members, member)?;
        let target = resolve_member(&root, member)?.ok_or_else(|| {
            io::Error::other(format!(
                "selected asset is no longer a file: {}",
                member.display()
            ))
        })?;
        let source = source_root.join(member);
        watch(&source)?;
        if target != source {
            watch(&target)?;
        }
        entries.push((portable_key(member)?, target));
    }
    Ok(entries)
}

fn write_bundle(path: &Path, mut entries: Vec<(String, PathBuf)>) -> io::Result<()> {
    entries.sort_unstable_by(|left, right| left.0.cmp(&right.0));

    let mut source = String::from("&[\n");
    for (key, file) in entries {
        let file = path_text(&file)?;
        writeln!(source, "    ({key:?}, include_bytes!({file:?})),").map_err(io::Error::other)?;
    }
    source.push_str("]\n");
    fs::write(path, source)
}

fn watch_git_inputs(workspace: &Path, asset_root: &Path) -> io::Result<()> {
    for name in ["index", "HEAD"] {
        watch(&git_path(workspace, name)?)?;
    }
    let git_link = workspace.join(".git");
    if git_link.is_file() {
        watch(&git_link)?;
    }
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_CONFIG_GLOBAL",
        "GIT_CONFIG_SYSTEM",
        "GIT_CONFIG_NOSYSTEM",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
        "XDG_CONFIG_HOME",
        "HOME",
        "USERPROFILE",
    ] {
        println!("cargo:rerun-if-env-changed={name}");
    }

    // Ignore rules can only change the membership of untracked files. Cargo
    // treats a watched path that is absent as always dirty, so register
    // optional ignore files only when untracked candidates can be affected.
    // The bundle directory watch detects the first such candidate.
    let pathspec = format!(":(literal){}", portable_key(asset_root)?);
    let untracked = git(workspace, &["ls-files", "-z", "--others", "--", &pathspec])?;
    require_git_success(&untracked)?;
    if untracked.stdout.is_empty() {
        return Ok(());
    }
    watch_ignore_inputs(workspace, asset_root)
}

fn watch_ignore_inputs(workspace: &Path, asset_root: &Path) -> io::Result<()> {
    // The bundle directory and Git index watches cover nested and staged ignore files.
    // A new unstaged ancestor .gitignore, info/exclude, or external ignore file
    // outside the bundle waits for another watched change.
    for ancestor in asset_root.ancestors().skip(1) {
        watch_optional(&workspace.join(ancestor).join(".gitignore"))?;
    }
    watch_optional(&git_path(workspace, "info/exclude")?)?;

    let config = git(
        workspace,
        &[
            "config",
            "--show-origin",
            "--null",
            "--list",
            "--name-only",
            "--includes",
        ],
    )?;
    require_git_success(&config)?;
    let mut fields = config.stdout.split(|byte| *byte == 0);
    while let (Some(origin), Some(_name)) = (fields.next(), fields.next()) {
        if let Some(file) = origin.strip_prefix(b"file:") {
            let file = str::from_utf8(file).map_err(io::Error::other)?;
            watch(&workspace.join(file))?;
        }
    }

    let excludes = git(
        workspace,
        &["config", "--path", "--null", "--get", "core.excludesFile"],
    )?;
    if excludes.status.code() == Some(1) {
        let config_home = env::var_os("XDG_CONFIG_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                env::var_os("HOME")
                    .or_else(|| env::var_os("USERPROFILE"))
                    .map(|home| PathBuf::from(home).join(".config"))
            });
        if let Some(config_home) = config_home {
            watch_optional(&config_home.join("git/ignore"))?;
        }
    } else {
        require_git_success(&excludes)?;
        let path = str::from_utf8(&excludes.stdout).map_err(io::Error::other)?;
        let path = path.trim_end_matches('\0');
        if !path.is_empty() {
            watch_optional(&workspace.join(path))?;
        }
    }
    Ok(())
}

fn watch_optional(path: &Path) -> io::Result<()> {
    // Cargo treats missing watched paths as dirty on every build.
    if path.try_exists()? {
        watch(path)?;
    }
    Ok(())
}

fn git_path(workspace: &Path, name: &str) -> io::Result<PathBuf> {
    let output = git(workspace, &["rev-parse", "--git-path", name])?;
    require_git_success(&output)?;
    let path = str::from_utf8(&output.stdout).map_err(io::Error::other)?;
    Ok(workspace.join(path.trim_end_matches(['\r', '\n'])))
}

fn cargo_path(name: &str) -> io::Result<PathBuf> {
    env::var_os(name)
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other(format!("Cargo did not set {name}")))
}

fn path_text(path: &Path) -> io::Result<&str> {
    path.to_str()
        .ok_or_else(|| io::Error::other(format!("asset path is not UTF-8: {}", path.display())))
}

fn watch(path: &Path) -> io::Result<()> {
    let path = path_text(path)?;
    if path.contains(['\r', '\n']) {
        return Err(io::Error::other(format!(
            "Cargo cannot watch a path containing a line break: {path:?}"
        )));
    }
    println!("cargo:rerun-if-changed={path}");
    Ok(())
}
