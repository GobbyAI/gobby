use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::files::Kind;
use super::{
    InstallPaths, Object, ProjectFiles, Provider, binary_path, json_bytes, parse_object, path_text,
};

pub(super) fn install_content(
    files: &mut ProjectFiles<'_>,
    provider: Provider,
    paths: &InstallPaths<'_>,
) -> Result<()> {
    for (source, target, extension) in [
        ("shared/docs", ".gobby/docs", None),
        ("shared/plugins", ".gobby/plugins", Some(OsStr::new("py"))),
    ] {
        copy_assets(
            files,
            &paths.assets_root.join(source),
            Path::new(target),
            extension,
            false,
        )?;
    }
    let provider_folder = provider
        .hook_file()
        .parent()
        .context("provider folder is absent")?;
    for directory in ["commands", "prompts"] {
        copy_assets(
            files,
            &paths.assets_root.join(provider.name()).join(directory),
            &provider_folder.join(directory),
            None,
            true,
        )?;
    }
    if let Some(source) = paths.router_skill {
        install_router(files, source, provider, paths)?;
    }
    Ok(())
}

fn copy_assets(
    files: &mut ProjectFiles<'_>,
    source: &Path,
    target: &Path,
    extension: Option<&OsStr>,
    recursive: bool,
) -> Result<()> {
    let entries = match fs::read_dir(source) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other.context("read installer asset directory")?,
    };
    for entry in entries {
        let entry = entry.context("read installer asset entry")?;
        let source_path = entry.path();
        let target = target.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() && recursive {
            copy_assets(files, &source_path, &target, extension, recursive)?;
        } else if kind.is_file() && extension.is_none_or(|ext| source_path.extension() == Some(ext))
        {
            files.write(
                &target,
                &fs::read(source_path).context("read installer asset")?,
            )?;
        }
    }
    Ok(())
}

fn router_target(provider: Provider, name: &OsStr) -> Result<PathBuf> {
    let path = Path::new(name);
    let mut components = path.components();
    if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
        bail!("router asset name must be a single path component");
    }
    Ok(match provider {
        Provider::Claude => {
            let mut filename = name.to_os_string();
            filename.push(".md");
            Path::new(".claude/commands").join(filename)
        }
        Provider::Droid => Path::new(".agents/skills").join(name).join("SKILL.md"),
        Provider::Codex => bail!("Codex project hooks do not carry a router asset"),
    })
}

fn install_router(
    files: &mut ProjectFiles<'_>,
    source: &Path,
    provider: Provider,
    paths: &InstallPaths<'_>,
) -> Result<()> {
    let current_name = source
        .parent()
        .and_then(Path::file_name)
        .context("router asset must have a named directory")?;
    let target = router_target(provider, current_name)?;
    let incoming = fs::read(source).context("read router asset")?;
    if files
        .kind(&target)?
        .is_some_and(|kind| !matches!(kind, Kind::File))
    {
        return Ok(());
    }
    match files.read(&target)? {
        Some(existing) if existing == incoming => {}
        Some(existing) if !prior_router(&existing, paths) => return Ok(()),
        _ => files.write(&target, &incoming)?,
    }

    for name in paths.retired_router_names {
        if OsStr::new(name) != current_name {
            let retired = router_target(provider, OsStr::new(name))?;
            retire_router(files, &retired, &incoming, paths)?;
        }
    }
    if provider == Provider::Droid {
        let legacy = Path::new(".factory/skills")
            .join(current_name)
            .join("SKILL.md");
        retire_router(files, &legacy, &incoming, paths)?;
    }
    Ok(())
}

fn prior_router(bytes: &[u8], paths: &InstallPaths<'_>) -> bool {
    let hash: [u8; 32] = Sha256::digest(bytes).into();
    paths.router_history.contains(&hash)
}

fn retire_router(
    files: &ProjectFiles<'_>,
    path: &Path,
    incoming: &[u8],
    paths: &InstallPaths<'_>,
) -> Result<()> {
    if matches!(files.kind(path)?, Some(Kind::File))
        && let Some(contents) = files.read(path)?
        && (contents == incoming || prior_router(&contents, paths))
    {
        files.remove_file(path)?;
    }
    Ok(())
}

pub(super) fn install_droid_mcp(
    files: &mut ProjectFiles<'_>,
    paths: &InstallPaths<'_>,
) -> Result<()> {
    let path = Path::new(".factory/mcp.json");
    let original = files.read(path)?;
    let mut settings = original
        .as_deref()
        .map_or_else(|| Ok(Object::new()), parse_object)?;
    let servers = settings.entry("mcpServers").or_insert_with(|| json!({}));
    let servers = servers
        .as_object_mut()
        .context("Droid mcpServers must be a JSON object")?;
    let executable = binary_path(paths.bin_dir, "gmcp");
    let executable = path_text(&executable)?;
    match servers.get_mut("gobby") {
        Some(Value::Object(server)) => {
            let repair = is_legacy_mcp(server);
            if !repair && server.get("type").and_then(Value::as_str) == Some("stdio") {
                return Ok(());
            }
            if repair {
                server.insert("command".into(), Value::String(executable.into()));
                server.insert("args".into(), json!([]));
            }
            server.insert("type".into(), Value::String("stdio".into()));
        }
        Some(_) => return Ok(()),
        None => {
            servers.insert(
                "gobby".into(),
                json!({"type": "stdio", "command": executable, "args": []}),
            );
        }
    }
    if let Some(original) = original {
        files.backup(path, &original)?;
    }
    files.write_through_file_link(path, &json_bytes(&settings)?)
}

fn is_legacy_mcp(server: &Object) -> bool {
    let command = server
        .get("command")
        .and_then(Value::as_str)
        .and_then(|command| command.rsplit(['/', '\\']).next());
    let Some(arguments) = server.get("args").and_then(Value::as_array) else {
        return false;
    };
    if !arguments.iter().all(Value::is_string) {
        return false;
    }
    match (command, arguments.as_slice()) {
        (Some("gobby" | "gobby.exe"), [verb]) => verb == "mcp-server",
        (Some("uv" | "uv.exe"), [run, .., executable, verb]) => {
            run == "run" && executable == "gobby" && verb == "mcp-server"
        }
        _ => false,
    }
}
