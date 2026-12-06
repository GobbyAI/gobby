//! Scanning of the exact text selected for publication or delivery.

mod markdown;
mod python;
mod regex;

use std::borrow::Cow;
use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::path::{Component, Path};
use std::sync::Arc;
use std::time::Instant;

use fancy_regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::parser::MAX_SKILL_MD_BYTES;

const ROOT_SKILL: &str = "SKILL.md";
const MAX_SKILL_TOTAL_BYTES: usize = 10 * 1024 * 1024;
const SERVE_CACHE_CAPACITY: usize = 256;
const DEFAULT_RULES: &str = include_str!("../assets/clawcare-default.json");

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Severity {
    #[default]
    #[serde(alias = "info")]
    Info,
    #[serde(alias = "low")]
    Low,
    #[serde(alias = "medium")]
    Medium,
    #[serde(alias = "high")]
    High,
    #[serde(alias = "critical")]
    Critical,
}

impl fmt::Display for Severity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Info => "INFO",
            Self::Low => "LOW",
            Self::Medium => "MEDIUM",
            Self::High => "HIGH",
            Self::Critical => "CRITICAL",
        })
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Finding {
    pub severity: Severity,
    pub title: String,
    pub description: String,
    pub category: String,
    pub remediation: String,
    pub location: String,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct ScanReport {
    pub is_safe: bool,
    pub max_severity: Severity,
    pub scan_duration_seconds: f64,
    pub findings: Vec<Finding>,
    pub findings_count: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ScanError {
    Unavailable,
    Unsafe { name: String, severity: Severity },
    Unexpected,
}

impl ScanError {
    pub fn status(&self) -> u16 {
        match self {
            Self::Unavailable => 503,
            Self::Unsafe { .. } => 422,
            Self::Unexpected => 500,
        }
    }
}

impl fmt::Display for ScanError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => formatter.write_str("Security scanner unavailable"),
            Self::Unsafe { name, severity } => write!(
                formatter,
                "Skill '{name}' failed security scan (max severity: {severity})"
            ),
            Self::Unexpected => formatter.write_str("Internal server error"),
        }
    }
}

impl std::error::Error for ScanError {}

pub struct ScanFile<'a> {
    pub path: &'a str,
    pub content: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ServeMode {
    Entry,
    Companion,
}

pub struct Scanner {
    rules: Result<Vec<Rule>, ScanError>,
    cache: VecDeque<(ServeKey, Arc<ScanReport>)>,
}

#[derive(PartialEq, Eq)]
struct ServeKey {
    revision: String,
    mode: ServeMode,
    path: String,
    digest: [u8; 32],
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Context {
    #[default]
    Any,
    Code,
    Prose,
}

#[derive(Deserialize)]
struct RuleSpec {
    id: String,
    severity: Severity,
    pattern: String,
    #[serde(default)]
    flags: String,
    #[serde(default)]
    explanation: String,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    remediation: String,
    #[serde(default)]
    scan_context: Context,
}

struct Rule {
    spec: RuleSpec,
    pattern: Regex,
}

type LocatedFinding<'a> = (&'a str, usize, Finding);

impl Scanner {
    pub fn embedded() -> Self {
        Self::from_rules_json(DEFAULT_RULES)
    }

    pub fn from_rules_json(rules: &str) -> Self {
        Self {
            rules: load_rules(rules),
            cache: VecDeque::new(),
        }
    }

    pub fn scan(&self, body: &str, files: &[ScanFile<'_>]) -> Result<Arc<ScanReport>, ScanError> {
        let rules = self.rules.as_ref().map_err(|_| ScanError::Unavailable)?;
        let start = Instant::now();
        let mut size = body.len();
        if size > MAX_SKILL_MD_BYTES {
            return Err(ScanError::Unavailable);
        }
        let mut paths = HashSet::from([ROOT_SKILL]);
        for file in files {
            size = size.saturating_add(file.content.len());
            if size > MAX_SKILL_TOTAL_BYTES
                || !valid_relative_path(file.path)
                || !paths.insert(file.path)
            {
                return Err(ScanError::Unavailable);
            }
        }

        let mut findings = Vec::new();
        scan_file(rules, ROOT_SKILL, body, &mut findings)?;
        for file in files {
            scan_file(rules, file.path, file.content, &mut findings)?;
        }
        Ok(finish_report(start, findings))
    }

    pub fn scan_for_publish(
        &self,
        name: &str,
        body: &str,
        files: &[ScanFile<'_>],
    ) -> Result<Arc<ScanReport>, ScanError> {
        let report = self.scan(body, files)?;
        if !report.is_safe {
            return Err(ScanError::Unsafe {
                name: name.to_owned(),
                severity: report.max_severity,
            });
        }
        Ok(report)
    }

    pub fn scan_served(
        &mut self,
        revision: &str,
        mode: ServeMode,
        file: ScanFile<'_>,
    ) -> Result<Arc<ScanReport>, ScanError> {
        let start = Instant::now();
        let cap = if file.path == ROOT_SKILL {
            MAX_SKILL_MD_BYTES
        } else {
            MAX_SKILL_TOTAL_BYTES
        };
        if file.content.len() > cap || !valid_relative_path(file.path) {
            return Err(ScanError::Unavailable);
        }
        let key = ServeKey {
            revision: revision.to_owned(),
            mode,
            path: file.path.to_owned(),
            digest: Sha256::digest(file.content).into(),
        };
        if let Some(index) = self.cache.iter().position(|(cached, _)| *cached == key)
            && let Some(entry) = self.cache.remove(index)
        {
            let report = Arc::clone(&entry.1);
            self.cache.push_back(entry);
            return Ok(report);
        }

        let rules = self.rules.as_ref().map_err(|_| ScanError::Unavailable)?;
        let mut findings = Vec::new();
        scan_file(rules, file.path, file.content, &mut findings)?;
        let report = finish_report(start, findings);
        if self.cache.len() == SERVE_CACHE_CAPACITY {
            self.cache.pop_front();
        }
        self.cache.push_back((key, Arc::clone(&report)));
        Ok(report)
    }
}

fn load_rules(input: &str) -> Result<Vec<Rule>, ScanError> {
    let specs: Vec<RuleSpec> = serde_json::from_str(input).map_err(|_| ScanError::Unavailable)?;
    if specs.is_empty() {
        return Err(ScanError::Unavailable);
    }
    let mut ids = HashSet::new();
    for spec in &specs {
        if spec.id.is_empty() || !ids.insert(spec.id.as_str()) {
            return Err(ScanError::Unavailable);
        }
    }
    specs
        .into_iter()
        .map(|spec| {
            let pattern = regex::compile(&spec.pattern, &spec.flags)?;
            Ok(Rule { spec, pattern })
        })
        .collect()
}

fn valid_relative_path(path: &str) -> bool {
    !path.is_empty()
        && !path.contains(['\\', '\0'])
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
        && Path::new(path)
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn scan_file<'a>(
    rules: &[Rule],
    path: &'a str,
    content: &str,
    findings: &mut Vec<LocatedFinding<'a>>,
) -> Result<(), ScanError> {
    // Python reads files in universal-newline mode.
    let text = if content.contains('\r') {
        Cow::Owned(content.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(content)
    };
    let extension = Path::new(path).extension().and_then(|value| value.to_str());
    if extension.is_some_and(|suffix| suffix.eq_ignore_ascii_case("md")) {
        return markdown::scan(rules, path, &text, findings);
    }

    let mut suppressed = HashSet::new();
    if extension.is_some_and(|suffix| suffix.eq_ignore_ascii_case("py")) {
        python::scan(path, &text, findings, &mut suppressed)?;
    }
    let rules = rules
        .iter()
        .filter(|rule| !suppressed.contains(rule.spec.id.as_str()));
    scan_text(rules, path, &text, 1, findings)
}

fn scan_text<'a, 'r>(
    rules: impl IntoIterator<Item = &'r Rule>,
    path: &'a str,
    text: &str,
    start_line: usize,
    findings: &mut Vec<LocatedFinding<'a>>,
) -> Result<(), ScanError> {
    let newlines: Vec<_> = text.match_indices('\n').map(|(offset, _)| offset).collect();
    for rule in rules {
        for hit in rule.pattern.find_iter(text) {
            let hit = hit.map_err(|_| ScanError::Unavailable)?;
            let line = start_line + newlines.partition_point(|&offset| offset < hit.start());
            findings.push((
                path,
                line,
                Finding {
                    severity: rule.spec.severity,
                    title: rule.spec.id.clone(),
                    description: rule.spec.explanation.clone(),
                    category: rule
                        .spec
                        .category
                        .as_deref()
                        .unwrap_or("security")
                        .to_owned(),
                    remediation: rule.spec.remediation.clone(),
                    location: format!("{path}:{line}"),
                },
            ));
        }
    }
    Ok(())
}

fn finish_report(start: Instant, mut findings: Vec<LocatedFinding<'_>>) -> Arc<ScanReport> {
    findings.sort_by(
        |(left_path, left_line, left), (right_path, right_line, right)| {
            right
                .severity
                .cmp(&left.severity)
                .then_with(|| left_path.cmp(right_path))
                .then_with(|| left_line.cmp(right_line))
        },
    );
    let max_severity = findings
        .first()
        .map_or(Severity::Info, |(_, _, finding)| finding.severity);
    Arc::new(ScanReport {
        is_safe: max_severity < Severity::High,
        max_severity,
        scan_duration_seconds: (start.elapsed().as_secs_f64() * 1000.0).round() / 1000.0,
        findings_count: findings.len(),
        findings: findings
            .into_iter()
            .map(|(_, _, finding)| finding)
            .collect(),
    })
}
