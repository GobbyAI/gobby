//! agy is unavailable until its provider host is installed.
pub(super) struct Host;
impl super::ProviderHost for Host {}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
impl Host {
    fn for_test(
        _executable: std::path::PathBuf,
        _environment: gobby_core::acp::ChildEnvironment,
        _sandbox: Option<gobby_core::acp::SandboxPrepare>,
    ) -> Self {
        Self
    }
}

#[cfg(test)]
fn prompt_idle_timeout(
    _explicit: Option<f64>,
    _environment: &gobby_core::acp::ChildEnvironment,
) -> std::time::Duration {
    std::time::Duration::from_secs(120)
}

#[cfg(test)]
fn hook_environment_hash<'a>(
    _entries: impl IntoIterator<Item = (&'a std::ffi::OsStr, &'a std::ffi::OsStr)>,
) -> [u8; 32] {
    [0; 32]
}

#[cfg(test)]
mod tests;
