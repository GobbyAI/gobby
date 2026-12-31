use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, ensure, Context};
use gobby_core::deployment::resolve_user_path;
use gobby_core::durable_file::{try_exclusive_lock, FileLock};
use gobby_core::files_home::{
    held_folder::{HeldEditError, HeldFolder},
    Admitted, Durability, FilesHomeError,
};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

const MANAGED_LOCK: &str = ".rtk-gobby-install.lock";
const MANAGED_SIDECAR: &str = ".rtk-gobby-install.json";
const MANAGED_BIN_DIR: &str = ".gobby/bin";
const MANAGED_BINARY: &str = if cfg!(windows) { "rtk.exe" } else { "rtk" };
const MAX_ARTIFACT_BYTES: u64 = 8 * 1024 * 1024;
const KNOWN_INSTRUCTIONS: [&str; 2] = [
    "fe21cb81e575985263598fd1b280a95faf0a89c97f757e9050844f9ec12def1e",
    "49c368c302c6f63d089f4c1085b242fc50fe22ce5bc34dada6478083000e7c6f",
];
const KNOWN_SCRIPT: &str = "742418d70728fc3b24032fb8ae2c39a13169c2b93218beda23bfaf993d67bfe5";
const HOOK_FILES: [&str; 8] = [
    ".claude/settings.json",
    ".qwen/settings.json",
    ".codex/hooks.json",
    ".grok/hooks/rtk.json",
    ".grok/hooks/gobby.json",
    ".factory/settings.json",
    ".factory/hooks/hooks.json",
    ".gemini/config/hooks.json",
];
const INSTRUCTION_FILES: [&str; 6] = [
    ".claude/CLAUDE.md",
    ".qwen/QWEN.md",
    ".codex/AGENTS.md",
    ".grok/AGENTS.md",
    ".factory/AGENTS.md",
    ".gemini/GEMINI.md",
];
const GENERATED_FILES: [&str; 6] = [
    ".claude/RTK.md",
    ".qwen/RTK.md",
    ".codex/RTK.md",
    ".grok/RTK.md",
    ".factory/RTK.md",
    ".gemini/RTK.md",
];
const LEGACY_SCRIPTS: [&str; 3] = [
    ".claude/hooks/rtk-rewrite.sh",
    ".qwen/hooks/rtk-rewrite.sh",
    ".factory/hooks/rtk-rewrite.sh",
];

#[derive(Clone, Copy)]
pub(crate) enum RtkSelection {
    Set(bool),
    Retain,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RtkBinary {
    pub(crate) path: PathBuf,
    pub(crate) version: String,
}

pub(crate) trait RtkBackend {
    fn rule_state(&mut self) -> anyhow::Result<Option<bool>>;
    fn set_rule_state(&mut self, enabled: bool) -> anyhow::Result<bool>;
    fn ensure_runtime(&mut self) -> anyhow::Result<RtkBinary>;
    fn probe_runtime(&mut self) -> anyhow::Result<Option<RtkBinary>>;
}

#[derive(Debug, Default)]
pub(crate) struct RtkCleanup {
    pub(crate) removed: Vec<PathBuf>,
    pub(crate) backups: Vec<PathBuf>,
    pub(crate) conflicts: Vec<String>,
}

#[derive(Debug, Default)]
pub(crate) struct RtkStatus {
    pub(crate) binary: Option<RtkBinary>,
    pub(crate) rule_enabled: bool,
    pub(crate) managed_binary: bool,
    pub(crate) cleanup: RtkCleanup,
}

#[derive(Debug, Default)]
pub(crate) struct RtkRemoval {
    pub(crate) rule_disabled: bool,
    pub(crate) rule_warning: Option<String>,
    pub(crate) cleanup: RtkCleanup,
}

pub(crate) fn reconcile_rtk(
    home: &Path,
    selection: RtkSelection,
    backend: &mut impl RtkBackend,
) -> anyhow::Result<RtkStatus> {
    let current = backend.rule_state().context("read RTK rule state")?;
    let desired = match selection {
        RtkSelection::Set(enabled) => enabled,
        RtkSelection::Retain => current == Some(true),
    };
    if desired {
        backend.ensure_runtime().context("provision RTK runtime")?;
    }
    let root = HeldFolder::hold(home).context("hold RTK user home")?;
    let cleanup = reconcile_artifacts(home, &root, desired)?;
    let rule_enabled = match selection {
        RtkSelection::Retain => desired,
        RtkSelection::Set(enabled) => {
            let matched = backend
                .set_rule_state(enabled)
                .context("update RTK rule state")?;
            ensure!(!enabled || matched, "no rule declares the RTK handler");
            enabled
        }
    };
    let binary = backend.probe_runtime().context("probe RTK runtime")?;
    let managed_binary = binary.as_ref().is_some_and(|binary| {
        let target = home.join(MANAGED_BIN_DIR).join(MANAGED_BINARY);
        same_path(&binary.path, &target)
            && open_folder(&root, MANAGED_BIN_DIR)
                .ok()
                .flatten()
                .and_then(|bin| admit_managed_install(home, &bin).ok().flatten())
                .is_some_and(|install| install.binary.is_some())
    });
    Ok(RtkStatus {
        binary,
        rule_enabled,
        managed_binary,
        cleanup,
    })
}

pub(crate) fn uninstall_rtk(
    home: &Path,
    backend: &mut impl RtkBackend,
) -> anyhow::Result<RtkRemoval> {
    let (rule_disabled, rule_warning) = match backend.set_rule_state(false) {
        Ok(disabled) => (disabled, None),
        Err(_) => (
            false,
            Some("RTK rule left unchanged because the rule update failed".into()),
        ),
    };
    let root = HeldFolder::hold(home).context("hold RTK user home")?;
    Ok(RtkRemoval {
        rule_disabled,
        rule_warning,
        cleanup: remove_managed_binary(home, &root),
    })
}

fn same_path(actual: &Path, expected: &Path) -> bool {
    actual == expected
        || actual.canonicalize().is_ok_and(|actual| {
            expected
                .canonicalize()
                .is_ok_and(|expected| expected == actual)
        })
}

fn optional_file_error(error: FilesHomeError) -> anyhow::Result<()> {
    match error {
        FilesHomeError::Io(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        error => Err(error.into()),
    }
}

fn open_folder(root: &HeldFolder, relative: &str) -> anyhow::Result<Option<HeldFolder>> {
    let mut components = relative.split('/');
    let first = components.next().context("RTK path has no parent")?;
    let folder = root.folder(OsStr::new(first)).and_then(|folder| {
        components.try_fold(folder, |folder, component| {
            folder.folder(OsStr::new(component))
        })
    });
    match folder {
        Ok(folder) => Ok(Some(folder)),
        Err(error) => {
            optional_file_error(error)?;
            Ok(None)
        }
    }
}

struct Artifact {
    admitted: Admitted<File>,
    bytes: Vec<u8>,
}

fn admit_file(folder: &HeldFolder, name: &OsStr) -> anyhow::Result<Option<Admitted<File>>> {
    match folder.open_owned_admitted(name) {
        Ok(file) => Ok(Some(file)),
        Err(error) => {
            optional_file_error(error)?;
            Ok(None)
        }
    }
}

fn read_artifact(folder: &HeldFolder, name: &OsStr) -> anyhow::Result<Option<Artifact>> {
    admit_file(folder, name)?
        .map(|admitted| {
            let bytes = artifact_bytes(admitted.get())?;
            Ok(Artifact { admitted, bytes })
        })
        .transpose()
}

fn artifact_bytes(file: &File) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(MAX_ARTIFACT_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_ARTIFACT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "RTK artifact exceeds the inspection limit",
        ));
    }
    Ok(bytes)
}

fn revalidate_parent(home: &Path, parent: &str, folder: &HeldFolder) -> anyhow::Result<()> {
    let root = HeldFolder::hold(home).context("reopen RTK user home")?;
    let current = open_folder(&root, parent)?.context("RTK parent no longer exists")?;
    ensure!(
        folder.same_directory(&current)?,
        "RTK parent directory changed"
    );
    Ok(())
}

#[derive(Deserialize)]
struct ManagedRtk {
    path: PathBuf,
    sha256: String,
}

struct ManagedInstall {
    sidecar: Artifact,
    record: ManagedRtk,
    binary: Option<Admitted<File>>,
}

fn binary_digest(mut file: &File) -> io::Result<String> {
    let mut hash = Sha256::new();
    io::copy(&mut file, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

fn admit_managed_install(home: &Path, bin: &HeldFolder) -> anyhow::Result<Option<ManagedInstall>> {
    let Some(sidecar) = read_artifact(bin, OsStr::new(MANAGED_SIDECAR))? else {
        return Ok(None);
    };
    let record: ManagedRtk =
        serde_json::from_slice(&sidecar.bytes).context("invalid Gobby RTK ownership metadata")?;
    let expected = home.join(MANAGED_BIN_DIR).join(MANAGED_BINARY);
    ensure!(
        record.path == expected,
        "managed RTK ownership path does not match {}",
        expected.display()
    );
    let binary = admit_file(bin, OsStr::new(MANAGED_BINARY))?;
    if let Some(binary) = &binary {
        ensure!(
            record.sha256 == binary_digest(binary.get())?,
            "managed RTK binary was modified and was preserved"
        );
    }
    Ok(Some(ManagedInstall {
        sidecar,
        record,
        binary,
    }))
}

fn lock_managed_install(bin: &HeldFolder) -> anyhow::Result<FileLock> {
    let name = OsStr::new(MANAGED_LOCK);
    let file = match bin.create(name) {
        Ok(file) => file,
        Err(FilesHomeError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists => {
            bin.open_owned_admitted(name)?.get().try_clone()?
        }
        Err(error) => return Err(error.into()),
    };
    ensure!(
        try_exclusive_lock(&file)?,
        "another RTK installation operation is active"
    );
    Ok(FileLock::from_locked(file))
}

fn remove_managed_binary(home: &Path, root: &HeldFolder) -> RtkCleanup {
    let mut cleanup = RtkCleanup::default();
    let path = home.join(MANAGED_BIN_DIR);
    let remove = (|| -> anyhow::Result<()> {
        let Some(bin) = open_folder(root, MANAGED_BIN_DIR)? else {
            return Ok(());
        };
        if admit_file(&bin, OsStr::new(MANAGED_SIDECAR))?.is_none() {
            return Ok(());
        }
        let _lock = lock_managed_install(&bin)?;
        if let Some(install) = admit_managed_install(home, &bin)? {
            retire_managed_install(home, &bin, install, &mut cleanup)?;
        }
        Ok(())
    })();
    if let Err(error) = remove {
        cleanup
            .conflicts
            .push(format!("{}: {error:#}", path.display()));
    }
    cleanup
}

fn retire_managed_install(
    home: &Path,
    bin: &HeldFolder,
    install: ManagedInstall,
    cleanup: &mut RtkCleanup,
) -> anyhow::Result<()> {
    let stage_name = format!(".gobby-rtk-{}.retired", Uuid::new_v4().simple());
    let stage_name = OsStr::new(&stage_name);
    let stage = bin.create_edit_stage(stage_name)?;
    let path = home.join(MANAGED_BIN_DIR);
    let recovery = path.join(stage_name);
    let binary_name = OsStr::new(MANAGED_BINARY);
    let sidecar_name = OsStr::new(MANAGED_SIDECAR);
    let mut binary_captured = false;
    let capture = (|| -> anyhow::Result<()> {
        stage.sync()?;
        bin.sync()?;
        revalidate_parent(home, MANAGED_BIN_DIR, bin)?;
        if let Some(binary) = &install.binary {
            match bin.edit_owned_file(binary_name, binary, (&stage, binary_name), None, |file| {
                Ok(binary_digest(file)? == install.record.sha256)
            }) {
                Ok(Durability::Complete) => binary_captured = true,
                Ok(Durability::Uncertain) => {
                    binary_captured = true;
                    bail!("managed RTK binary retirement durability is uncertain");
                }
                Err(error) => {
                    return Err(managed_capture_error(
                        error,
                        &recovery,
                        binary_name,
                        cleanup,
                    ))
                }
            }
        }
        revalidate_parent(home, MANAGED_BIN_DIR, bin)?;
        ensure!(
            admit_file(bin, binary_name)?.is_none(),
            "managed RTK binary name became occupied"
        );
        match bin.edit_owned_file(
            sidecar_name,
            &install.sidecar.admitted,
            (&stage, sidecar_name),
            None,
            |file| Ok(artifact_bytes(file)? == install.sidecar.bytes),
        ) {
            Ok(Durability::Complete) => Ok(()),
            Ok(Durability::Uncertain) => {
                cleanup.backups.push(recovery.join(sidecar_name));
                bail!("managed RTK ownership record retirement durability is uncertain");
            }
            Err(error) => Err(managed_capture_error(
                error,
                &recovery,
                sidecar_name,
                cleanup,
            )),
        }
    })();
    if let Err(error) = capture {
        if binary_captured {
            match stage.rename_new_into(binary_name, bin, binary_name) {
                Ok(()) => {
                    let bin_sync = bin.sync();
                    if let Err(sync) = bin_sync.and(stage.sync()) {
                        cleanup.conflicts.push(format!(
                            "restored RTK binary durability is uncertain: {sync}"
                        ));
                    }
                }
                Err(restore) => {
                    let backup = recovery.join(binary_name);
                    cleanup.conflicts.push(format!(
                        "recover the RTK binary at {}: {restore}",
                        backup.display()
                    ));
                    cleanup.backups.push(backup);
                }
            }
        }
        let _ = bin.remove_private_folder(stage_name, &stage);
        return Err(error);
    }

    drop(install);
    for name in [binary_name, sidecar_name] {
        if name == binary_name && !binary_captured {
            continue;
        }
        cleanup.removed.push(path.join(name));
        if let Err(error) = stage.remove(name) {
            let backup = recovery.join(name);
            cleanup.conflicts.push(format!(
                "could not dispose of {}: {error}",
                backup.display()
            ));
            cleanup.backups.push(backup);
        }
    }
    stage.sync()?;
    bin.remove_private_folder(stage_name, &stage)?;
    bin.sync()?;
    Ok(())
}

fn managed_capture_error(
    error: HeldEditError,
    recovery: &Path,
    name: &OsStr,
    cleanup: &mut RtkCleanup,
) -> anyhow::Error {
    match error {
        HeldEditError::Parked { .. } => {
            let backup = recovery.join(name);
            let message = format!("recover the captured RTK file at {}", backup.display());
            cleanup.backups.push(backup);
            anyhow::Error::from(error).context(message)
        }
        HeldEditError::Restored {
            durability: Durability::Uncertain,
            ..
        } => anyhow::Error::from(error).context("restored RTK file durability is uncertain"),
        _ => error.into(),
    }
}

#[derive(Clone, Copy)]
enum ArtifactKind {
    Hooks,
    Instructions,
    GeneratedFile,
    LegacyScript,
}

enum Edit {
    Replace(Vec<u8>),
    Remove,
}

fn reconcile_artifacts(home: &Path, root: &HeldFolder, remove: bool) -> anyhow::Result<RtkCleanup> {
    let mut result = RtkCleanup::default();
    let groups = [
        (ArtifactKind::Hooks, HOOK_FILES.as_slice()),
        (ArtifactKind::Instructions, INSTRUCTION_FILES.as_slice()),
        (ArtifactKind::GeneratedFile, GENERATED_FILES.as_slice()),
        (ArtifactKind::LegacyScript, LEGACY_SCRIPTS.as_slice()),
    ];
    for (kind, paths) in groups {
        for relative in paths {
            reconcile_artifact(home, root, relative, kind, remove, &mut result)?;
        }
    }
    Ok(result)
}

fn reconcile_artifact(
    home: &Path,
    root: &HeldFolder,
    relative: &str,
    kind: ArtifactKind,
    remove: bool,
    result: &mut RtkCleanup,
) -> anyhow::Result<()> {
    let (parent, name) = relative
        .rsplit_once('/')
        .context("RTK artifact has no parent")?;
    let path = home.join(relative);
    let (folder, original) = match open_folder(root, parent).and_then(|folder| {
        let Some(folder) = folder else {
            return Ok(None);
        };
        Ok(read_artifact(&folder, OsStr::new(name))?.map(|artifact| (folder, artifact)))
    }) {
        Ok(Some(artifact)) => artifact,
        Ok(None) => return Ok(()),
        Err(error) => {
            result
                .conflicts
                .push(format!("{}: {error:#}", path.display()));
            return Ok(());
        }
    };
    let edit = match artifact_edit(home, &original.bytes, kind) {
        Ok((edit, ambiguous)) => {
            if ambiguous {
                result.conflicts.push(format!(
                    "{}: ambiguous RTK hook command preserved",
                    path.display()
                ));
            }
            edit
        }
        Err(error) => {
            result
                .conflicts
                .push(format!("{}: {error:#}", path.display()));
            return Ok(());
        }
    };
    let Some(edit) = edit else { return Ok(()) };
    if !remove {
        result.conflicts.push(format!(
            "{}: direct RTK artifact remains installed",
            path.display()
        ));
        return Ok(());
    }
    apply_artifact_edit(home, relative, &folder, &original, edit, result)
        .with_context(|| format!("edit RTK artifact {}", path.display()))
}

fn apply_artifact_edit(
    home: &Path,
    relative: &str,
    folder: &HeldFolder,
    original: &Artifact,
    edit: Edit,
    result: &mut RtkCleanup,
) -> anyhow::Result<()> {
    let (parent, name) = relative
        .rsplit_once('/')
        .context("RTK artifact has no parent")?;
    let stage_name = format!(".gobby-rtk-{}.bak", Uuid::new_v4().simple());
    let stage_name = OsStr::new(&stage_name);
    let stage = folder.create_edit_stage(stage_name)?;
    let capture = OsStr::new("original");
    let staged = OsStr::new("replacement");
    let backup = home.join(parent).join(stage_name).join(capture);
    let replacement = match &edit {
        Edit::Replace(_) => Some((&stage, staged)),
        Edit::Remove => None,
    };
    let prepared = (|| -> anyhow::Result<()> {
        if let Edit::Replace(bytes) = edit {
            let mut file = stage.create(staged)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
        }
        stage.sync()?;
        folder.sync()?;
        revalidate_parent(home, parent, folder)
    })();
    if let Err(error) = prepared {
        if replacement.is_some() {
            let _ = stage.remove(staged);
        }
        let _ = folder.remove_private_folder(stage_name, &stage);
        return Err(error);
    }

    match folder.edit_owned_file(
        OsStr::new(name),
        &original.admitted,
        (&stage, capture),
        replacement,
        |file| Ok(artifact_bytes(file)? == original.bytes),
    ) {
        Ok(durability) => {
            ensure!(
                durability == Durability::Complete,
                "RTK edit durability is uncertain; recovery is at {}",
                backup.display()
            );
            result.backups.push(backup);
            result.removed.push(home.join(relative));
            Ok(())
        }
        Err(error @ HeldEditError::Parked { .. }) => Err(error)
            .with_context(|| format!("recover the captured RTK artifact at {}", backup.display())),
        Err(error) => {
            if replacement.is_some() {
                let _ = stage.remove(staged);
            }
            let _ = folder.remove_private_folder(stage_name, &stage);
            if matches!(
                error,
                HeldEditError::Restored {
                    durability: Durability::Uncertain,
                    ..
                }
            ) {
                return Err(error).context("restored RTK artifact durability is uncertain");
            }
            Err(error.into())
        }
    }
}

fn artifact_edit(
    home: &Path,
    bytes: &[u8],
    kind: ArtifactKind,
) -> anyhow::Result<(Option<Edit>, bool)> {
    let edit = match kind {
        ArtifactKind::Hooks => return edit_hook_file(home, bytes),
        ArtifactKind::Instructions => edit_instructions(std::str::from_utf8(bytes)?)?
            .map(|text| Edit::Replace(text.into_bytes())),
        ArtifactKind::GeneratedFile => {
            ensure!(
                KNOWN_INSTRUCTIONS.contains(&format!("{:x}", Sha256::digest(bytes)).as_str()),
                "modified RTK.md preserved"
            );
            Some(Edit::Remove)
        }
        ArtifactKind::LegacyScript => {
            ensure!(
                format!("{:x}", Sha256::digest(bytes)) == KNOWN_SCRIPT,
                "modified legacy RTK script preserved"
            );
            Some(Edit::Remove)
        }
    };
    Ok((edit, false))
}

fn edit_hook_file(home: &Path, bytes: &[u8]) -> anyhow::Result<(Option<Edit>, bool)> {
    let source = std::str::from_utf8(bytes).context("could not inspect RTK hooks")?;
    let mut hooks: Value = match serde_json::from_str(source) {
        Ok(hooks) => hooks,
        Err(error) if source.to_ascii_lowercase().contains("rtk") => {
            return Err(error).context("could not inspect RTK hooks")
        }
        Err(_) => return Ok((None, false)),
    };
    let mut ambiguous = false;
    match scrub_hooks(home, &mut hooks, &mut ambiguous) {
        Some(false) => return Ok((None, ambiguous)),
        Some(true) => {}
        None => hooks = Value::Null,
    }
    let mut output = serde_json::to_vec_pretty(&hooks)?;
    output.push(b'\n');
    Ok((Some(Edit::Replace(output)), ambiguous))
}

/// None removes a known hook entry. An ordinary JSON null is kept.
fn scrub_hooks(home: &Path, value: &mut Value, ambiguous: &mut bool) -> Option<bool> {
    if let Some(command) = value.get("command").and_then(Value::as_str) {
        if is_direct_hook(home, command) {
            return None;
        }
        *ambiguous |= command.to_ascii_lowercase().contains("rtk");
    }
    let mut changed = false;
    let mut retain = |child: &mut Value| match scrub_hooks(home, child, ambiguous) {
        Some(edited) => {
            changed |= edited;
            true
        }
        None => {
            changed = true;
            false
        }
    };
    match value {
        Value::Array(entries) => entries.retain_mut(retain),
        Value::Object(entries) => {
            entries.retain(|_, child| retain(child));
            if changed
                && entries
                    .get("hooks")
                    .and_then(Value::as_array)
                    .is_some_and(Vec::is_empty)
                && entries.keys().all(|key| key == "hooks" || key == "matcher")
            {
                return None;
            }
        }
        _ => {}
    }
    Some(changed)
}

fn is_direct_hook(home: &Path, command: &str) -> bool {
    let Ok(words) = shell_words::split(command) else {
        return false;
    };
    let Some((program, arguments)) = words.split_first() else {
        return false;
    };
    let name = Path::new(program).file_name().and_then(OsStr::to_str);
    if let [verb, provider] = arguments {
        return matches!(name, Some("rtk" | "rtk.exe"))
            && verb == "hook"
            && matches!(
                provider.as_str(),
                "claude" | "codex" | "qwen" | "grok" | "droid" | "gemini" | "agy"
            );
    }
    let candidate = match arguments {
        [] => program,
        [script] if matches!(name, Some("bash" | "sh")) => script,
        _ => return false,
    };
    let candidate = candidate
        .strip_prefix("~/")
        .map_or_else(|| PathBuf::from(candidate), |relative| home.join(relative));
    let candidate = resolve_user_path(&candidate);
    LEGACY_SCRIPTS
        .iter()
        .any(|relative| candidate == resolve_user_path(&home.join(relative)))
}

fn edit_instructions(source: &str) -> anyhow::Result<Option<String>> {
    const START: &str = "<!-- rtk-instructions";
    const END: &str = "<!-- /rtk-instructions -->";
    let mut output = String::with_capacity(source.len());
    let mut in_block = false;
    for line in source.split_inclusive('\n') {
        let marker = line.trim();
        if marker.starts_with(START) {
            let version = marker
                .strip_prefix("<!-- rtk-instructions v")
                .and_then(|tail| tail.strip_suffix(" -->"));
            ensure!(
                !in_block
                    && (marker == "<!-- rtk-instructions -->"
                        || version.is_some_and(|version| !version.is_empty()
                            && version.bytes().all(|byte| byte.is_ascii_digit()))),
                "malformed RTK instruction block preserved"
            );
            in_block = true;
        } else if marker == END {
            ensure!(in_block, "malformed RTK instruction block preserved");
            in_block = false;
        } else if !in_block && marker != "@RTK.md" {
            output.push_str(line);
        }
    }
    ensure!(!in_block, "malformed RTK instruction block preserved");
    Ok((output != source).then_some(output))
}
