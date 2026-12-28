use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};

pub(in crate::hosts) const CHECK_PENDING: Duration = Duration::from_millis(100);
pub(in crate::hosts) const WATCHDOG_LIMIT: Duration = Duration::from_secs(8);

pub(in crate::hosts) struct HeldWatchdog(tempfile::TempDir);

impl HeldWatchdog {
    pub(in crate::hosts) fn new(real: &Path) -> Result<Self> {
        let root = tempfile::tempdir()?;
        fs::copy(real, root.path().join("real-watchdog"))?;
        let wrapper = root.path().join("watchdog");
        fs::write(
            &wrapper,
            r#"#!/bin/sh
dir="${0%/*}"
if [ -f "$dir/reap-first" ]; then
    IFS= read -r previous < "$dir/reap-first"
    if kill -0 "$previous" 2>/dev/null; then exit 1; fi
fi
if [ ! -e "$dir/entered" ]; then
    printf '%s\n' "$$" > "$dir/entered"
    while [ -d "$dir" ] && [ ! -f "$dir/release" ]; do /bin/sleep 0.01; done
fi
exec "$dir/real-watchdog" "$@"
"#,
        )?;
        fs::set_permissions(wrapper, fs::Permissions::from_mode(0o700))?;
        Ok(Self(root))
    }

    pub(in crate::hosts) fn executable(&self) -> PathBuf {
        self.0.path().join("watchdog")
    }

    pub(in crate::hosts) fn release(&self) -> Result<()> {
        Ok(fs::write(self.0.path().join("release"), "")?)
    }

    pub(in crate::hosts) fn require_reap_before_next_spawn(&self, pid: u32) -> Result<()> {
        fs::write(self.0.path().join("reap-first"), format!("{pid}\n"))?;
        Ok(())
    }

    pub(in crate::hosts) fn hold_next(&self) -> Result<()> {
        fs::remove_file(self.0.path().join("release"))?;
        Ok(fs::remove_file(self.0.path().join("entered"))?)
    }

    pub(in crate::hosts) async fn entered(&self) -> Result<u32> {
        let marker = self.0.path().join("entered");
        tokio::time::timeout(WATCHDOG_LIMIT, async {
            loop {
                if let Ok(text) = fs::read_to_string(&marker)
                    && let Ok(pid) = text.trim().parse()
                {
                    return pid;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("watchdog did not reach the launch acknowledgement gate")
    }
}

impl Drop for HeldWatchdog {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

pub(in crate::hosts) fn process_exists(pid: u32) -> bool {
    std::process::Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .expect("query the isolated fixture PID")
        .success()
}
