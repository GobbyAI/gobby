use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result, ensure};
use gobby_core::provider_hook_config::{
    CODEX_EVENTS, codex_hook_hash, codex_trust_key_path, is_stale_generated_path, shell_quote,
};
use serde_json::Value;
use toml_edit::{DocumentMut, Item, Table, TableLike};

use crate::nodes::agents::repair::update_codex_project_config;

use super::{
    InstallError, Object, ProjectFiles, Provider, binary_path, json_bytes, load_hooks,
    managed_hooks, merge_hooks, path_text,
};

type HookEntries = BTreeMap<String, String>;

pub(super) fn install_codex_worktree_hooks(
    project: &Path,
    bin_dir: &Path,
    home: &Path,
) -> Result<Vec<PathBuf>, InstallError> {
    let (written, trust) = prepare_codex_worktree_trust(project, bin_dir, home)?;
    trust.publish()?;
    Ok(written)
}

pub(super) fn prepare_codex_worktree_trust(
    project: &Path,
    bin_dir: &Path,
    home: &Path,
) -> Result<(Vec<PathBuf>, PendingCodexTrust)> {
    let project = std::path::absolute(project).context("resolve Codex worktree path")?;
    let canonical_project = project.canonicalize().context("resolve Codex worktree")?;
    let worktree_id = file_id(&canonical_project).context("inspect Codex worktree")?;
    let mut files = ProjectFiles::new(&project)?;
    let provider = Provider::Codex;
    let relative = provider.hook_file();
    let command = shell_quote(path_text(&binary_path(bin_dir, "ghook"))?);
    let template = managed_hooks(provider, &command)?;
    let original = files.read(relative).context("read Codex project hooks")?;
    let mut settings = load_hooks(&mut files, provider, original.as_deref())?;
    let previous = trust_entries(&settings, &template, false);
    merge_hooks(&mut settings, template.clone(), provider)?;
    // merge_hooks appends the template's groups for each event. Only those
    // positions receive trust, even when an earlier handler resembles ours.
    let current = trust_entries(&settings, &template, true);
    ensure!(
        !current.is_empty(),
        "no installed Codex project hooks to trust"
    );
    let bytes = json_bytes(&settings)?;
    files.write(relative, &bytes)?;
    let hooks = project.join(relative);
    let canonical_hooks = hooks
        .canonicalize()
        .context("resolve installed Codex hooks")?;
    ensure!(
        canonical_hooks.starts_with(&canonical_project),
        "Codex hooks resolve outside the worktree"
    );
    let hook_id = file_id(&canonical_hooks).context("inspect installed Codex hooks")?;
    let entries = with_paths([&hooks, &canonical_hooks], &current)?;
    let previous = with_paths([&hooks, &canonical_hooks], &previous)?;
    let written = files.written;
    let trust = PendingCodexTrust {
        home: home.to_path_buf(),
        project,
        canonical_project,
        worktree_id,
        relative,
        hooks,
        canonical_hooks,
        hook_id,
        bytes,
        entries,
        previous,
    };
    Ok((written, trust))
}

pub(super) struct PendingCodexTrust {
    home: PathBuf,
    project: PathBuf,
    canonical_project: PathBuf,
    worktree_id: (u64, u64),
    relative: &'static Path,
    hooks: PathBuf,
    canonical_hooks: PathBuf,
    hook_id: (u64, u64),
    bytes: Vec<u8>,
    entries: HookEntries,
    previous: HookEntries,
}

impl PendingCodexTrust {
    pub(super) fn publish(self) -> Result<(), InstallError> {
        update_codex_project_config(&self.home, |text| self.edit(text), || self.verify())?;
        Ok(())
    }

    fn verify(&self) -> Result<()> {
        ensure!(
            self.project.canonicalize()? == self.canonical_project
                && file_id(&self.canonical_project)? == self.worktree_id
                && self.hooks.canonicalize()? == self.canonical_hooks
                && file_id(&self.canonical_hooks)? == self.hook_id
                && ProjectFiles::new(&self.project)?
                    .read(self.relative)?
                    .as_deref()
                    == Some(self.bytes.as_slice()),
            "installed Codex worktree or hooks changed; retry installation"
        );
        Ok(())
    }

    fn edit(&self, text: &str) -> Result<String> {
        let mut config: DocumentMut = text
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid Codex config TOML"))?;
        let root = config.as_table_mut();
        let features = table(root, "features")?;
        features.remove("codex_hooks");
        if features.get("hooks").and_then(Item::as_bool) != Some(true) {
            set_setting(features, "hooks", true);
        }
        self.edit_hooks(table(table(root, "hooks")?, "state")?)?;
        self.edit_projects(table(root, "projects")?)?;
        seed_first_run(table(root, "tui")?)?;
        Ok(config.to_string())
    }

    fn edit_hooks(&self, state: &mut dyn TableLike) -> Result<()> {
        let mut stale_files = BTreeMap::new();
        let stale: Vec<_> = state
            .iter()
            .filter_map(|(key, _)| {
                let path = codex_trust_key_path(key)?;
                let missing = stale_files
                    .entry(path)
                    .or_insert_with(|| confirmed_missing_generated(Path::new(path), &self.home));
                (*missing).then(|| key.to_owned())
            })
            .collect();
        for key in stale.iter().chain(
            self.previous
                .keys()
                .filter(|key| !self.entries.contains_key(*key)),
        ) {
            state.remove(key);
        }
        for (key, hash) in &self.entries {
            let entry = table(state, key)?;
            if entry.remove("enabled").as_ref().and_then(Item::as_bool) == Some(false) {
                tracing::warn!(target: "gobby.provider_hooks", %key, "Codex disabled an installed hook; re-enabling it");
            }
            if entry.get("trusted_hash").and_then(Item::as_str) != Some(hash.as_str()) {
                set_setting(entry, "trusted_hash", hash.as_str());
            }
        }
        Ok(())
    }

    fn edit_projects(&self, projects: &mut dyn TableLike) -> Result<()> {
        let paths = [
            path_text(&self.project)?,
            path_text(&self.canonical_project)?,
        ];
        if paths.iter().all(|path| {
            projects
                .get(path)
                .and_then(Item::as_table_like)
                .and_then(|project| project.get("trust_level"))
                .and_then(Item::as_str)
                == Some("trusted")
        }) {
            return Ok(());
        }
        let stale: Vec<_> = projects
            .iter()
            .map(|(key, _)| key)
            .filter(|key| {
                !paths.contains(key) && confirmed_missing_generated(Path::new(key), &self.home)
            })
            .map(str::to_owned)
            .collect();
        for key in stale {
            projects.remove(&key);
        }
        for path in paths {
            let project = table(projects, path)?;
            if project.get("trust_level").and_then(Item::as_str) != Some("trusted") {
                set_setting(project, "trust_level", "trusted");
            }
        }
        Ok(())
    }
}

fn file_id(path: &Path) -> std::io::Result<(u64, u64)> {
    let metadata = fs::symlink_metadata(path)?;
    Ok((metadata.dev(), metadata.ino()))
}

fn trust_entries(settings: &Object, template: &Object, installed: bool) -> HookEntries {
    let mut entries = HookEntries::new();
    for &(event, label, has_matcher) in CODEX_EVENTS {
        let Some(groups) = settings
            .get("hooks")
            .and_then(|hooks| hooks[event].as_array())
        else {
            continue;
        };
        let Some(managed) = template.get(event).and_then(Value::as_array) else {
            continue;
        };
        let start = if installed {
            groups.len().saturating_sub(managed.len())
        } else {
            0
        };
        for (group_index, group) in groups.iter().enumerate().skip(start) {
            if installed && managed.get(group_index - start) != Some(group) {
                continue;
            }
            let Some(handlers) = group["hooks"].as_array() else {
                continue;
            };
            let matcher = group
                .get("matcher")
                .filter(|matcher| has_matcher && !matcher.is_null());
            for (handler_index, handler) in handlers.iter().enumerate() {
                if !installed
                    && !managed.iter().any(|owned| {
                        owned.get("matcher") == group.get("matcher")
                            && owned["hooks"]
                                .as_array()
                                .is_some_and(|hooks| hooks.contains(handler))
                    })
                {
                    continue;
                }
                if let Some(hash) = codex_hook_hash(label, matcher, handler) {
                    entries.insert(format!("{label}:{group_index}:{handler_index}"), hash);
                }
            }
        }
    }
    entries
}

fn with_paths(paths: [&Path; 2], entries: &HookEntries) -> Result<HookEntries> {
    let mut state = HookEntries::new();
    for path in paths {
        let path = path_text(path)?;
        for (key, hash) in entries {
            state.insert(format!("{path}:{key}"), hash.clone());
        }
    }
    Ok(state)
}

fn table<'a>(parent: &'a mut dyn TableLike, key: &str) -> Result<&'a mut dyn TableLike> {
    if !parent.contains_key(key) {
        parent.insert(key, Item::Table(Table::new()));
    }
    parent
        .get_mut(key)
        .and_then(Item::as_table_like_mut)
        .context("invalid table in Codex config")
}

fn set_setting(table: &mut dyn TableLike, key: &str, setting: impl Into<toml_edit::Value>) {
    let mut setting = setting.into();
    if let Some(previous) = table.get_mut(key).and_then(Item::as_value_mut) {
        *setting.decor_mut() = previous.decor().clone();
        *previous = setting;
    } else {
        table.insert(key, Item::Value(setting));
    }
}

fn confirmed_missing_generated(path: &Path, home: &Path) -> bool {
    if !path.is_absolute()
        || path.components().any(|part| part == Component::ParentDir)
        || !fs::symlink_metadata(path).is_err_and(|error| error.kind() == ErrorKind::NotFound)
    {
        return false;
    }
    let mut parents = path.ancestors().skip(1);
    let Some(parent) = parents.find(|parent| {
        !fs::symlink_metadata(parent).is_err_and(|error| error.kind() == ErrorKind::NotFound)
    }) else {
        return false;
    };
    let Ok(canonical_parent) = parent.canonicalize() else {
        return false;
    };
    let canonical_home = home.canonicalize().ok();
    for root in [".gobby/worktrees", ".gobby/clones"] {
        let requested = home.join(root);
        let canonical_root = requested.canonicalize().ok();
        if path.starts_with(&requested)
            || canonical_home
                .as_ref()
                .is_some_and(|home| path.starts_with(home.join(root)))
            || canonical_root
                .as_ref()
                .is_some_and(|root| path.starts_with(root))
        {
            return canonical_root
                .is_some_and(|root| root.is_dir() && canonical_parent.starts_with(root));
        }
    }
    is_stale_generated_path(path, Some(home))
}

fn seed_first_run(tui: &mut dyn TableLike) -> Result<()> {
    if !tui.contains_key("screen_reader_detection_done") {
        set_setting(tui, "screen_reader_detection_done", true);
    }
    let models = packaged_models();
    if !models.is_empty() {
        let exposure = table(tui, "model_availability_nux")?;
        for model in models {
            if exposure
                .get(model)
                .is_none_or(|count| count.as_integer().is_some_and(|count| count < 4))
            {
                set_setting(exposure, model, 4_i64);
            }
        }
    }
    Ok(())
}

fn packaged_models() -> &'static BTreeSet<String> {
    static MODELS: OnceLock<BTreeSet<String>> = OnceLock::new();
    MODELS.get_or_init(|| {
        let mut models = BTreeSet::new();
        for (path, bytes) in gobby_assets::BUNDLED.under("workflows/agents") {
            let Some(name) = path.strip_prefix("workflows/agents/") else { continue };
            if name.contains('/') || !name.ends_with(".yaml") {
                continue;
            }
            match serde_yaml::from_slice::<Value>(bytes) {
                Ok(value) => collect_codex_models(&value, &mut models),
                Err(_) => tracing::warn!(target: "gobby.provider_hooks", %path, "could not read bundled launch defaults"),
            }
        }
        models
    })
}

fn collect_codex_models(node: &Value, models: &mut BTreeSet<String>) {
    let Some(mapping) = node.as_object() else {
        return;
    };
    for (key, value) in mapping {
        if value.is_object() {
            collect_codex_models(value, models);
        } else if (key == "model" || key.ends_with("_model"))
            && let Some(model) = value
                .as_str()
                .map(str::trim)
                .filter(|model| !model.is_empty() && *model != "inherit")
        {
            let provider_key = format!("{}provider", key.trim_end_matches("model"));
            let provider = mapping.get(&provider_key).unwrap_or(&Value::Null);
            if provider == "codex"
                || ((provider.is_null() || provider == "inherit") && model.starts_with("gpt-"))
            {
                models.insert(model.to_owned());
            }
        }
    }
}
