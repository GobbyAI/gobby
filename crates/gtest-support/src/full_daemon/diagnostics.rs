//! Failure diagnostics for an isolated daemon fixture.

use std::fs;
use std::path::Path;

use tempfile::TempDir;

use super::FullDaemon;

impl FullDaemon {
    /// Keep this run's private root when a failing fixture unwinds through Drop.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn retain_run_root(&mut self) -> bool {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        use gobby_core::held_directory;

        let Some(root) = self.root.as_mut() else {
            return false;
        };
        let Ok(directory) = held_directory::open(root.path()) else {
            return false;
        };
        let owner = nix::unistd::geteuid().as_raw();
        if !directory.metadata().is_ok_and(|info| info.uid() == owner)
            || directory
                .set_permissions(fs::Permissions::from_mode(0o700))
                .is_err()
            || !directory
                .metadata()
                .is_ok_and(|info| info.uid() == owner && info.mode() & 0o7777 == 0o700)
        {
            return false;
        }
        // macOS ACLs can grant access independently of the verified mode.
        #[cfg(target_os = "macos")]
        if !matches!(held_directory::has_extended_acl(&directory), Ok(false)) {
            return false;
        }
        if !held_directory::still_names(root.path(), &directory) {
            return false;
        }
        root.disable_cleanup(true);
        true
    }

    /// Keep ordinary cleanup on platforms without a verified privacy check.
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    pub fn retain_run_root(&mut self) -> bool {
        false
    }
}

pub(super) fn cleanup_run_root(root: TempDir, keep: bool) -> bool {
    if keep {
        let _kept = root.keep();
        return false;
    }
    let path = root.path().to_path_buf();
    drop(root);
    path.symlink_metadata()
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

/// The most lines a readiness failure shows from each log.
const TAIL_LINES: usize = 40;

/// The diagnostics a readiness failure carries for a daemon whose home is `home`: the
/// tail of the routed error log, where warnings go once routed logging activates, and the
/// tail of the captured stderr, where they go before it does.
pub(super) fn ready_diagnostics(home: &Path) -> String {
    let logs = home.join("logs");
    format!(
        "routed errors.log (last {TAIL_LINES} lines):\n{}\nstderr (last {TAIL_LINES} lines):\n{}",
        log_tail(&logs.join("errors.log")),
        log_tail(&logs.join("daemon_error.log"))
    )
}

fn log_tail(path: &Path) -> String {
    let text = fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(TAIL_LINES)..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes `count` numbered lines, `<prefix> 0` to `<prefix> count-1`, to `path`.
    fn write_numbered(path: &Path, prefix: &str, count: usize) {
        let text: String = (0..count)
            .map(|index| format!("{prefix} {index}\n"))
            .collect();
        fs::write(path, text).expect("write the log fixture");
    }

    #[test]
    fn readiness_diagnostics_carry_bounded_tails_of_the_routed_error_log_and_stderr() {
        let home = tempfile::tempdir().expect("temporary home");
        let logs = home.path().join("logs");
        fs::create_dir_all(&logs).expect("logs directory");
        write_numbered(&logs.join("daemon_error.log"), "stderr line", 100);
        write_numbered(&logs.join("errors.log"), "routed line", 100);

        let report = ready_diagnostics(home.path());
        let lines: Vec<&str> = report.lines().collect();

        assert!(
            lines.contains(&"routed line 99"),
            "the routed error log's tail is missing:\n{report}"
        );
        assert!(
            lines.contains(&"stderr line 99"),
            "the stderr tail is missing:\n{report}"
        );
        assert!(
            !lines.contains(&"routed line 0") && !lines.contains(&"stderr line 0"),
            "a tail is not bounded:\n{report}"
        );
        let routed = lines
            .iter()
            .filter(|line| line.starts_with("routed line "))
            .count();
        let stderr = lines
            .iter()
            .filter(|line| line.starts_with("stderr line "))
            .count();
        assert_eq!((routed, stderr), (TAIL_LINES, TAIL_LINES), "{report}");
    }
}
