use std::path::{Path, PathBuf};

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
    _home: &Path,
    _selection: RtkSelection,
    _backend: &mut impl RtkBackend,
) -> anyhow::Result<RtkStatus> {
    Ok(RtkStatus::default())
}

pub(crate) fn uninstall_rtk(
    _home: &Path,
    _backend: &mut impl RtkBackend,
) -> anyhow::Result<RtkRemoval> {
    Ok(RtkRemoval::default())
}
