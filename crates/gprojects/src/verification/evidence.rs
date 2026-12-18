//! Bounded, descriptor-relative reads of checkout evidence.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fmt::Display;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};

use rustix::fs::{CWD, Dir, Mode, OFlags, openat};
use serde_json::{Map, Value, json};

use super::candidates;
use super::report::{python_str, truthy};

// Python's existing evidence byte and command budgets.
pub(crate) const MAX_FILE_BYTES: u64 = 64 * 1024;
const MAX_CI_COMMANDS: usize = 120;
const MAX_DOC_COMMANDS: usize = 80;
const MAX_DOC_FILES: usize = 40;
const MAX_SCRIPT_TEXT: usize = 500;
pub(super) const MARKER: &str = ".gobby/project.json";
pub(super) const FRONTEND_SUBDIRS: &[&str] = &[
    "web",
    "frontend",
    "client",
    "app",
    "ui",
    "packages/web",
    "packages/frontend",
];

/// Python's `EvidenceBundle`, less the root.
pub(super) struct Evidence {
    /// The marker's `verification` object as read, or empty.
    pub(super) existing: Map<String, Value>,
    /// False when the marker exists but is unreadable, oversized, not UTF-8 or not an object.
    pub(super) intact: bool,
    pub(super) warnings: Vec<String>,
    pub(super) items: Vec<Item>,
    pub(super) python: Option<Python>,
    pub(super) cargo: bool,
    pub(super) nextest: bool,
    pub(super) go: bool,
    pub(super) packages: Vec<Package>,
}

pub(super) struct Python {
    pub(super) src: bool,
    pub(super) tests: bool,
    pub(super) pytest_config: bool,
    pub(super) ruff_config: bool,
    pub(super) mypy_config: bool,
    pub(super) build_system: bool,
    pub(super) mypy_strict: bool,
    pub(super) manager: Option<&'static str>,
    pub(super) project_name: Option<String>,
}

pub(super) struct Package {
    pub(super) subdir: &'static str,
    /// Script names and bodies in manifest order.
    pub(super) scripts: Vec<(String, String)>,
}

/// An evidence kind, ordered by Python's `SOURCE_RANK`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Source {
    Docs,
    Manifest,
    Package,
    Recipe,
    Ci,
    Existing,
}

impl Source {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Docs => "docs",
            Self::Manifest => "manifest",
            Self::Package => "package_script",
            Self::Recipe => "recipe",
            Self::Ci => "ci",
            Self::Existing => "existing",
        }
    }
}

/// Python's `EvidenceItem`.
pub(super) struct Item {
    pub(super) source: String,
    pub(super) kind: Source,
    pub(super) command: Option<String>,
    pub(super) slot: Option<String>,
    pub(super) name: Option<String>,
    pub(super) text: Option<String>,
    pub(super) confidence: f64,
}

impl Item {
    fn new(source: impl Into<String>, kind: Source, confidence: f64) -> Self {
        Self {
            source: source.into(),
            kind,
            command: None,
            slot: None,
            name: None,
            text: None,
            confidence,
        }
    }

    /// `EvidenceItem.to_prompt_dict`: only the truthy optional fields.
    fn prompt(&self) -> Value {
        let mut payload = Map::new();
        payload.insert("source".to_owned(), json!(self.source));
        payload.insert("kind".to_owned(), json!(self.kind.as_str()));
        for (key, value) in [
            ("command", &self.command),
            ("slot", &self.slot),
            ("name", &self.name),
            ("text", &self.text),
        ] {
            if let Some(value) = value.as_deref().filter(|value| !value.is_empty()) {
                payload.insert(key.to_owned(), json!(value));
            }
        }
        if self.confidence != 0.0 {
            payload.insert("confidence".to_owned(), json!(self.confidence));
        }
        Value::Object(payload)
    }
}

impl Evidence {
    /// `EvidenceBundle.to_prompt_dict`.
    pub(super) fn prompt(&self, root_name: &str) -> Value {
        let python = self.python.as_ref().map(|python| {
            json!({
                "path": "pyproject.toml",
                "has_src": python.src,
                "has_tests": python.tests,
                "has_build_system": python.build_system,
                "has_pytest_config": python.pytest_config,
                "has_ruff_config": python.ruff_config,
                "has_mypy_config": python.mypy_config,
                "mypy_strict": python.mypy_strict,
                "package_manager": python.manager,
                "project_name": python.project_name,
            })
        });
        let packages: Vec<Value> = self
            .packages
            .iter()
            .map(|package| {
                let scripts: Map<String, Value> = package
                    .scripts
                    .iter()
                    .map(|(name, body)| (name.clone(), json!(body)))
                    .collect();
                json!({
                    "path": package_path(package.subdir),
                    "subdir": package.subdir,
                    "scripts": scripts,
                })
            })
            .collect();
        json!({
            "project_root_name": root_name,
            "existing_verification": self.existing,
            "warnings": self.warnings,
            "items": self.items.iter().map(Item::prompt).collect::<Vec<_>>(),
            "manifests": {
                "python": python,
                "packages": packages,
                "cargo": self.cargo,
                "nextest": self.nextest,
                "go": self.go,
            },
        })
    }
}

pub(super) fn package_path(subdir: &str) -> String {
    if subdir == "." {
        "package.json".to_owned()
    } else {
        format!("{subdir}/package.json")
    }
}

pub(super) fn open_checkout(path: &Path) -> io::Result<File> {
    Ok(File::from(openat(
        CWD,
        path,
        directory_flags(),
        Mode::empty(),
    )?))
}

fn directory_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

pub(super) fn open_in(root: &File, path: &Path, flags: OFlags) -> io::Result<File> {
    let mut directory = root.try_clone()?;
    let mut components = path.components().peekable();
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        let flags = if components.peek().is_some() {
            directory_flags()
        } else {
            flags
        };
        directory = File::from(openat(&directory, name, flags, Mode::empty())?);
    }
    Ok(directory)
}

pub(super) fn metadata_directory(root: &File) -> io::Result<File> {
    open_in(root, Path::new(".gobby"), directory_flags())
}

fn regular(root: &File, path: &Path) -> io::Result<File> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let file = open_in(root, path, flags)?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(file)
}

/// The marker's bytes, at most one byte past [`MAX_FILE_BYTES`] so a caller can tell an
/// oversized marker. A multiply linked marker is refused.
pub(super) fn marker_bytes(root: &File) -> io::Result<Vec<u8>> {
    let file = regular(root, Path::new(MARKER))?;
    if file.metadata()?.nlink() != 1 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Python's `_collect_existing_project_json` parse: the object, or why it was skipped.
pub(super) fn parse_marker(bytes: &[u8]) -> Result<Map<String, Value>, String> {
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(oversized());
    }
    let text =
        std::str::from_utf8(bytes).map_err(|error| format!("file is not valid UTF-8 ({error})"))?;
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(marker)) => Ok(marker),
        Ok(_) => Err("top-level JSON value is not an object".to_owned()),
        Err(error) => Err(format!("invalid JSON ({error})")),
    }
}

fn oversized() -> String {
    format!("file exceeds MAX_FILE_BYTES ({MAX_FILE_BYTES} bytes)")
}

fn read(root: &File, path: &Path) -> Option<String> {
    let mut bytes = Vec::new();
    regular(root, path)
        .ok()?
        .take(MAX_FILE_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn names(root: &File, path: &Path, extensions: &[&str]) -> Vec<PathBuf> {
    let Ok(directory) = open_in(root, path, directory_flags()) else {
        return Vec::new();
    };
    let Ok(entries) = Dir::read_from(directory) else {
        return Vec::new();
    };
    let mut paths: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|entry| path.join(OsStr::from_bytes(entry.file_name().to_bytes())))
        .filter(|file| {
            file.extension()
                .and_then(OsStr::to_str)
                .is_some_and(|extension| extensions.contains(&extension))
        })
        .collect();
    paths.sort_unstable();
    paths
}

/// Python's `_existing_unique_files`: each physical file once, in name order.
fn unique(root: &File, files: &[&'static str]) -> Vec<&'static str> {
    let mut seen = HashSet::new();
    files
        .iter()
        .copied()
        .filter(|file| {
            regular(root, Path::new(file))
                .and_then(|file| file.metadata())
                .is_ok_and(|metadata| seen.insert((metadata.dev(), metadata.ino())))
        })
        .collect()
}

/// Collects evidence in Python's order. `marker` is the parsed marker, or the reason it was
/// skipped.
pub(super) fn collect(root: &File, marker: Result<&Map<String, Value>, String>) -> Evidence {
    let mut evidence = Evidence {
        existing: Map::new(),
        intact: true,
        warnings: Vec::new(),
        items: Vec::new(),
        python: None,
        cargo: false,
        nextest: false,
        go: false,
        packages: Vec::new(),
    };
    match marker {
        Ok(marker) => existing(&mut evidence, marker),
        Err(reason) => {
            evidence.intact = false;
            evidence.skip(Path::new(MARKER), reason);
        }
    }
    evidence.python = python(root, &mut evidence);
    for subdir in std::iter::once(".").chain(FRONTEND_SUBDIRS.iter().copied()) {
        if let Some(package) = package(root, subdir, &mut evidence) {
            evidence.packages.push(package);
        }
    }
    manifests(root, &mut evidence);
    ci(root, &mut evidence);
    recipes(root, &mut evidence);
    docs(root, &mut evidence);
    evidence
}

impl Evidence {
    fn skip(&mut self, path: &Path, reason: impl Display) {
        self.warnings.push(format!(
            "Skipped structured evidence {}: {reason}.",
            path.display()
        ));
    }

    /// Python's `_read_structured_text`: the whole file as UTF-8, or a warning.
    fn structured(&mut self, root: &File, path: &Path) -> Option<String> {
        let mut bytes = Vec::new();
        let read = regular(root, path)
            .and_then(|file| file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes));
        match read {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
            Err(error) => {
                self.skip(path, format!("could not read file ({error})"));
                return None;
            }
        }
        if bytes.len() as u64 > MAX_FILE_BYTES {
            self.skip(path, oversized());
            return None;
        }
        match String::from_utf8(bytes) {
            Ok(text) => Some(text),
            Err(error) => {
                self.skip(
                    path,
                    format!("file is not valid UTF-8 ({})", error.utf8_error()),
                );
                None
            }
        }
    }

    fn yaml(&mut self, root: &File, path: &Path) -> Option<Value> {
        let text = self.structured(root, path)?;
        match serde_yaml::from_str::<Value>(&text) {
            Ok(data) => Some(data),
            Err(error) => {
                self.skip(path, format!("invalid YAML ({error})"));
                None
            }
        }
    }
}

fn existing(evidence: &mut Evidence, marker: &Map<String, Value>) {
    let Some(verification) = marker.get("verification").and_then(Value::as_object) else {
        return;
    };
    evidence.existing = verification.clone();
    for (name, command) in verification {
        if name == "custom" {
            for (custom, command) in command.as_object().into_iter().flatten() {
                if let Some(command) = command.as_str() {
                    evidence.items.push(Item {
                        command: Some(command.to_owned()),
                        name: Some(custom.clone()),
                        ..Item::new(
                            MARKER,
                            Source::Existing,
                            candidates::existing_confidence(command, true),
                        )
                    });
                }
            }
        } else if let Some(command) = command
            .as_str()
            .filter(|_| candidates::SLOTS.contains(&name.as_str()))
        {
            evidence.items.push(Item {
                command: Some(command.to_owned()),
                slot: Some(name.clone()),
                name: Some(name.clone()),
                ..Item::new(
                    MARKER,
                    Source::Existing,
                    candidates::existing_confidence(command, false),
                )
            });
        }
    }
}

fn python(root: &File, evidence: &mut Evidence) -> Option<Python> {
    let path = Path::new("pyproject.toml");
    let text = evidence.structured(root, path)?;
    let data: toml::Table = match text.parse() {
        Ok(data) => data,
        Err(error) => {
            evidence.skip(
                path,
                format!("invalid TOML ({})", toml_reason(&text, &error)),
            );
            return None;
        }
    };
    let tool = data.get("tool").and_then(toml::Value::as_table);
    let project_name = data
        .get("project")
        .and_then(|v| v.get("name"))
        .and_then(toml::Value::as_str)
        .or_else(|| tool?.get("poetry")?.get("name")?.as_str());
    let has_dir = |name| open_in(root, Path::new(name), directory_flags()).is_ok();
    let table = |name| {
        tool.and_then(|tool| tool.get(name))
            .is_some_and(toml::Value::is_table)
    };
    let python = Python {
        src: has_dir("src"),
        tests: has_dir("tests"),
        pytest_config: table("pytest"),
        ruff_config: table("ruff"),
        mypy_config: table("mypy"),
        build_system: data.get("build-system").is_some_and(toml::Value::is_table),
        mypy_strict: tool
            .and_then(|tool| tool.get("mypy"))
            .and_then(|mypy| mypy.get("strict"))
            .and_then(toml::Value::as_bool)
            == Some(true),
        manager: [
            ("uv.lock", "uv"),
            ("poetry.lock", "poetry"),
            ("pdm.lock", "pdm"),
        ]
        .into_iter()
        .find_map(|(file, manager)| regular(root, Path::new(file)).ok().map(|_| manager)),
        project_name: project_name.map(str::to_owned),
    };
    evidence.items.push(Item {
        text: Some("Python project manifest".to_owned()),
        ..Item::new("pyproject.toml", Source::Manifest, 0.55)
    });
    Some(python)
}

/// `TOMLDecodeError`'s frame: the message, then the 1-based line and column.
fn toml_reason(text: &str, error: &toml::de::Error) -> String {
    let message = error.message().lines().collect::<Vec<_>>().join("; ");
    let Some(offset) = error.span().map(|span| span.start.min(text.len())) else {
        return message;
    };
    let before = text.get(..offset).unwrap_or(text);
    let line = before.matches('\n').count() + 1;
    let column = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
    format!("{message} (at line {line}, column {column})")
}

fn package(root: &File, subdir: &'static str, evidence: &mut Evidence) -> Option<Package> {
    let path = PathBuf::from(package_path(subdir));
    let text = evidence.structured(root, &path)?;
    let data = match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(data)) => data,
        Ok(_) => {
            evidence.skip(&path, "top-level JSON value is not an object");
            return None;
        }
        Err(error) => {
            evidence.skip(&path, format!("invalid JSON ({error})"));
            return None;
        }
    };
    let scripts: Vec<(String, String)> = match data.get("scripts") {
        None => Vec::new(),
        Some(Value::Object(scripts)) => scripts
            .iter()
            .map(|(name, body)| (name.clone(), python_str(body)))
            .collect(),
        Some(_) => return None,
    };
    for (name, body) in &scripts {
        if relevant(name) {
            evidence.items.push(Item {
                name: Some(name.clone()),
                text: Some(body.chars().take(MAX_SCRIPT_TEXT).collect()),
                ..Item::new(package_path(subdir), Source::Package, 0.65)
            });
        }
    }
    Some(Package { subdir, scripts })
}

fn manifests(root: &File, evidence: &mut Evidence) {
    let exists = |file: &str| regular(root, Path::new(file)).is_ok();
    evidence.cargo = exists("Cargo.toml");
    evidence.go = exists("go.mod");
    evidence.nextest = [".config/nextest.toml", "nextest.toml", "Cargo.nextest.toml"]
        .into_iter()
        .any(exists);
    for (present, source, text) in [
        (evidence.cargo, "Cargo.toml", "Rust Cargo project"),
        (evidence.nextest, "nextest config", "cargo-nextest config"),
        (evidence.go, "go.mod", "Go module"),
    ] {
        if present {
            evidence.items.push(Item {
                text: Some(text.to_owned()),
                ..Item::new(source, Source::Manifest, 0.0)
            });
        }
    }
}

fn ci(root: &File, evidence: &mut Evidence) {
    let mut count = 0;
    for path in names(root, Path::new(".github/workflows"), &["yml", "yaml"]) {
        if count == MAX_CI_COMMANDS {
            return;
        }
        let Some(data) = evidence.yaml(root, &path) else {
            continue;
        };
        for job in data["jobs"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(_, job)| job)
        {
            for (index, step) in job["steps"].as_array().into_iter().flatten().enumerate() {
                let Some(run) = step["run"].as_str() else {
                    continue;
                };
                let subdir = step["working-directory"].as_str();
                let name = if truthy(&step["name"]) {
                    python_str(&step["name"])
                } else {
                    format!("step-{}", index + 1)
                };
                for line in run_lines(run) {
                    let text = match subdir {
                        Some(dir) if !line.starts_with("cd ") => format!("cd {dir} && {line}"),
                        _ => line,
                    };
                    if candidates::looks_like_command(&text) {
                        evidence.items.push(Item {
                            command: Some(text),
                            ..Item::new(format!("{}:{name}", path.display()), Source::Ci, 0.82)
                        });
                        count += 1;
                        if count == MAX_CI_COMMANDS {
                            return;
                        }
                    }
                }
            }
        }
    }
}

fn run_lines(run: &str) -> Vec<String> {
    let mut commands = Vec::new();
    let mut continued = String::new();
    for line in run.lines().map(str::trim) {
        continued.push_str(line);
        let trailing_slashes = continued.len() - continued.trim_end_matches('\\').len();
        if trailing_slashes % 2 == 1 {
            continued.pop();
            continued.push(' ');
            continue;
        }
        let command = std::mem::take(&mut continued);
        if !command.is_empty()
            && trailing_slashes == 0
            && !["#", "set ", "export ", "echo "]
                .iter()
                .any(|prefix| command.starts_with(prefix))
        {
            commands.push(command);
        }
    }
    commands
}

fn recipes(root: &File, evidence: &mut Evidence) {
    for file in unique(root, &["Makefile", "makefile", "justfile", "Justfile"]) {
        let Some(text) = read(root, Path::new(file)) else {
            continue;
        };
        let mut target: Option<&str> = None;
        for line in text
            .lines()
            .filter(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
        {
            if line.starts_with([' ', '\t']) {
                if let Some(name) = target.take().filter(|name| relevant(name)) {
                    let command = line.trim().trim_start_matches(['@', '-']).trim();
                    push_recipe(evidence, file, name, command);
                }
            } else {
                target = line
                    .split([':', ' '])
                    .next()
                    .filter(|_| !line.contains('='));
            }
        }
    }
    for file in unique(
        root,
        &[
            "Taskfile.yml",
            "Taskfile.yaml",
            "taskfile.yml",
            "taskfile.yaml",
        ],
    ) {
        let Some(data) = evidence.yaml(root, Path::new(file)) else {
            continue;
        };
        for (name, task) in data["tasks"].as_object().into_iter().flatten() {
            if relevant(name) {
                let command = task
                    .as_str()
                    .or_else(|| {
                        task["cmds"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .find_map(|entry| entry.as_str().or_else(|| entry["cmd"].as_str()))
                    })
                    .or_else(|| task["cmd"].as_str());
                if let Some(command) = command {
                    push_recipe(evidence, file, name, command);
                }
            }
        }
    }
}

fn relevant(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [
        "test", "lint", "type", "tsc", "format", "fmt", "build", "doc", "security", "bandit",
        "vet", "clippy",
    ]
    .iter()
    .any(|part| name.contains(part))
}

fn push_recipe(evidence: &mut Evidence, file: &str, name: &str, command: &str) {
    if candidates::looks_like_command(command) {
        evidence.items.push(Item {
            command: Some(command.to_owned()),
            name: Some(name.to_owned()),
            ..Item::new(file, Source::Recipe, 0.78)
        });
    }
}

fn docs(root: &File, evidence: &mut Evidence) {
    let mut paths: Vec<_> = ["AGENTS.md", "README.md", "CONTRIBUTING.md"]
        .into_iter()
        .map(PathBuf::from)
        .collect();
    paths.extend(names(root, Path::new("docs/guides"), &["md"]));
    paths.extend(names(root, Path::new("docs/architecture"), &["md"]));
    let mut count = 0;
    for path in paths
        .into_iter()
        .filter(|path| regular(root, path).is_ok())
        .take(MAX_DOC_FILES)
    {
        let Some(text) = read(root, &path) else {
            continue;
        };
        for line in text.lines() {
            if let Some(command) = doc_command(line) {
                evidence.items.push(Item {
                    command: Some(command.to_owned()),
                    ..Item::new(path.display().to_string(), Source::Docs, 0.68)
                });
                count += 1;
                if count == MAX_DOC_COMMANDS {
                    return;
                }
            }
        }
    }
}

fn doc_command(line: &str) -> Option<&str> {
    if let Some(inline) = line
        .split('`')
        .skip(1)
        .step_by(2)
        .map(str::trim)
        .find(|part| candidates::looks_like_command(part))
    {
        return Some(inline);
    }
    let line = line.trim().trim_start_matches(['-', '*']).trim();
    let line = match line.split_once('.') {
        Some((number, rest))
            if !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()) =>
        {
            rest
        }
        _ => line,
    };
    line.split('|')
        .map(|part| part.trim().trim_matches('`').trim())
        .find(|part| candidates::looks_like_command(part))
}
