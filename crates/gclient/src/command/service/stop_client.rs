use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::process::{Output, Stdio};
use std::time::Duration;

use gobby_core::process_identity::process_birth_identity;
use tokio::io::AsyncWriteExt;

use super::manager_route::ManagerRoute;

pub(super) async fn gated_stop_output(
    route: &ManagerRoute,
    program: &Path,
    args: &[&OsStr],
    publish: impl FnOnce(u32, u64) -> io::Result<()>,
) -> io::Result<Output> {
    // On these hosts exec preserves the PID and the kernel process start time.
    if !cfg!(any(target_os = "macos", target_os = "linux")) || !program.is_absolute() {
        return Err(io::ErrorKind::Unsupported.into());
    }
    let mut command = tokio::process::Command::new("/bin/sh");
    route.configure(&mut command)?;
    let mut child = command
        .args([
            "-c",
            "IFS= read -r release && [ \"$release\" = stop ] && exec \"$@\"",
            "gobby-service-stop",
        ])
        .arg(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let pid = child
        .id()
        .ok_or_else(|| io::Error::other("Missing gated stop client PID"))?;
    let birth = || process_birth_identity(pid).map(|identity| identity.created_at.to_bits());
    let checked = birth().ok_or_else(|| io::Error::other("Missing gated stop client birth"))?;
    // The child cannot exec on EOF. Persist and recheck its identity before
    // writing the single release line; every error path drops the pipe.
    publish(pid, checked)?;
    if birth() != Some(checked) {
        return Err(io::Error::other(
            "Gated stop client identity changed before release",
        ));
    }
    route.verify()?;
    let mut release = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("Missing stop client release pipe"))?;
    tokio::time::timeout(Duration::from_secs(15), async move {
        release.write_all(b"stop\n").await?;
        drop(release);
        child.wait_with_output().await
    })
    .await
    .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
}
