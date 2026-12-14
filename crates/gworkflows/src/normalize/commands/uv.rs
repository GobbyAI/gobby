//! UV options, project and lockfile classification
//! (`_normalization_base_commands.py:61-226,524-561`).

use super::{formatter_mutation, unresolved_execution_metadata, wrapper_options_end};
use crate::normalize::metadata::path_is_unresolved;
use crate::normalize::operands::shell_positional_args_after;
use crate::normalize::paths::rebase_shell_path;
use crate::normalize::segments::{SegmentKind, ShellSegmentMetadata, truthy};
use crate::normalize::shell::{ShellDialect, scan_shell_command};
use crate::seams::{CheckoutReads, LocalProof, NodeCheckoutBackend};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Python's `UV_VALUE_OPTIONS`.
pub(crate) const UV_VALUE_OPTIONS: &[&str] = &[
    "--extra",
    "--no-extra",
    "--group",
    "--no-group",
    "--only-group",
    "--no-editable-package",
    "--env-file",
    "-w",
    "--with",
    "--with-editable",
    "--with-requirements",
    "--package",
    "--python-platform",
    "--index",
    "--default-index",
    "-i",
    "--index-url",
    "--extra-index-url",
    "-f",
    "--find-links",
    "--index-strategy",
    "--keyring-provider",
    "-P",
    "--upgrade-package",
    "--upgrade-group",
    "--resolution",
    "--prerelease",
    "--prerelease-package",
    "--fork-strategy",
    "--exclude-newer",
    "--exclude-newer-package",
    "--no-sources-package",
    "--reinstall-package",
    "--link-mode",
    "-C",
    "--config-setting",
    "--config-settings-package",
    "--no-build-isolation-package",
    "--no-build-package",
    "--no-binary-package",
    "--cache-dir",
    "--refresh-package",
    "-p",
    "--python",
    "--color",
    "--allow-insecure-host",
    "--directory",
    "--project",
    "--config-file",
    "--from",
    "-c",
    "--constraints",
    "--build-constraints",
    "--overrides",
    "-b",
    "--torch-backend",
    "--python-preference",
    "--python-downloads",
];

const UV_FLAG_OPTIONS: &[&str] = &[
    "--all-extras",
    "--dev",
    "--no-dev",
    "--only-dev",
    "--no-default-groups",
    "--all-groups",
    "-m",
    "--module",
    "--no-editable",
    "--exact",
    "--no-env-file",
    "--isolated",
    "--active",
    "--no-sync",
    "--locked",
    "--frozen",
    "-s",
    "--script",
    "--gui-script",
    "--all-packages",
    "--no-project",
    "--no-index",
    "-U",
    "--upgrade",
    "--no-sources",
    "--reinstall",
    "--compile-bytecode",
    "--no-build-isolation",
    "--no-build",
    "--no-binary",
    "--require-build-hashes",
    "--no-require-build-hashes",
    "-n",
    "--no-cache",
    "--refresh",
    "--managed-python",
    "--no-managed-python",
    "--no-python-downloads",
    "-q",
    "--quiet",
    "-v",
    "--verbose",
    "--system-certs",
    "--native-tls",
    "--offline",
    "--no-progress",
    "--no-config",
    "-h",
    "--help",
    "--lfs",
    "--check",
    "--diff",
    "--dry-run",
    "-V",
    "--version",
];

/// Options that pull a package into a runner's environment.
pub(super) const UV_PACKAGE_OPTIONS: &[&str] = &[
    "--from",
    "-w",
    "--with",
    "--with-editable",
    "--with-requirements",
];

/// uv takes its project root and working directory from these variables as well as
/// options, so a command that sets one can move the lockfile outside its literal paths.
const UV_PROJECT_ENV_VARS: &[&str] = &[
    "UV_PROJECT",
    "UV_WORKING_DIR",
    "UV_PROJECT_ENVIRONMENT",
    "UV_CONFIG_FILE",
];

/// Scripts keep inline metadata in their own file, and `--package` selects another member.
const UV_UNRESOLVED_TARGET_FLAGS: [&str; 3] = ["--script", "-s", "--package"];

/// Lockfile writers and the files each one rewrites at the resolved project root.
fn lockfile_outputs(operation: &str) -> Option<&'static [&'static str]> {
    match operation {
        "lock" => Some(&["uv.lock"]),
        "add" | "remove" => Some(&["uv.lock", "pyproject.toml"]),
        _ => None,
    }
}

/// What `_uv_options` proved: where parsing stopped, the working directory after any
/// `--directory`, and the options seen.
pub(super) struct UvOptions {
    pub(super) end: usize,
    pub(super) cwd: Option<String>,
    pub(super) flags: BTreeSet<String>,
}

/// `-[qv]+`.
pub(super) fn verbosity(word: &str) -> bool {
    word.len() > 1 && word[1..].chars().all(|char| matches!(char, 'q' | 'v'))
}

/// Parse known option arities; an unknown option cannot prove the executable boundary.
pub(super) fn uv_options(
    parts: &[String],
    mut start: usize,
    mut cwd: Option<String>,
    interspersed: bool,
    value_options: &dyn Fn(&str) -> bool,
    mut values: Option<&mut BTreeMap<String, String>>,
) -> Option<UvOptions> {
    let mut flags = BTreeSet::new();
    while let Some(word) = parts.get(start) {
        if !word.starts_with('-') {
            if interspersed {
                start += 1;
                continue;
            }
            break;
        }
        if word == "--" {
            return Some(UvOptions {
                end: start + 1,
                cwd,
                flags,
            });
        }
        let (option, attached) = match word.split_once('=') {
            Some((option, value)) => (option, Some(value)),
            None => (word.as_str(), None),
        };
        if value_options(option) {
            flags.insert(option.to_owned());
            let value = match attached {
                Some(value) => value,
                None => {
                    start += 1;
                    parts.get(start)?.as_str()
                }
            };
            if let Some(values) = values.as_deref_mut() {
                values.insert(option.to_owned(), value.to_owned());
            }
            if option == "--directory" {
                cwd = Some(rebase_shell_path(value, cwd.as_deref()));
            }
        } else if UV_FLAG_OPTIONS.contains(&word.as_str()) {
            flags.insert(word.clone());
        } else if !word.starts_with("--")
            && word.chars().count() > 2
            && value_options(&word.chars().take(2).collect::<String>())
        {
            // Attached short-option value, e.g. -p3.13.
            flags.insert(word.chars().take(2).collect());
        } else if !verbosity(word) {
            return None;
        }
        start += 1;
    }
    Some(UvOptions {
        end: start,
        cwd,
        flags,
    })
}

fn uv_value_option(option: &str) -> bool {
    UV_VALUE_OPTIONS.contains(&option)
}

/// Whether uv resolves this directory to itself: its own pyproject, and no ancestor
/// workspace. A node-origin checkout is never proven: the hub's disk is not the node's.
pub(crate) fn uv_project_is_proven<B: NodeCheckoutBackend>(
    directory: &str,
    reads: &CheckoutReads<'_, B>,
) -> bool {
    reads.uv_standalone_proof(Path::new(directory)) == LocalProof::Proven(())
}

/// Literal files a uv lock, add or remove writes, or None when its project is not literal.
pub(crate) fn uv_lockfile_targets<B: NodeCheckoutBackend>(
    parts: &[String],
    cwd: Option<&str>,
    reads: &CheckoutReads<'_, B>,
) -> Option<Vec<String>> {
    let mut values = BTreeMap::new();
    let lead = uv_options(
        parts,
        1,
        cwd.map(str::to_owned),
        false,
        &uv_value_option,
        Some(&mut values),
    )?;
    let outputs = lockfile_outputs(parts.get(lead.end)?)?;
    let trailing = uv_options(
        parts,
        lead.end + 1,
        lead.cwd,
        true,
        &uv_value_option,
        Some(&mut values),
    )?;
    if UV_UNRESOLVED_TARGET_FLAGS
        .iter()
        .any(|flag| lead.flags.contains(*flag) || trailing.flags.contains(*flag))
    {
        return None;
    }
    let root = trailing.cwd;
    let directory = match values.get("--project") {
        None => root?,
        Some(project) => rebase_shell_path(project, root.as_deref()),
    };
    if !directory.starts_with('/') || !uv_project_is_proven(&directory, reads) {
        return None;
    }
    let base = directory.trim_end_matches('/');
    Some(
        outputs
            .iter()
            .map(|name| format!("{base}/{name}"))
            .collect(),
    )
}

/// Whether shell text sets a uv project variable, or cannot be parsed to rule one out.
pub(crate) fn names_uv_project_variable(text: &str) -> bool {
    let Ok(scan) = scan_shell_command(text, ShellDialect::Bash) else {
        return true;
    };
    scan.tokens.iter().any(|token| {
        let name = token
            .value
            .split_once('=')
            .map_or(token.value.as_str(), |(name, _)| name);
        UV_PROJECT_ENV_VARS.contains(&name.strip_suffix('+').unwrap_or(name))
    })
}

/// Fail a repository write closed when the command sets a uv project variable.
pub(crate) fn apply_uv_project_redirect(result: Value, texts: &[String]) -> Value {
    let Value::Object(mut fields) = result else {
        return result;
    };
    let write = fields.get("canonical_tool_kind") == Some(&Value::String("write".into()));
    let mutation = fields.get("canonical_repo_mutation").is_some_and(truthy);
    if write && mutation && texts.iter().any(|text| names_uv_project_variable(text)) {
        fields.insert(
            "_canonical_repo_mutation_scope_unknown".into(),
            Value::Bool(true),
        );
    }
    Value::Object(fields)
}

fn write(paths: Vec<String>) -> ShellSegmentMetadata {
    let mut metadata = ShellSegmentMetadata::new(SegmentKind::Write);
    metadata.write_paths = paths.clone();
    metadata.paths = paths;
    metadata.repo_mutation = true;
    metadata
}

/// Attribute a plain UV operation to its checkout without claiming individual outputs.
fn plain_checkout_write<B: NodeCheckoutBackend>(
    parts: &[String],
    scope: Option<&str>,
    reads: &mut CheckoutReads<'_, B>,
) -> Option<ShellSegmentMetadata> {
    let [_, operation] = parts else {
        return None;
    };
    if !matches!(operation.as_str(), "lock" | "sync") || reads.node_origin() {
        return None;
    }
    let scope =
        scope.filter(|path| Path::new(path).is_absolute() && !path_is_unresolved(path, None))?;
    let directory = reads.checkout_probe(scope).ok()?;
    let checkout = reads.checkout_root(&directory).ok()??;
    // Without a standalone project, UV may discover configuration above the checkout.
    if !uv_project_is_proven(directory.to_str()?, reads)
        && (directory != checkout
            || reads.uv_project_ancestry_absent(&directory) != LocalProof::Proven(()))
    {
        return None;
    }
    if operation == "sync" {
        let environment = directory.join(".venv");
        if !reads
            .checkout_probe(environment.to_str()?)
            .ok()?
            .starts_with(&directory)
        {
            return None;
        }
    }
    let mut metadata = write(Vec::new());
    metadata
        .paths
        .push(checkout.into_os_string().into_string().ok()?);
    metadata.extra = Some(Map::from_iter([
        ("canonical_edit_file_paths".into(), json!([])),
        ("canonical_dirty_edit_paths".into(), json!([])),
    ]));
    Some(metadata)
}

/// The `uv` branch of `classify_base_command`; None continues to the later branches.
pub(super) fn classify_uv<B: NodeCheckoutBackend>(
    parts: &[String],
    cwd: Option<&str>,
    scope: Option<&str>,
    reads: &mut CheckoutReads<'_, B>,
) -> Option<ShellSegmentMetadata> {
    let index = wrapper_options_end(parts, 1, UV_VALUE_OPTIONS);
    let operation = parts.get(index).map_or("", String::as_str);
    let has = |words: &[&str]| parts.iter().any(|word| words.contains(&word.as_str()));
    if matches!(operation, "format" | "sync") {
        let format = operation == "format";
        let value_option =
            |option: &str| uv_value_option(option) || (format && option == "--version");
        let Some(parsed) = uv_options(
            parts,
            index + 1,
            cwd.map(str::to_owned),
            true,
            &value_option,
            None,
        ) else {
            return Some(unresolved_execution_metadata(
                &ShellSegmentMetadata::new(SegmentKind::Execute),
                scope,
                &[],
                false,
            ));
        };
        let flagged = |words: &[&str]| words.iter().any(|word| parsed.flags.contains(*word));
        if format && !flagged(&["--check", "--diff", "--help", "-h"]) {
            return Some(formatter_mutation());
        }
        if !format
            && !flagged(&[
                "--locked",
                "--frozen",
                "--dry-run",
                "--check",
                "--help",
                "-h",
            ])
        {
            return Some(
                plain_checkout_write(parts, scope, reads).unwrap_or_else(|| write(Vec::new())),
            );
        }
    }
    if operation == "init" {
        return Some(write(Vec::new()));
    }
    let lock_check = operation == "lock" && has(&["--check", "--check-exists"]);
    if matches!(operation, "add" | "remove" | "lock") && !lock_check {
        let metadata = uv_lockfile_targets(parts, scope, reads)
            .map(write)
            .or_else(|| plain_checkout_write(parts, scope, reads));
        return Some(metadata.unwrap_or_else(|| write(Vec::new())));
    }
    if operation == "version" && !has(&["--dry-run"]) {
        let options: BTreeSet<String> = UV_VALUE_OPTIONS
            .iter()
            .chain(&["--output-format", "--bump"])
            .map(|option| (*option).to_owned())
            .collect();
        let values = shell_positional_args_after(parts, index + 1, "", Some(&options), None);
        let bump = parts
            .get(index + 1..)
            .unwrap_or_default()
            .iter()
            .any(|word| word.split_once('=').map_or(word.as_str(), |(name, _)| name) == "--bump");
        if !values.is_empty() || bump {
            return Some(write(Vec::new()));
        }
    }
    None
}
