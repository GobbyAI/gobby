//! The hub's process facts for the path helpers (`PathHost`): `Path.home()`,
//! `get_gobby_home()`, `claude_config_home()` and `tempfile.gettempdir()`. Dormant: only the
//! policy test calls it until the joint switch binds the pass.

use std::path::PathBuf;

use gobby_workflows::condition::helpers::paths::PathHost;
use gobby_workflows::condition::helpers::read_path_patterns::HostEnvironment;

/// The hub inputs `PathHost` derives from.
pub struct HubPathFacts {
    /// `Path.home()`.
    pub home: PathBuf,
    /// `get_gobby_home()`.
    pub gobby_home: PathBuf,
    /// `claude_config_home()`.
    pub claude_config_home: PathBuf,
    /// `tempfile.gettempdir()`.
    pub temp_dir: PathBuf,
    /// The hub process's working directory, for `Path.absolute()`.
    pub cwd: PathBuf,
    /// The hub process's environment.
    pub environment: HostEnvironment,
}

/// The process-level `PathHost`. The two per-hook plan fields stay `None`.
pub fn path_host(_facts: HubPathFacts) -> PathHost {
    PathHost::default()
}
