//! Bounded, descriptor-relative reads of checkout evidence.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};

use rustix::fs::{CWD, Dir, Mode, OFlags, openat};
use serde_json::Value;

use super::candidates;

// Python's existing evidence byte and command budgets.
pub(crate) const MAX_FILE_BYTES: u64 = 64 * 1024;
const MAX_CI_COMMANDS: usize = 120;
const MAX_DOC_COMMANDS: usize = 80;
const MAX_DOC_FILES: usize = 40;
pub(super) const FRONTEND_SUBDIRS: &[&str] = &[
    "web",
    "frontend",
    "client",
    "app",
    "ui",
    "packages/web",
    "packages/frontend",
];

pub(super) struct Evidence {
    pub(super) python: Option<Python>,
    pub(super) cargo: bool,
    pub(super) nextest: bool,
    pub(super) go: bool,
    pub(super) packages: Vec<Package>,
    pub(super) commands: Vec<Command>,
}

pub(super) struct Python {
    pub(super) src: bool,
    pub(super) tests: bool,
    pub(super) build_system: bool,
    pub(super) mypy_strict: bool,
    pub(super) manager: Option<&'static str>,
    pub(super) project_name: Option<String>,
}

pub(super) struct Package {
    pub(super) subdir: &'static str,
    pub(super) scripts: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Source {
    Docs,
    Manifest,
    Package,
    Recipe,
    Ci,
    Existing,
}

pub(super) struct Command {
    pub(super) source: Source,
    pub(super) text: String,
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

fn open_in(root: &File, path: &Path, flags: OFlags) -> io::Result<File> {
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

fn regular(root: &File, path: &Path) -> io::Result<File> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let file = open_in(root, path, flags)?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(file)
}

pub(super) fn marker(root: &File) -> io::Result<serde_json::Map<String, Value>> {
    let file = regular(root, Path::new(".gobby/project.json"))?;
    if file.metadata()?.nlink() != 1 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

fn read(root: &File, path: &Path, structured: bool) -> Option<String> {
    let mut bytes = Vec::new();
    regular(root, path)
        .ok()?
        .take(MAX_FILE_BYTES + u64::from(structured))
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return None;
    }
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

pub(super) fn collect(root: &File) -> Evidence {
    let exists = |file: &str| regular(root, Path::new(file)).is_ok();
    let mut commands = ci(root);
    commands.extend(recipes(root));
    commands.extend(docs(root));
    Evidence {
        python: python(root),
        cargo: exists("Cargo.toml"),
        nextest: [".config/nextest.toml", "nextest.toml", "Cargo.nextest.toml"]
            .into_iter()
            .any(exists),
        go: exists("go.mod"),
        packages: std::iter::once(".")
            .chain(FRONTEND_SUBDIRS.iter().copied())
            .filter_map(|subdir| package(root, subdir))
            .collect(),
        commands,
    }
}

fn python(root: &File) -> Option<Python> {
    let data: toml::Table = read(root, Path::new("pyproject.toml"), true)?
        .parse()
        .ok()?;
    let tool = data.get("tool").and_then(toml::Value::as_table);
    let project_name = data
        .get("project")
        .and_then(|v| v.get("name"))
        .and_then(toml::Value::as_str)
        .or_else(|| tool?.get("poetry")?.get("name")?.as_str());
    let has_dir = |name| open_in(root, Path::new(name), directory_flags()).is_ok();
    Some(Python {
        src: has_dir("src"),
        tests: has_dir("tests")
            || tool
                .and_then(|tool| tool.get("pytest"))
                .is_some_and(toml::Value::is_table),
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
    })
}

fn package(root: &File, subdir: &'static str) -> Option<Package> {
    let file = if subdir == "." {
        PathBuf::from("package.json")
    } else {
        Path::new(subdir).join("package.json")
    };
    let data: Value = serde_json::from_str(&read(root, &file, true)?).ok()?;
    let scripts = data.get("scripts")?.as_object()?.keys().cloned().collect();
    Some(Package { subdir, scripts })
}

fn ci(root: &File) -> Vec<Command> {
    let mut commands = Vec::new();
    for path in names(root, Path::new(".github/workflows"), &["yml", "yaml"]) {
        let Some(data) =
            read(root, &path, true).and_then(|text| serde_yaml::from_str::<Value>(&text).ok())
        else {
            continue;
        };
        for job in data["jobs"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(_, job)| job)
        {
            for step in job["steps"].as_array().into_iter().flatten() {
                let Some(run) = step["run"].as_str() else {
                    continue;
                };
                let subdir = step["working-directory"].as_str();
                for line in run_lines(run) {
                    let text = match subdir {
                        Some(dir) if !line.starts_with("cd ") => format!("cd {dir} && {line}"),
                        _ => line,
                    };
                    if candidates::looks_like_command(&text) {
                        commands.push(Command {
                            source: Source::Ci,
                            text,
                        });
                        if commands.len() == MAX_CI_COMMANDS {
                            return commands;
                        }
                    }
                }
            }
        }
    }
    commands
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

fn recipes(root: &File) -> Vec<Command> {
    let mut commands = Vec::new();
    for file in ["Makefile", "makefile", "justfile", "Justfile"] {
        let Some(text) = read(root, Path::new(file), false) else {
            continue;
        };
        let mut target = None;
        for line in text
            .lines()
            .filter(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
        {
            if line.starts_with([' ', '\t']) {
                if target.take().is_some_and(relevant) {
                    let command = line.trim().trim_start_matches(['@', '-']).trim();
                    push_recipe(&mut commands, command);
                }
            } else {
                target = line
                    .split([':', ' '])
                    .next()
                    .filter(|_| !line.contains('='));
            }
        }
    }
    for file in [
        "Taskfile.yml",
        "Taskfile.yaml",
        "taskfile.yml",
        "taskfile.yaml",
    ] {
        let Some(data) = read(root, Path::new(file), true)
            .and_then(|text| serde_yaml::from_str::<Value>(&text).ok())
        else {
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
                    push_recipe(&mut commands, command);
                }
            }
        }
    }
    commands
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

fn push_recipe(commands: &mut Vec<Command>, command: &str) {
    if candidates::looks_like_command(command) {
        commands.push(Command {
            source: Source::Recipe,
            text: command.to_owned(),
        });
    }
}

fn docs(root: &File) -> Vec<Command> {
    let mut paths: Vec<_> = ["AGENTS.md", "README.md", "CONTRIBUTING.md"]
        .into_iter()
        .map(PathBuf::from)
        .collect();
    paths.extend(names(root, Path::new("docs/guides"), &["md"]));
    paths.extend(names(root, Path::new("docs/architecture"), &["md"]));
    let mut commands = Vec::new();
    for path in paths
        .into_iter()
        .filter(|path| regular(root, path).is_ok())
        .take(MAX_DOC_FILES)
    {
        let Some(text) = read(root, &path, false) else {
            continue;
        };
        for line in text.lines() {
            if let Some(command) = doc_command(line) {
                commands.push(Command {
                    source: Source::Docs,
                    text: command.to_owned(),
                });
                if commands.len() == MAX_DOC_COMMANDS {
                    return commands;
                }
            }
        }
    }
    commands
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
