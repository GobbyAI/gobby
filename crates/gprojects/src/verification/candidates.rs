//! Rank evidenced commands and validate optional synthesis as data.

use std::collections::BTreeMap;
use std::path::{Component, Path};

use gobby_runtime::classifier::shlex::split as split_keeping_comments;
use serde_json::{Map, Value, json};

use super::evidence::{Evidence, FRONTEND_SUBDIRS, MARKER, Package, Python, Source, package_path};
use super::{RefreshError, Synthesis, synthesis};

pub(super) const SLOTS: &[&str] = &[
    "unit_tests",
    "type_check",
    "lint",
    "format",
    "integration",
    "security",
    "code_review",
    "build",
    "doc_tests",
];
const RANK_TOLERANCE: f64 = 0.001;

/// A command supported by deterministic checkout evidence: Python's `CommandCandidate`.
#[derive(Debug)]
pub struct VerificationCandidate {
    pub name: String,
    pub slot: String,
    pub command: String,
    pub confidence: f64,
    /// The evidence that supports the command, such as `Cargo.toml` or a workflow step.
    pub source: String,
    kind: Source,
    pub rationale: String,
    pub custom: bool,
}

impl VerificationCandidate {
    /// The kind of evidence behind the command, such as `manifest` or `ci`.
    pub fn source_kind(&self) -> &'static str {
        self.kind.as_str()
    }

    /// `CommandCandidate.to_prompt_dict`, with the confidence rounded to three places.
    pub fn to_prompt(&self) -> Value {
        json!({
            "name": self.name,
            "slot": self.slot,
            "command": self.command,
            "confidence": (self.confidence * 1000.0).round() / 1000.0,
            "source": self.source,
            "source_kind": self.source_kind(),
            "rationale": self.rationale,
            "custom": self.custom,
        })
    }
}

use VerificationCandidate as Candidate;

/// The selected verification section and the synthesis entries refused on the way.
pub(super) struct Selection {
    pub(super) verification: Value,
    pub(super) rejected: Vec<Value>,
}

pub(super) fn generate(evidence: &Evidence) -> Vec<Candidate> {
    let mut candidates = Vec::new();
    for (name, value) in &evidence.existing {
        if name == "custom" {
            for (custom, command) in value.as_object().into_iter().flatten() {
                if let Some(command) = command.as_str() {
                    add_existing(&mut candidates, custom, command, true);
                }
            }
        } else if let Some(command) = value.as_str().filter(|_| SLOTS.contains(&name.as_str())) {
            add_existing(&mut candidates, name, command, false);
        }
    }

    let mut primary = evidence.python.is_some();
    if let Some(python) = &evidence.python {
        add_python(&mut candidates, python);
    }
    if evidence.cargo {
        for (name, custom_name, command) in [
            ("build", "cargo_build", "cargo build"),
            ("unit_tests", "cargo_test", "cargo test"),
            ("doc_tests", "cargo_doc_tests", "cargo test --doc"),
            ("format", "cargo_fmt", "cargo fmt --check"),
            ("lint", "clippy", "cargo clippy"),
        ] {
            manifest(
                &mut candidates,
                name,
                primary.then_some(custom_name),
                command,
                0.56,
                "Cargo.toml",
            );
        }
        if evidence.nextest {
            manifest(
                &mut candidates,
                "unit_tests",
                primary.then_some("cargo_test"),
                "cargo nextest run",
                0.74,
                "nextest config",
            );
        }
        primary = true;
    }
    if evidence.go {
        for (name, custom_name, command, confidence) in [
            ("unit_tests", "go_test", "go test ./...", 0.58),
            ("lint", "go_vet", "go vet ./...", 0.58),
            ("build", "go_build", "go build ./...", 0.55),
        ] {
            manifest(
                &mut candidates,
                name,
                primary.then_some(custom_name),
                command,
                confidence,
                "go.mod",
            );
        }
        primary = true;
    }
    for package in &evidence.packages {
        primary |= add_package(&mut candidates, package, primary);
    }

    for item in &evidence.items {
        let Some(command) = item
            .command
            .as_deref()
            .filter(|_| matches!(item.kind, Source::Ci | Source::Recipe | Source::Docs))
        else {
            continue;
        };
        let Some(slot) = classify(command) else {
            continue;
        };
        let custom = frontend(command);
        let name = if custom {
            package_name("web", slot)
        } else {
            slot.to_owned()
        };
        add(
            &mut candidates,
            Candidate {
                name,
                slot: slot.to_owned(),
                command: command.to_owned(),
                confidence: item.confidence,
                source: item.source.clone(),
                kind: item.kind,
                rationale: format!("Detected {slot} command in {} evidence", item.kind.as_str()),
                custom,
            },
        );
    }

    candidates
}

pub(super) fn select(
    candidates: &[Candidate],
    synthesis: Synthesis<'_>,
) -> Result<Selection, RefreshError> {
    let mut selected: BTreeMap<&str, &Candidate> = BTreeMap::new();
    for candidate in candidates {
        let current = selected.get(candidate.name.as_str());
        if current.is_none_or(|current| {
            candidate.confidence > current.confidence + RANK_TOLERANCE
                || ((candidate.confidence - current.confidence).abs() <= RANK_TOLERANCE
                    && candidate.kind > current.kind)
        }) {
            selected.insert(&candidate.name, candidate);
        }
    }
    let (response, threshold, required) = match synthesis {
        Synthesis::Off | Synthesis::Auto { response: None, .. } => {
            return Ok(Selection {
                verification: verification(selected),
                rejected: Vec::new(),
            });
        }
        Synthesis::Auto {
            response: Some(response),
            confidence_threshold,
        } => (response, confidence_threshold, false),
        Synthesis::Required {
            response,
            confidence_threshold,
        } => (response, confidence_threshold, true),
    };
    let review = synthesis::review(candidates, response, threshold);
    if required && review.accepted.is_empty() {
        return Err(RefreshError::NoAcceptedSynthesis);
    }
    for candidate in review.accepted {
        selected.insert(&candidate.name, candidate);
    }
    Ok(Selection {
        verification: verification(selected),
        rejected: review.rejected,
    })
}

fn verification(selected: BTreeMap<&str, &Candidate>) -> Value {
    let mut verification = Map::new();
    for slot in SLOTS {
        if let Some(candidate) = selected.get(slot).filter(|candidate| !candidate.custom) {
            verification.insert((*slot).to_owned(), Value::String(candidate.command.clone()));
        }
    }
    let custom: Map<_, _> = selected
        .into_iter()
        .filter(|(name, candidate)| candidate.custom || !SLOTS.contains(name))
        .map(|(name, candidate)| (name.to_owned(), Value::String(candidate.command.clone())))
        .collect();
    if !custom.is_empty() {
        verification.insert("custom".to_owned(), Value::Object(custom));
    }
    Value::Object(verification)
}

/// Python's `existing_command_confidence`.
pub(super) fn existing_confidence(command: &str, custom: bool) -> f64 {
    let normalized = command.split_whitespace().collect::<Vec<_>>().join(" ");
    if [
        "cargo test",
        "cargo clippy",
        "go test ./...",
        "go vet ./...",
        "npm test",
        "pytest",
        "uv run pytest",
    ]
    .contains(&normalized.as_str())
    {
        0.62
    } else if ["--workspace", "--strict", "nextest", " --", "cd "]
        .iter()
        .any(|part| normalized.contains(part))
    {
        if custom { 0.90 } else { 0.88 }
    } else if normalized.split_whitespace().count() >= 4 {
        if custom { 0.86 } else { 0.84 }
    } else if custom {
        0.84
    } else {
        0.82
    }
}

fn add_existing(candidates: &mut Vec<Candidate>, name: &str, command: &str, custom: bool) {
    let (slot, rationale) = if custom {
        (
            classify(command).unwrap_or("custom"),
            "Existing custom verification command",
        )
    } else {
        (name, "Existing project verification command")
    };
    add(
        candidates,
        Candidate {
            name: name.to_owned(),
            slot: slot.to_owned(),
            command: command.to_owned(),
            confidence: existing_confidence(command, custom),
            source: MARKER.to_owned(),
            kind: Source::Existing,
            rationale: rationale.to_owned(),
            custom,
        },
    );
}

fn add_python(candidates: &mut Vec<Candidate>, python: &Python) {
    let target = if python.src { "src/" } else { "." };
    let runner = python
        .manager
        .map(|manager| format!("{manager} run "))
        .unwrap_or_default();
    let pyproject = "pyproject.toml";
    if python.tests || python.pytest_config {
        let protection = if python
            .project_name
            .as_deref()
            .is_some_and(|name| name.trim().eq_ignore_ascii_case("gobby"))
        {
            "GOBBY_TEST_PROTECT=1 "
        } else {
            ""
        };
        manifest(
            candidates,
            "unit_tests",
            None,
            format!("{protection}{runner}pytest tests/ -v"),
            0.58,
            pyproject,
        );
    }
    let strict = if python.mypy_strict {
        " --no-incremental --strict"
    } else {
        ""
    };
    manifest(
        candidates,
        "type_check",
        None,
        format!("{runner}mypy {target}{strict}"),
        0.68,
        pyproject,
    );
    manifest(
        candidates,
        "lint",
        None,
        format!("{runner}ruff check {target}"),
        0.64,
        pyproject,
    );
    manifest(
        candidates,
        "format",
        None,
        format!("{runner}ruff format --check {target}"),
        0.64,
        pyproject,
    );
    if python.build_system {
        let command = python
            .manager
            .map(|manager| format!("{manager} build"))
            .unwrap_or_else(|| "python -m build".to_owned());
        manifest(candidates, "build", None, command, 0.56, pyproject);
    }
}

fn manifest(
    candidates: &mut Vec<Candidate>,
    slot: &str,
    custom_name: Option<&str>,
    command: impl Into<String>,
    confidence: f64,
    source: &str,
) {
    add(
        candidates,
        Candidate {
            name: custom_name.unwrap_or(slot).to_owned(),
            slot: slot.to_owned(),
            command: command.into(),
            confidence,
            source: source.to_owned(),
            kind: Source::Manifest,
            rationale: format!("Detected {slot} command from manifest evidence"),
            custom: custom_name.is_some(),
        },
    );
}

/// Keeps the candidate only when it is a safe validation command for its slot.
fn add(candidates: &mut Vec<Candidate>, candidate: Candidate) {
    if safe(&candidate.command, Some(&candidate.slot)) {
        candidates.push(candidate);
    }
}

fn add_package(candidates: &mut Vec<Candidate>, package: &Package, custom: bool) -> bool {
    const PRIORITY: &[&str] = &[
        "test",
        "lint",
        "type-check",
        "typecheck",
        "types",
        "tsc",
        "format:check",
        "fmt:check",
        "build",
        "doc-test",
        "doc-tests",
        "security",
    ];
    let mut scripts: Vec<&str> = package
        .scripts
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();
    scripts.sort_by_key(|script| {
        PRIORITY
            .iter()
            .position(|name| name == script)
            .unwrap_or(PRIORITY.len())
    });
    let mut found = false;
    for script in scripts {
        let Some(slot) = script_slot(script) else {
            continue;
        };
        found = true;
        let command = if script == "test" {
            "npm test".to_owned()
        } else {
            let Ok(quoted) = shlex::try_quote(script) else {
                continue;
            };
            format!("npm run {quoted}")
        };
        let command = if package.subdir == "." {
            command
        } else {
            format!("cd {} && {command}", package.subdir)
        };
        let name = if custom {
            package_name(package.subdir, slot)
        } else {
            slot.to_owned()
        };
        add(
            candidates,
            Candidate {
                name,
                slot: slot.to_owned(),
                command,
                confidence: 0.66,
                source: package_path(package.subdir),
                kind: Source::Package,
                rationale: format!("Detected {slot} command from package_script evidence"),
                custom,
            },
        );
    }
    found
}

fn script_slot(script: &str) -> Option<&'static str> {
    match script.to_ascii_lowercase().replace('_', "-").as_str() {
        "test" | "tests" | "unit-test" | "unit-tests" | "vitest" => Some("unit_tests"),
        "lint" | "eslint" | "clippy" | "vet" => Some("lint"),
        "type-check" | "typecheck" | "types" | "tsc" => Some("type_check"),
        "format:check" | "fmt:check" | "check-format" => Some("format"),
        "build" | "compile" => Some("build"),
        "doc-test" | "doc-tests" | "doctest" | "doctests" => Some("doc_tests"),
        "security" | "bandit" => Some("security"),
        script if script.starts_with("lint:") => Some("lint"),
        script if script.starts_with("build:") => Some("build"),
        _ => None,
    }
}

fn package_name(subdir: &str, slot: &str) -> String {
    let prefix = if subdir == "." { "node" } else { "frontend" };
    match (prefix, slot) {
        ("frontend", "type_check") => "ts_check".to_owned(),
        (_, "unit_tests") => format!("{prefix}_tests"),
        _ => format!("{prefix}_{slot}"),
    }
}

fn frontend(command: &str) -> bool {
    let words: Vec<_> = command.split_whitespace().collect();
    matches!(words.as_slice(), ["cd", dir, "&&", ..] if FRONTEND_SUBDIRS.contains(dir))
        || words.iter().any(|word| matches!(*word, "npm" | "npx"))
}

fn classify(command: &str) -> Option<&'static str> {
    let lower = command.to_ascii_lowercase();
    let contains = |values: &[&str]| values.iter().any(|value| lower.contains(value));
    if contains(&["test --doc"]) {
        Some("doc_tests")
    } else if contains(&["bandit", "safety", "semgrep"]) {
        Some("security")
    } else if contains(&["clippy", "ruff check", "eslint", "go vet"]) {
        Some("lint")
    } else if contains(&["mypy", "tsc", "type-check", "typecheck"]) {
        Some("type_check")
    } else if lower.contains("--check") && contains(&["ruff format", "cargo fmt", "prettier"]) {
        Some("format")
    } else if contains(&[
        "pytest",
        "cargo test",
        "nextest",
        "go test",
        "npm test",
        "vitest",
    ]) {
        Some("unit_tests")
    } else {
        let command = lower
            .split_once("&& ")
            .map_or(lower.as_str(), |(_, command)| command);
        [
            "uv build",
            "poetry build",
            "pdm build",
            "python -m build",
            "python3 -m build",
            "go build",
            "cargo build",
            "npm run build",
            "pnpm build",
            "yarn build",
            "make build",
            "just build",
            "task build",
        ]
        .iter()
        .any(|prefix| command.starts_with(prefix))
        .then_some("build")
    }
}

pub(super) fn looks_like_command(command: &str) -> bool {
    invocation(command).is_some()
}

fn invocation(command: &str) -> Option<Vec<String>> {
    if command.contains(['`', '$', '\n', '\r', '\0']) {
        return None;
    }
    let (command, subdir) = match command
        .strip_prefix("cd ")
        .and_then(|command| command.split_once(" && "))
    {
        Some((directory, rest)) => (rest, Some(directory)),
        None => (command, None),
    };
    if let Some(directory) = subdir {
        let parts = split_keeping_comments(directory).ok()?;
        let [directory] = parts.as_slice() else {
            return None;
        };
        if directory.is_empty()
            || directory.starts_with(['/', '~', '-'])
            || directory.contains(['\\', ';', '&', '|', '<', '>'])
            || Path::new(directory)
                .components()
                .any(|part| matches!(part, Component::ParentDir))
        {
            return None;
        }
    }
    if command.contains([';', '&', '|', '<', '>']) {
        return None;
    }
    let mut tokens = split_keeping_comments(command).ok()?.into_iter().peekable();
    while tokens
        .peek()
        .is_some_and(|token| environment_assignment(token))
    {
        tokens.next();
    }
    let executable = tokens.peek()?.to_ascii_lowercase();
    let supported = [
        "bandit", "bun", "cargo", "deno", "eslint", "go", "hatch", "just", "make", "mypy", "nox",
        "npm", "npx", "pdm", "pipenv", "pnpm", "poetry", "prettier", "pytest", "python", "python3",
        "ruff", "safety", "semgrep", "task", "tox", "tsc", "uv", "vitest", "yarn",
    ];
    supported
        .contains(&executable.as_str())
        .then(|| tokens.collect())
}

fn environment_assignment(token: &str) -> bool {
    token.split_once('=').is_some_and(|(name, _)| {
        let mut bytes = name.bytes();
        bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
            && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    })
}

/// Whether the shell would pass `--check`. The `shlex` crate drops comments as the shell
/// does, so a commented flag never makes a formatter safe.
fn has_check_flag(command: &str) -> bool {
    shlex::split(command).is_some_and(|words| {
        words
            .iter()
            .any(|word| word.eq_ignore_ascii_case("--check"))
    })
}

pub(super) fn safe(command: &str, slot: Option<&str>) -> bool {
    let Some(tokens) = invocation(command) else {
        return false;
    };
    let lower = command.to_ascii_lowercase();
    let lower_tokens: Vec<_> = tokens
        .iter()
        .map(|token| token.to_ascii_lowercase())
        .collect();
    let mutating = lower_tokens.iter().any(|token| {
        token.strip_prefix("--").is_some_and(|option| {
            option.split('=').next().is_some_and(|name| {
                name.split('-')
                    .any(|part| part.starts_with("fix") || part.starts_with("write"))
            })
        })
    });
    let format_requires_check = lower.contains("ruff format")
        || lower.contains("cargo fmt")
        || (slot == Some("format") && lower.contains("prettier"));
    !mutating
        && !lower_tokens
            .windows(3)
            .any(|tokens| tokens == ["npm", "run", "format"])
        && !lower_tokens
            .windows(2)
            .any(|tokens| tokens == ["yarn", "format"])
        && (!format_requires_check || has_check_flag(command))
}
