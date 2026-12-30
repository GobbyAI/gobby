use std::fs;
use std::io;
use std::path::Path;

use anyhow::{ensure, Context, Result};
use gobby_core::durable_file::durable_replace;
use gobby_core::provider_hook_config::{
    contains_gobby_hook, merge_groups, rewrite_commands, shell_quote, ProviderHookSettings,
    GOBBY_OWNED,
};
use serde_json::{json, Map, Value};

use super::{toml_config, Provider};

type Object = Map<String, Value>;

pub(super) fn install(
    provider: Provider,
    home: &Path,
    project: &Path,
    ghook: &Path,
    settings: &ProviderHookSettings,
) -> Result<()> {
    let path = provider.hook_file(home);
    let managed = render(provider, ghook, settings)?;
    if provider == Provider::Grok {
        let config = toml_config::grok(&home.join(".grok/config.toml"))?;
        write_json(&path, &managed, true)?;
        return config.commit();
    }

    let (before, corrupt) = match read_json(&path) {
        Ok(settings) => (settings.unwrap_or_default(), false),
        Err(error) if provider == Provider::Codex && error.is::<serde_json::Error>() => {
            (Object::new(), true)
        }
        Err(error) => return Err(error),
    };
    let mut after = before.clone();
    if provider == Provider::Agy {
        after.retain(|_, events| !contains_gobby_hook(events));
        after.extend(managed);
    } else {
        let hooks = if provider == Provider::Droid {
            &mut after
        } else {
            let hooks = after.entry("hooks").or_insert_with(|| json!({}));
            if provider == Provider::Codex && !hooks.is_object() {
                *hooks = json!({});
            }
            hooks
                .as_object_mut()
                .context("provider hooks must be an object")?
        };
        for (event, groups) in managed {
            let groups = groups.as_array().context("expected managed hook groups")?;
            let existing = hooks.remove(&event);
            hooks.insert(event, Value::Array(merge_groups(existing, groups)));
        }
    }

    let config = (provider == Provider::Codex)
        .then(|| {
            toml_config::codex(
                &home.join(".codex/config.toml"),
                &path,
                &before,
                &after,
                home,
                true,
            )
        })
        .transpose()?;
    if corrupt {
        quarantine_codex_hooks(&path)?;
    }
    if after != before || matches!(provider, Provider::Claude | Provider::Codex) {
        write_json(&path, &after, false)?;
    }
    if let Some(config) = config {
        config.commit()?;
    }
    clean_project(provider, project, &path)
}

pub(super) fn uninstall(provider: Provider, home: &Path) -> Result<()> {
    let path = provider.hook_file(home);
    if provider == Provider::Grok {
        if path.try_exists()? {
            fs::remove_file(path)?;
        }
        return Ok(());
    }
    let before = read_json(&path)?.unwrap_or_default();
    let mut after = before.clone();
    remove_owned(provider, &mut after);
    let config = (provider == Provider::Codex)
        .then(|| {
            toml_config::codex(
                &home.join(".codex/config.toml"),
                &path,
                &before,
                &after,
                home,
                false,
            )
        })
        .transpose()?;
    if after != before {
        if provider == Provider::Codex && after.is_empty() {
            fs::remove_file(&path)?;
        } else {
            write_json(&path, &after, provider == Provider::Codex)?;
        }
    }
    if let Some(config) = config {
        config.commit()?;
    }
    Ok(())
}

fn clean_project(provider: Provider, project: &Path, installed: &Path) -> Result<()> {
    let relative = match provider {
        Provider::Claude => ".claude/settings.json",
        Provider::Codex => ".codex/hooks.json",
        Provider::Droid => ".factory/hooks.json",
        Provider::Agy | Provider::Grok => return Ok(()),
    };
    let path = project.join(relative);
    let (Ok(project_file), Ok(installed_file)) = (path.canonicalize(), installed.canonicalize())
    else {
        return Ok(());
    };
    if project_file == installed_file {
        return Ok(());
    }
    if let Some(before) = read_json(&path)? {
        let mut after = before.clone();
        remove_owned(provider, &mut after);
        if after != before {
            write_json(&path, &after, false)?;
        }
    }
    Ok(())
}

fn remove_owned(provider: Provider, settings: &mut Object) {
    if provider == Provider::Agy {
        settings.retain(|_, events| !contains_gobby_hook(events));
        return;
    }
    if provider == Provider::Droid {
        remove_owned_groups(settings);
        return;
    }
    let Some(hooks) = settings.get_mut("hooks").and_then(Value::as_object_mut) else {
        return;
    };
    let had_hooks = !hooks.is_empty();
    remove_owned_groups(hooks);
    if had_hooks && hooks.is_empty() {
        settings.remove("hooks");
    }
}

fn remove_owned_groups(hooks: &mut Object) {
    hooks.retain(|_, value| {
        if !contains_gobby_hook(value) {
            return true;
        }
        let remaining = merge_groups(Some(std::mem::take(value)), &[]);
        *value = Value::Array(remaining);
        value.as_array().is_some_and(|groups| !groups.is_empty())
    });
}

fn read_json(path: &Path) -> Result<Option<Object>> {
    match fs::metadata(path) {
        Ok(metadata) => ensure!(
            metadata.is_file(),
            "provider settings must be a regular file"
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    Ok(Some(serde_json::from_slice(&fs::read(path)?)?))
}

fn write_json(path: &Path, object: &Object, write_through: bool) -> Result<()> {
    let mut data = serde_json::to_vec_pretty(object)?;
    data.push(b'\n');
    publish(path, &data, write_through)
}

fn quarantine_codex_hooks(path: &Path) -> Result<()> {
    let stamp = chrono::Local::now().format("%Y%m%d%H%M%S");
    let salt = uuid::Uuid::new_v4().simple();
    let preserved = path.with_file_name(format!("hooks.json.{stamp}.{salt}.corrupt"));
    drop(fs::File::create_new(&preserved).context("reserve corrupt Codex hook backup")?);
    if let Err(error) = fs::rename(path, &preserved) {
        let _ = fs::remove_file(&preserved);
        return Err(error).context("preserve unusable Codex hooks");
    }
    eprintln!(
        "Preserved unusable Codex hooks at {}. Recover any user hooks from this file.",
        preserved.display()
    );
    Ok(())
}

pub(super) fn publish(path: &Path, data: &[u8], write_through: bool) -> Result<()> {
    let metadata = fs::symlink_metadata(path);
    let destination = match metadata.as_ref() {
        Ok(metadata) if metadata.is_symlink() && write_through => path.canonicalize()?,
        Ok(metadata) => {
            ensure!(
                metadata.is_file() || metadata.is_symlink(),
                "provider hook path is not a file"
            );
            path.to_owned()
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => path.to_owned(),
        Err(error) => {
            return Err(io::Error::new(error.kind(), "cannot inspect provider hook file").into())
        }
    };
    if destination != path {
        ensure!(
            fs::metadata(&destination)?.is_file(),
            "provider hook target is not a file"
        );
    }
    durable_replace(&destination, data, 0o600)?;
    Ok(())
}

fn render(provider: Provider, ghook: &Path, settings: &ProviderHookSettings) -> Result<Object> {
    let template = match provider {
        Provider::Claude => {
            include_str!("../../../../../src/gobby/install/claude/hooks-template.json")
        }
        Provider::Codex => {
            include_str!("../../../../../src/gobby/install/codex/hooks-template.json")
        }
        Provider::Droid => {
            include_str!("../../../../../src/gobby/install/droid/hooks-template.json")
        }
        Provider::Grok => include_str!("../../../../../src/gobby/install/grok/hooks-template.json"),
        Provider::Agy => include_str!("../../../../../src/gobby/install/agy/hooks-template.json"),
    };
    let mut object: Object = serde_json::from_str(template)?;
    let key = if provider == Provider::Agy {
        "gobby"
    } else {
        "hooks"
    };
    let mut events = object
        .remove(key)
        .context("managed template has no events")?;
    let ghook = ghook
        .to_str()
        .context("the hook binary path is not UTF-8")?;
    let prefix = format!("{} {GOBBY_OWNED}", shell_quote(ghook));
    let events = events
        .as_object_mut()
        .context("expected an object of managed events")?;
    for (event, handlers) in events.iter_mut() {
        let command = format!("{prefix} --cli={} --type={event}", provider.name());
        rewrite_commands(handlers, &prefix, &command);
        let timeout = match (provider, event.as_str()) {
            (Provider::Claude, "SessionEnd") => settings.provider_timeout.min(60),
            (Provider::Codex, "Interrupt" | "SessionEnd") => 3,
            (Provider::Agy, "PreToolUse") => {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let hold_timeout =
                    (300.0 + 2.0 * settings.hold_answer_margin_seconds).ceil() as u64;
                settings.provider_timeout.max(hold_timeout)
            }
            _ => settings.provider_timeout,
        };
        set_timeouts(handlers, timeout);
    }
    let events = std::mem::take(events);
    if matches!(provider, Provider::Agy | Provider::Grok) {
        object.insert(key.into(), Value::Object(events));
        Ok(object)
    } else {
        Ok(events)
    }
}

fn set_timeouts(node: &mut Value, timeout: u64) {
    match node {
        Value::Array(nodes) => {
            for node in nodes {
                set_timeouts(node, timeout);
            }
        }
        Value::Object(fields) if fields.get("command").is_some_and(contains_gobby_hook) => {
            fields.insert("timeout".into(), json!(timeout));
        }
        Value::Object(fields) => {
            for node in fields.values_mut() {
                set_timeouts(node, timeout);
            }
        }
        _ => {}
    }
}
