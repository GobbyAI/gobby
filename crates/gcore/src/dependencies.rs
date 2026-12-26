//! The external programs that Gobby needs, and the versions it accepts.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Instant;

pub struct DependencyOptions {
    pub gobby_home: PathBuf,
    pub search_path: OsString,
    pub managed_services: bool,
    pub include_srt: bool,
    pub include_ocr: bool,
    pub deadline: Option<Instant>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DependencyState {
    Healthy,
    Missing,
    Outdated,
    #[default]
    Invalid,
    TimedOut,
}

#[derive(Default)]
pub struct DependencyStatus {
    pub state: DependencyState,
    pub installed_version: Option<String>,
    pub error: Option<String>,
}

#[derive(Default)]
pub struct DependencyServices {
    pub docker: DependencyStatus,
    pub docker_compose: DependencyStatus,
    pub docker_running: bool,
}

#[derive(Default)]
pub struct DependencyReport {
    pub required: BTreeMap<&'static str, DependencyStatus>,
    pub services: DependencyServices,
    pub timed_out: Vec<&'static str>,
}

pub fn collect_dependency_report(_options: &DependencyOptions) -> DependencyReport {
    DependencyReport::default()
}

pub fn required_dependency_errors(_report: &DependencyReport) -> Vec<String> {
    Vec::new()
}
