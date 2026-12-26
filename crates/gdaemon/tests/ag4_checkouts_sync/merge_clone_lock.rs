use super::git;
use anyhow::{Context, Result, ensure};
use gobby_agents::checkout_merge_test::inherit_mutation_locks;
use gobby_core::durable_file::try_exclusive_lock;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::ag4_checkouts_fence::Release;

const SUBPROCESS: &str = "ag4_checkouts_sync::merge_clone_lock::lock_subprocess";
const ROOT: &str = "GOBBY_CHECKOUT_LOCK_WITNESS_ROOT";
const ROLE: &str = "GOBBY_CHECKOUT_LOCK_WITNESS_ROLE";
const REF: &str = "refs/heads/lock-witness";
const GIT_SOCKET: &str = "git.sock";
const WAIT: Duration = Duration::from_secs(15);

fn subprocess(root: &Path, role: &str) -> Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(["--ignored", "--exact", SUBPROCESS])
        .env(ROOT, root)
        .env(ROLE, role)
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    Ok(command)
}

fn lock_file(root: &Path, name: &str) -> Result<File> {
    Ok(OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join(name))?)
}

fn until(description: &str, mut ready: impl FnMut() -> Result<bool>) -> Result<()> {
    let deadline = Instant::now() + WAIT;
    while !ready()? {
        ensure!(
            Instant::now() < deadline,
            "timed out waiting for {description}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

fn git_owner(root: &Path, role: &str) -> Result<()> {
    let target = lock_file(root, "target.lock")?;
    let clone = lock_file(root, "clone.lock")?;
    assert!(try_exclusive_lock(&target)?);
    assert!(try_exclusive_lock(&clone)?);
    let stream = UnixStream::connect(root.join(GIT_SOCKET))?;
    let input = OwnedFd::from(stream.try_clone()?);
    let output = OwnedFd::from(stream);
    let mut git = Command::new("git");
    if role == "git-owner" {
        git.args(["update-ref", "--stdin"]);
    } else {
        // The alias shell starts a background Git and exits. The explicit
        // stdin redirection keeps the transaction stream for the descendant.
        git.args([
            "-c",
            "alias.lock-witness=!git update-ref --stdin <&0 &",
            "lock-witness",
        ]);
    }
    git.current_dir(root)
        .stdin(Stdio::from(input))
        .stdout(Stdio::from(output));
    if role != "git-descendant-without-inheritance" {
        inherit_mutation_locks(&mut git, &[&target, &clone])?;
    }
    ensure!(git.status()?.success(), "Git transaction failed");
    std::fs::write(root.join("initial-git-exited"), b"")?;
    until("owner release", || Ok(root.join("release").exists()))
}

#[test]
#[ignore = "subprocess controlled by the clone-lock lifetime test"]
fn lock_subprocess() -> Result<()> {
    let root = std::env::var_os(ROOT).context("lock witness root")?;
    let root = Path::new(&root);
    match std::env::var(ROLE)?.as_str() {
        role @ ("git-owner" | "git-descendant" | "git-descendant-without-inheritance") => {
            git_owner(root, role)
        }
        _ => anyhow::bail!("unknown lock witness role"),
    }
}

fn prepare_ref(root: &Path) -> Result<(String, String)> {
    git(root, &["init", "--initial-branch=main"])?;
    git(root, &["commit", "--allow-empty", "-m", "Synthetic base"])?;
    let original = git(root, &["rev-parse", "HEAD"])?.trim_end().to_owned();
    git(root, &["update-ref", REF, &original])?;
    git(root, &["commit", "--allow-empty", "-m", "Synthetic effect"])?;
    let incoming = git(root, &["rev-parse", "HEAD"])?.trim_end().to_owned();
    Ok((original, incoming))
}

fn held_locks(root: &Path) -> Result<[bool; 2]> {
    Ok([
        !try_exclusive_lock(&lock_file(root, "target.lock")?)?,
        !try_exclusive_lock(&lock_file(root, "clone.lock")?)?,
    ])
}

fn git_transaction_after_owner_death(role: &str) -> Result<[bool; 2]> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let _release = Release(root.join("release"));
    let (original, incoming) = prepare_ref(root)?;
    let listener = UnixListener::bind(root.join(GIT_SOCKET))?;
    listener.set_nonblocking(true)?;
    let mut owner = subprocess(root, role)?.spawn()?;
    let mut connection = None;
    until("Git transaction stream", || match listener.accept() {
        Ok((stream, _)) => {
            connection = Some(stream);
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            ensure!(owner.try_wait()?.is_none(), "Git lock owner exited early");
            Ok(false)
        }
        Err(error) => Err(error.into()),
    })?;
    let mut input = connection.context("Git transaction stream")?;
    input.set_nonblocking(false)?;
    input.set_read_timeout(Some(WAIT))?;
    input.set_write_timeout(Some(WAIT))?;
    let mut replies = BufReader::new(input.try_clone()?);
    writeln!(input, "start")?;
    let mut reply = String::new();
    replies.read_line(&mut reply)?;
    assert_eq!(reply, "start: ok\n");
    if role != "git-owner" {
        until("intermediate Git exit", || {
            Ok(root.join("initial-git-exited").exists())
        })?;
    }
    owner.kill()?;
    assert!(!owner.wait()?.success());
    assert_eq!(git(root, &["rev-parse", REF])?.trim_end(), original);
    let held = held_locks(root)?;
    writeln!(input, "update {REF} {incoming} {original}\nprepare\ncommit")?;
    input.shutdown(Shutdown::Write)?;
    reply.clear();
    replies.read_line(&mut reply)?;
    assert_eq!(reply, "prepare: ok\n");
    reply.clear();
    replies.read_line(&mut reply)?;
    assert_eq!(reply, "commit: ok\n");
    reply.clear();
    assert_eq!(replies.read_line(&mut reply)?, 0);
    until("Git checkout lock release", || {
        Ok(held_locks(root)? == [false, false])
    })?;
    assert_eq!(git(root, &["rev-parse", REF])?.trim_end(), incoming);
    Ok(held)
}

#[test]
fn direct_git_mutator_keeps_both_locks_until_it_exits() -> Result<()> {
    assert_eq!(
        git_transaction_after_owner_death("git-owner")?,
        [true, true]
    );
    Ok(())
}

#[test]
fn surviving_git_mutator_keeps_both_locks_after_its_parents_exit() -> Result<()> {
    assert_eq!(
        git_transaction_after_owner_death("git-descendant")?,
        [true, true]
    );
    Ok(())
}

#[test]
fn surviving_git_mutator_without_inheritance_leaves_both_locks_free() -> Result<()> {
    assert_eq!(
        git_transaction_after_owner_death("git-descendant-without-inheritance")?,
        [false, false]
    );
    Ok(())
}
