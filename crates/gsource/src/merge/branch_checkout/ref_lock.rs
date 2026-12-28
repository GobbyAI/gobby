use std::io;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin};
use tokio::time::{Instant, timeout, timeout_at};

use super::{Repository, SwitchError};

pub(super) const RELEASE_GRACE: Duration = Duration::from_secs(3);

/// A verify-only Git transaction. EOF aborts its prepared lock without publishing a ref.
pub(super) struct RefLock {
    child: Child,
    input: ChildStdin,
}

impl RefLock {
    pub(super) async fn prepare(
        repo: &Repository,
        reference: &str,
        oid: &str,
        deadline: Instant,
    ) -> Result<Self, SwitchError> {
        if !reference.starts_with("refs/heads/")
            || !reference
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._/-".contains(&byte))
            || !matches!(oid.len(), 40 | 64)
            || !oid.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(SwitchError::Refused);
        }

        let mut child = repo
            .verify_ref_command()?
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| SwitchError::Refused)?;
        let input = child.stdin.take().ok_or(SwitchError::Refused)?;
        let mut output = child.stdout.take().ok_or(SwitchError::Refused)?;
        let mut lock = Self { child, input };
        const READY: &[u8] = b"start: ok\nprepare: ok\n";
        let prepared = timeout_at(deadline, async {
            let commands = format!("start\noption no-deref\nverify {reference} {oid}\nprepare\n");
            lock.input.write_all(commands.as_bytes()).await?;
            let mut reply = [0; READY.len()];
            output.read_exact(&mut reply).await?;
            if reply.as_slice() != READY {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok::<(), io::Error>(())
        })
        .await;
        let failure = match prepared {
            Ok(Ok(())) => return Ok(lock),
            Ok(Err(_)) => SwitchError::Refused,
            Err(_) => SwitchError::TimedOut,
        };
        lock.release().await?;
        Err(failure)
    }

    pub(super) fn is_held(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub(super) async fn release(self) -> Result<ExitStatus, SwitchError> {
        let Self { mut child, input } = self;
        drop(input);
        match timeout(RELEASE_GRACE, child.wait()).await {
            Ok(Ok(status)) => Ok(status),
            _ => {
                // A forced kill may leave a lock file. The caller reports uncertainty.
                let _ = child.kill().await;
                Err(SwitchError::Unsettled)
            }
        }
    }
}
