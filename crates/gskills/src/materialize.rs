//! Local script generation publication. No route registers this service yet.
//!
//! One scanned snapshot becomes one immutable generation: `<root>/<digest>/scripts/<relative>`
//! beside `<root>/<digest>/provenance.json`. Every generation is written in a private sibling
//! stage, made durable, shown to the trusted checkpoint and published with one rename, so an
//! interruption leaves the previous generation and its provenance as they were.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use gobby_core::json::{self, Json};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::parser::validate_runtime_metadata;
use crate::scanner::{ScanFile, Scanner, Severity};
#[cfg(not(windows))]
use crate::script_cache::ScriptsOwner;
use crate::script_cache::{
    self as cache, StageState, create_private_dir, create_private_dirs, exists, remove_entry,
};

#[cfg(windows)]
mod windows;
#[cfg(all(test, windows))]
pub(crate) use windows::PinnedPublishedScripts;
#[cfg(windows)]
pub(crate) use windows::publish_pinned;

pub(crate) const SCRIPTS_DIR: &str = "scripts";
const SCRIPTS_PREFIX: &str = "scripts/";

#[derive(Debug, PartialEq, Eq)]
pub enum MaterializeError {
    Unavailable,
    Interrupted,
    UnsafePath(String),
    Unsafe(Severity),
    Unowned(PathBuf),
    Exists(PathBuf),
    /// The generation's use guard is unresolved, so it is not replaced.
    InUse(PathBuf),
    TimedOut(String),
    Io(io::ErrorKind),
}

impl fmt::Display for MaterializeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => f.write_str("Script materialization is unavailable"),
            Self::Interrupted => f.write_str("Script materialization was interrupted"),
            Self::UnsafePath(path) => write!(f, "Unsafe skill script path: {path}"),
            Self::Unsafe(severity) => write!(f, "Skill failed script safety scan ({severity})"),
            Self::Unowned(root) => {
                write!(f, "Unowned skill scripts cache root: {}", root.display())
            }
            Self::Exists(path) => write!(f, "Generation already exists: {}", path.display()),
            Self::InUse(path) => write!(f, "Generation is in use: {}", path.display()),
            Self::TimedOut(command) => write!(f, "Timed out running {command}"),
            Self::Io(kind) => write!(f, "Script materialization failed: {kind}"),
        }
    }
}

impl std::error::Error for MaterializeError {}

impl From<io::Error> for MaterializeError {
    fn from(error: io::Error) -> Self {
        Self::Io(error.kind())
    }
}

/// Publish the scripts from one snapshot into a new generation under a trusted cache root.
/// The snapshot is scanned as given and those exact bytes are staged. The trusted checkpoint
/// sees the staged `scripts` directory just before publication; its error abandons the stage.
pub fn publish_literal_generation(
    generation: &Path,
    body: &str,
    files: &[ScanFile<'_>],
    before_publish: impl FnOnce(&Path) -> Result<(), MaterializeError>,
) -> Result<(), MaterializeError> {
    refuse_native_windows()?;
    let payloads = payloads(files)?;
    scan(body, files)?;
    let provenance = Json::Object(vec![
        ("files".into(), file_hashes(&payloads)),
        ("schema_version".into(), Json::Int("1".into())),
    ]);
    publish_staged(
        generation,
        "scripts",
        |stage| write_generation(stage, &payloads, &provenance),
        |stage| before_publish(&stage.join(SCRIPTS_DIR)),
    )
}

/// One resolved skill revision as storage returned it.
pub struct ScriptSnapshot<'a> {
    pub skill_id: &'a str,
    pub skill_name: &'a str,
    pub source_type: Option<&'a str>,
    /// External sources are scanned before anything is written.
    pub external: bool,
    pub body: &'a str,
    pub files: &'a [ScanFile<'a>],
    pub metadata: Option<&'a Map<String, Value>>,
}

/// The published generation and what the caller reports about it. Only [`publish_scripts`]
/// builds one, so its effect paths are always the validated root, generation and scripts
/// directory; callers read them through the accessors.
#[derive(Debug, PartialEq, Eq)]
pub struct PublishedScripts {
    pub(crate) root: PathBuf,
    pub(crate) generation: PathBuf,
    pub(crate) scripts_dir: PathBuf,
    pub files_written: usize,
    pub node_floor: Option<String>,
    /// Why the skill's runtime metadata was ignored, reported ahead of the Node and
    /// dependency warnings as Python orders them.
    pub runtime_warning: Option<String>,
    /// Preserved cache stages, reported last.
    pub warnings: Vec<String>,
}

impl PublishedScripts {
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn generation(&self) -> &Path {
        &self.generation
    }

    pub fn scripts_dir(&self) -> &Path {
        &self.scripts_dir
    }
}

/// Publish a snapshot's generation under `<home>/cache/skill-scripts/<skill id>`, creating the
/// owned root on first use and reusing a complete matching generation.
pub fn publish_scripts(
    home: &Path,
    snapshot: &ScriptSnapshot<'_>,
) -> Result<PublishedScripts, MaterializeError> {
    #[cfg(windows)]
    {
        Ok(publish_pinned(home, snapshot)?.published)
    }
    #[cfg(not(windows))]
    {
        refuse_native_windows()?;
        publish_path(home, snapshot, prepare_publication(snapshot)?)
    }
}

struct PreparedPublication<'a> {
    payloads: Vec<Payload<'a>>,
    runtime: RuntimeSpec,
    digest: String,
    provenance: Json,
}

fn prepare_publication<'a>(
    snapshot: &ScriptSnapshot<'a>,
) -> Result<PreparedPublication<'a>, MaterializeError> {
    let payloads = payloads(snapshot.files)?;
    if snapshot.external {
        scan(snapshot.body, snapshot.files)?;
    }
    if !cache::is_plain_component(snapshot.skill_id) {
        return Err(MaterializeError::UnsafePath(snapshot.skill_id.to_owned()));
    }
    let runtime = runtime_spec(snapshot.metadata);
    let digest = generation_digest(&payloads, &runtime.normalized, snapshot.external)?;
    let provenance = Json::Object(vec![
        ("external_source".into(), Json::Bool(snapshot.external)),
        ("files".into(), file_hashes(&payloads)),
        ("runtime".into(), runtime.normalized.clone()),
        ("schema_version".into(), Json::Int("1".into())),
        ("skill_id".into(), Json::Str(snapshot.skill_id.to_owned())),
        (
            "skill_name".into(),
            Json::Str(snapshot.skill_name.to_owned()),
        ),
        (
            "source_type".into(),
            snapshot
                .source_type
                .map_or(Json::Null, |kind| Json::Str(kind.to_owned())),
        ),
    ]);
    Ok(PreparedPublication {
        payloads,
        runtime,
        digest,
        provenance,
    })
}

#[cfg(not(windows))]
fn publish_path(
    home: &Path,
    snapshot: &ScriptSnapshot<'_>,
    prepared: PreparedPublication<'_>,
) -> Result<PublishedScripts, MaterializeError> {
    let PreparedPublication {
        payloads,
        runtime,
        digest,
        provenance,
    } = prepared;
    let namespace = cache::scripts_namespace(home);
    let root = namespace.join(snapshot.skill_id);
    let generation = root.join(&digest);
    let unsafe_path = |path: &Path| MaterializeError::UnsafePath(path.display().to_string());
    if !cache::prepare_cache_dir(&home.join("cache"), cache::SCRIPTS_NAMESPACE)? {
        return Err(unsafe_path(&namespace));
    }
    let preserved = loop {
        if exists(&root) {
            let lock = cache::lock_root(&root)?;
            if !exists(&root) {
                continue;
            }
            if !cache::root_contained(&root, &[]) {
                return Err(unsafe_path(&root));
            }
            match cache::read_scripts_owner(&root) {
                Some(owner)
                    if owner.skill_id == snapshot.skill_id
                        && owner.skill_name == snapshot.skill_name => {}
                _ => return Err(MaterializeError::Unowned(root)),
            }
            let preserved = cache::sweep_stages(&lock, &root)?;
            if exists(&generation) && !generation_complete(&generation, &payloads, &provenance) {
                // A child that may still run from it keeps the generation in place.
                if cache::generation_in_use(&generation) {
                    return Err(MaterializeError::InUse(generation));
                }
                remove_entry(&generation)?;
            }
            if !exists(&generation) {
                match publish_staged(
                    &generation,
                    "scripts",
                    |stage| write_generation(stage, &payloads, &provenance),
                    |_| Ok(()),
                ) {
                    Ok(()) | Err(MaterializeError::Exists(_)) => {}
                    Err(error) => return Err(error),
                }
            }
            break preserved;
        }
        let lock = cache::lock_namespace(&namespace)?;
        if !cache::namespace_contained(&namespace) {
            return Err(unsafe_path(&namespace));
        }
        let preserved = cache::sweep_stages(&lock, &namespace)?;
        if exists(&root) {
            continue;
        }
        let owner = ScriptsOwner {
            skill_id: snapshot.skill_id.to_owned(),
            skill_name: snapshot.skill_name.to_owned(),
            source_origin: snapshot.source_type.map(str::to_owned),
        };
        let token = format!("{}-{}", snapshot.skill_id, Uuid::new_v4().simple());
        publish_staged(
            &root,
            &format!("root-{token}"),
            |stage| {
                cache::write_scripts_owner(stage, &owner)?;
                let staged = stage.join(&digest);
                create_private_dir(&staged)?;
                write_generation(&staged, &payloads, &provenance)
            },
            |_| Ok(()),
        )?;
        break preserved;
    };
    let warnings = preserved
        .iter()
        .map(|path| cache::preserved_stage_warning(path))
        .collect();
    Ok(PublishedScripts {
        scripts_dir: generation.join(SCRIPTS_DIR),
        root,
        generation,
        files_written: payloads.len(),
        node_floor: runtime.node_floor,
        runtime_warning: runtime.warning,
        warnings,
    })
}

/// One script whose path and content hash were checked.
struct Payload<'a> {
    path: &'a str,
    /// Components below `scripts`, with `//` and `.` collapsed as `PurePosixPath` does.
    relative: Vec<&'a str>,
    content: &'a str,
    hash: String,
}

/// Literal path callbacks require the Unix pathname transaction.
fn refuse_native_windows() -> Result<(), MaterializeError> {
    if cfg!(unix) {
        Ok(())
    } else {
        Err(MaterializeError::Unavailable)
    }
}

fn payloads<'a>(files: &'a [ScanFile<'a>]) -> Result<Vec<Payload<'a>>, MaterializeError> {
    let mut payloads = files
        .iter()
        .map(|file| {
            let relative: Vec<&str> = file
                .path
                .strip_prefix(SCRIPTS_PREFIX)
                .filter(|_| !file.path.contains('\\'))
                .map(|rest| {
                    rest.split('/')
                        .filter(|part| !matches!(*part, "" | "."))
                        .collect()
                })
                .filter(|parts: &Vec<&str>| {
                    !parts.is_empty() && parts.iter().all(|part| cache::is_plain_component(part))
                })
                .ok_or_else(|| MaterializeError::UnsafePath(file.path.to_owned()))?;
            Ok(Payload {
                path: file.path,
                relative,
                content: file.content,
                hash: cache::sha256_bytes(file.content.as_bytes()),
            })
        })
        .collect::<Result<Vec<_>, MaterializeError>>()?;
    payloads.sort_by(|left, right| left.path.cmp(right.path));
    Ok(payloads)
}

fn scan(body: &str, files: &[ScanFile<'_>]) -> Result<(), MaterializeError> {
    let report = Scanner::embedded()
        .scan(body, files)
        .map_err(|_| MaterializeError::Unavailable)?;
    if report.is_safe {
        Ok(())
    } else {
        Err(MaterializeError::Unsafe(report.max_severity))
    }
}

fn file_hashes(payloads: &[Payload<'_>]) -> Json {
    Json::Object(
        payloads
            .iter()
            .map(|payload| (payload.path.to_owned(), Json::Str(payload.hash.clone())))
            .collect(),
    )
}

/// Python's `_generation_digest`: SHA-256 of the canonical JSON of files, runtime and source.
fn generation_digest(
    payloads: &[Payload<'_>],
    runtime: &Json,
    external: bool,
) -> Result<String, MaterializeError> {
    let value = Json::Object(vec![
        ("files".into(), file_hashes(payloads)),
        ("runtime".into(), runtime.clone()),
        ("external_source".into(), Json::Bool(external)),
    ]);
    let encoded =
        json::dumps(&value, json::CANONICAL).map_err(|_| MaterializeError::Unavailable)?;
    Ok(cache::sha256_bytes(encoded.as_bytes()))
}

/// Normalized runtime requirements and the warning for invalid metadata.
struct RuntimeSpec {
    normalized: Json,
    node_floor: Option<String>,
    warning: Option<String>,
}

/// Python's `_runtime_spec`.
fn runtime_spec(metadata: Option<&Map<String, Value>>) -> RuntimeSpec {
    let empty = || Json::Object(Vec::new());
    let metadata_value = metadata.cloned().unwrap_or_default();
    if let Err(error) = validate_runtime_metadata(&metadata_value) {
        return RuntimeSpec {
            normalized: empty(),
            node_floor: None,
            warning: Some(format!("Ignoring invalid runtime metadata: {error}")),
        };
    }
    let Some(runtime) = metadata_value
        .get("gobby")
        .and_then(Value::as_object)
        .and_then(|gobby| gobby.get("runtime"))
        .and_then(Value::as_object)
    else {
        return RuntimeSpec {
            normalized: empty(),
            node_floor: None,
            warning: None,
        };
    };
    let text = |key: &str| runtime.get(key).and_then(Value::as_str).map(str::to_owned);
    let mut normalized = Vec::new();
    let node = text("node");
    if let Some(node) = &node {
        normalized.push(("node".to_owned(), Json::Str(node.clone())));
    }
    if let Some(release) = text("skill_release") {
        normalized.push(("skill_release".to_owned(), Json::Str(release)));
    }
    if let Some(cli) = runtime.get("cli").and_then(Value::as_object) {
        let fields = ["npm", "version", "bin"]
            .into_iter()
            .filter_map(|key| {
                let value = cli.get(key).and_then(Value::as_str)?;
                Some((key.to_owned(), Json::Str(value.to_owned())))
            })
            .collect();
        normalized.push(("cli".to_owned(), Json::Object(fields)));
    }
    RuntimeSpec {
        normalized: Json::Object(normalized),
        node_floor: node,
        warning: None,
    }
}

/// Fill a private stage beside `target`, make it durable, run the checkpoint and publish it
/// with one rename. Any failure removes only the stage this call created.
fn publish_staged(
    target: &Path,
    kind: &str,
    fill: impl FnOnce(&Path) -> Result<(), MaterializeError>,
    before_publish: impl FnOnce(&Path) -> Result<(), MaterializeError>,
) -> Result<(), MaterializeError> {
    let parent = target
        .parent()
        .ok_or_else(|| MaterializeError::UnsafePath(target.display().to_string()))?;
    if exists(target) {
        return Err(MaterializeError::Exists(target.to_path_buf()));
    }
    fs::create_dir_all(parent)?;
    let stage = parent.join(cache::stage_name(
        kind,
        &Uuid::new_v4().simple().to_string(),
    )?);
    create_private_dir(&stage)?;
    let staged = (|| {
        cache::write_stage_state(&stage, StageState::Prelaunch)?;
        fill(&stage)?;
        cache::fsync_tree(&stage)?;
        before_publish(&stage)?;
        if exists(target) {
            return Err(MaterializeError::Exists(target.to_path_buf()));
        }
        fs::rename(&stage, target).map_err(|error| {
            if exists(target) {
                MaterializeError::Exists(target.to_path_buf())
            } else {
                error.into()
            }
        })
    })();
    if let Err(error) = staged {
        let _ = fs::remove_dir_all(&stage);
        return Err(error);
    }
    fs::remove_file(target.join(cache::STAGE_OWNER_FILE))?;
    cache::fsync_directory(target)?;
    cache::fsync_directory(parent)?;
    Ok(())
}

fn write_generation(
    generation: &Path,
    payloads: &[Payload<'_>],
    provenance: &Json,
) -> Result<(), MaterializeError> {
    let scripts = generation.join(SCRIPTS_DIR);
    create_private_dir(&scripts)?;
    for payload in payloads {
        let target = payload
            .relative
            .iter()
            .fold(scripts.clone(), |path, part| path.join(part));
        if let Some(parent) = target.parent() {
            create_private_dirs(&scripts, parent)?;
        }
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .and_then(|mut file| io::Write::write_all(&mut file, payload.content.as_bytes()))?;
    }
    cache::write_provenance(generation, provenance)?;
    Ok(())
}

/// A generation is complete when its provenance parses to the expected fields and every script,
/// reached only through real directories, carries its hash. Fields are compared parsed, since
/// another legitimate writer may format the same provenance differently.
#[cfg(not(windows))]
fn generation_complete(generation: &Path, payloads: &[Payload<'_>], provenance: &Json) -> bool {
    let parse = |text: &[u8]| serde_json::from_slice::<Value>(text).ok();
    let expected = json::dumps(provenance, json::CANONICAL)
        .ok()
        .and_then(|text| parse(text.as_bytes()));
    let recorded = cache::contained(generation, &[cache::PROVENANCE_FILE], false)
        .then(|| fs::read(generation.join(cache::PROVENANCE_FILE)).ok())
        .flatten()
        .and_then(|bytes| parse(&bytes));
    expected.is_some()
        && recorded == expected
        && payloads.iter().all(|payload| {
            let parts: Vec<&str> = [SCRIPTS_DIR]
                .into_iter()
                .chain(payload.relative.iter().copied())
                .collect();
            let target = parts
                .iter()
                .fold(generation.to_path_buf(), |path, part| path.join(part));
            cache::contained(generation, &parts, false)
                && fs::read(&target).is_ok_and(|bytes| cache::sha256_bytes(&bytes) == payload.hash)
        })
}
