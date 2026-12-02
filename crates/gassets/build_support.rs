use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};

pub fn git(workspace: &Path, args: &[&str]) -> io::Result<Output> {
    Command::new("git")
        .current_dir(workspace)
        .args(args)
        .output()
}

pub fn require_git_success(output: &Output) -> io::Result<()> {
    if output.status.success() {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "Git exited with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim_end()
    )))
}

pub fn asset_members(workspace: &Path, asset_root: &Path) -> io::Result<Vec<PathBuf>> {
    require_relative(asset_root)?;
    let workspace = workspace.canonicalize()?;
    let root = workspace.join(asset_root).canonicalize()?;
    require_inside(&workspace, &root)?;
    let prefix = git(&workspace, &["rev-parse", "--show-prefix"])?;
    require_git_success(&prefix)?;
    if !prefix
        .stdout
        .iter()
        .all(|byte| matches!(byte, b'\n' | b'\r'))
    {
        return Err(io::Error::other("asset workspace is not the Git root"));
    }

    let pathspec = format!(":(literal){}", portable_key(asset_root)?);
    // Match the input selector used by workspace_source_identity.
    let output = git(
        &workspace,
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
            &pathspec,
        ],
    )?;
    require_git_success(&output)?;
    let selected = str::from_utf8(&output.stdout).map_err(io::Error::other)?;
    let mut members = Vec::new();
    for name in selected.split_terminator('\0') {
        let path = Path::new(name);
        require_relative(path)?;
        let relative = path.strip_prefix(asset_root).map_err(io::Error::other)?;
        require_relative(relative)?;
        if resolve_member(&root, relative)?.is_some() {
            members.push(relative.to_owned());
        }
    }
    members.sort_unstable();
    members.dedup();
    if members.is_empty() {
        return Err(io::Error::other("Git selected no files for bundled assets"));
    }
    Ok(members)
}

pub fn require_manifest_member(members: &[PathBuf], candidate: &Path) -> io::Result<()> {
    require_relative(candidate)?;
    if members
        .binary_search_by(|member| member.as_path().cmp(candidate))
        .is_err()
    {
        return Err(io::Error::other(format!(
            "asset is outside the Git selection: {}",
            candidate.display()
        )));
    }
    Ok(())
}

pub fn resolve_member(root: &Path, relative: &Path) -> io::Result<Option<PathBuf>> {
    let target = match root.join(relative).canonicalize() {
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        result => result?,
    };
    require_inside(root, &target)?;
    Ok(fs::metadata(&target)?.is_file().then_some(target))
}

pub fn portable_key(path: &Path) -> io::Result<String> {
    path.components()
        .map(|component| {
            component.as_os_str().to_str().ok_or_else(|| {
                io::Error::other(format!("asset path is not UTF-8: {}", path.display()))
            })
        })
        .collect::<io::Result<Vec<_>>>()
        .map(|components| components.join("/"))
}

fn require_relative(path: &Path) -> io::Result<()> {
    if path.as_os_str().is_empty()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(io::Error::other(format!(
            "asset path must be a nonempty relative path: {}",
            path.display()
        )));
    }
    Ok(())
}

fn require_inside(root: &Path, candidate: &Path) -> io::Result<()> {
    if !candidate.starts_with(root) {
        return Err(io::Error::other(format!(
            "asset path escapes {}: {}",
            root.display(),
            candidate.display()
        )));
    }
    Ok(())
}
