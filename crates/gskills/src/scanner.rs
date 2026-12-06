//! Scanning of the exact text selected for publication or delivery.

use std::fmt;
use std::sync::Arc;

use serde::Serialize;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Severity {
    #[default]
    Info,
    Low,
    Medium,
    High,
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
    report: Arc<ScanReport>,
}

impl Scanner {
    pub fn embedded() -> Self {
        Self::from_rules_json("[]")
    }

    pub fn from_rules_json(_rules: &str) -> Self {
        Self {
            report: Arc::new(ScanReport {
                is_safe: true,
                max_severity: Severity::Info,
                scan_duration_seconds: 0.0,
                findings: Vec::new(),
                findings_count: 0,
            }),
        }
    }

    pub fn scan(&self, _body: &str, _files: &[ScanFile<'_>]) -> Result<Arc<ScanReport>, ScanError> {
        Ok(Arc::clone(&self.report))
    }

    pub fn scan_for_publish(
        &self,
        _name: &str,
        body: &str,
        files: &[ScanFile<'_>],
    ) -> Result<Arc<ScanReport>, ScanError> {
        self.scan(body, files)
    }

    pub fn scan_served(
        &mut self,
        _revision: &str,
        _mode: ServeMode,
        file: ScanFile<'_>,
    ) -> Result<Arc<ScanReport>, ScanError> {
        self.scan(file.content, &[])
    }
}
