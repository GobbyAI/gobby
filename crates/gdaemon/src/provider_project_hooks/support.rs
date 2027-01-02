use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::assets::{EmbeddedAssets, Fingerprint, RouterAsset};
use super::files::Kind;
use super::{Object, ProjectFiles, Provider, binary_path, json_bytes, parse_object, path_text};

pub(super) enum Content<'a> {
    None,
    Explicit {
        root: &'a Path,
        router: Option<RouterAsset>,
    },
    Embedded(EmbeddedAssets),
}

pub(super) fn install_content(
    files: &mut ProjectFiles<'_>,
    provider: Provider,
    content: &Content<'_>,
) -> Result<()> {
    let router = match content {
        Content::None => return Ok(()),
        Content::Explicit { root, router } => {
            install_explicit_assets(files, provider, root)?;
            router.as_ref()
        }
        Content::Embedded(embedded) => {
            for (target, bytes) in &embedded.files {
                files
                    .write(target, bytes)
                    .with_context(|| format!("write provider asset {}", target.display()))?;
            }
            Some(&embedded.router)
        }
    };
    if let Some(router) = router {
        install_router(files, provider, router)?;
    }
    Ok(())
}

fn install_explicit_assets(
    files: &mut ProjectFiles<'_>,
    provider: Provider,
    root: &Path,
) -> Result<()> {
    for (source, target, extension) in [
        ("shared/docs", ".gobby/docs", None),
        ("shared/plugins", ".gobby/plugins", Some(OsStr::new("py"))),
    ] {
        copy_assets(
            files,
            &root.join(source),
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
            &root.join(provider.name()).join(directory),
            &provider_folder.join(directory),
            None,
            true,
        )?;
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
    provider: Provider,
    router: &RouterAsset,
) -> Result<()> {
    let target = router_target(provider, &router.name)?;
    if preserve_router_directory(files, provider, &target)? {
        return Ok(());
    }
    if files
        .kind(&target)?
        .is_some_and(|kind| !matches!(kind, Kind::File))
    {
        warn_preserved_router(&target);
        return Ok(());
    }
    match files.read(&target)? {
        Some(existing) if existing.as_slice() == router.bytes.as_ref() => {}
        Some(existing) if !known_fingerprint(&existing, &router.current_digests) => {
            warn_preserved_router(&target);
            return Ok(());
        }
        _ => files.write(&target, &router.bytes)?,
    }

    for (name, fingerprints) in &router.retired {
        if *name != router.name {
            let retired = router_target(provider, name)?;
            retire_if_owned(files, provider, &retired, |bytes| {
                known_fingerprint(bytes, fingerprints)
            })?;
        }
    }
    if provider == Provider::Droid {
        let legacy = Path::new(".factory/skills")
            .join(&router.name)
            .join("SKILL.md");
        retire_if_owned(files, provider, &legacy, |bytes| {
            bytes == router.bytes.as_ref() || known_fingerprint(bytes, &router.current_digests)
        })?;
    }
    Ok(())
}

fn warn_preserved_router(path: &Path) {
    tracing::warn!(target: "gobby.provider_hooks", path = %path.display(), "preserved custom router carrier");
}

fn preserve_router_directory(
    files: &ProjectFiles<'_>,
    provider: Provider,
    path: &Path,
) -> Result<bool> {
    if provider != Provider::Droid {
        return Ok(false);
    }
    let directory = path.parent().context("router carrier has no directory")?;
    let custom = files
        .kind(directory)
        .with_context(|| format!("inspect router directory {}", directory.display()))?
        .is_some_and(|kind| !matches!(kind, Kind::Directory));
    if custom {
        warn_preserved_router(directory);
    }
    Ok(custom)
}

fn known_fingerprint(bytes: &[u8], fingerprints: &[Fingerprint]) -> bool {
    fingerprints.contains(&Sha256::digest(bytes).into())
}

fn retire_if_owned(
    files: &ProjectFiles<'_>,
    provider: Provider,
    path: &Path,
    owned: impl FnOnce(&[u8]) -> bool,
) -> Result<()> {
    if preserve_router_directory(files, provider, path)? {
        return Ok(());
    }
    let Some(kind) = files.kind(path)? else {
        return Ok(());
    };
    if matches!(kind, Kind::File) && files.read(path)?.is_some_and(|bytes| owned(&bytes)) {
        files.remove_file(path)?;
    } else {
        warn_preserved_router(path);
    }
    Ok(())
}

pub(super) fn install_droid_mcp(files: &mut ProjectFiles<'_>, bin_dir: &Path) -> Result<()> {
    let path = Path::new(".factory/mcp.json");
    let original = files.read(path)?;
    let mut settings = original
        .as_deref()
        .map_or_else(|| Ok(Object::new()), parse_object)?;
    let servers = settings.entry("mcpServers").or_insert_with(|| json!({}));
    let servers = servers
        .as_object_mut()
        .context("Droid mcpServers must be a JSON object")?;
    let executable = binary_path(bin_dir, "gmcp");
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
