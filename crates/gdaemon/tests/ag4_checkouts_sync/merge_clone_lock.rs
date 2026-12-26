use super::git;
use anyhow::{Context, Result, ensure};
use gobby_agents::checkout_merge_test::inherit_mutation_locks;
use gobby_core::durable_file::try_exclusive_lock;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::mem::MaybeUninit;
use std::net::Shutdown;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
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
const SPAWN_WRITER: &str = r#"
for lock in target.lock clone.lock; do
    found=no
    for descriptor in /dev/fd/*; do
        if [ "$GOBBY_CHECKOUT_LOCK_WITNESS_ROOT/$lock" -ef "$descriptor" ]; then
            found=yes
            break
        fi
    done
    printf '%s=%s\n' "$lock" "$found"
done > "$GOBBY_CHECKOUT_LOCK_WITNESS_ROOT/shell-holds"
"$1" --ignored --exact "$2" >/dev/null &
"#;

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

fn holds_descriptor((device, inode): (u64, u64), across_exec: bool) -> bool {
    (3..256).any(|fd| {
        let mut stat = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: fstat accepts closed descriptors and initializes stat only on success.
        if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } != 0 {
            return false;
        }
        let stat = unsafe { stat.assume_init() };
        if stat.st_dev as u128 != device as u128 || stat.st_ino as u128 != inode as u128 {
            return false;
        }
        // SAFETY: F_GETFD takes no variadic argument and accepts any descriptor number.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        !across_exec || (flags >= 0 && flags & libc::FD_CLOEXEC == 0)
    })
}

fn owner(root: &Path, role: &str) -> Result<()> {
    let target = lock_file(root, "target.lock")?;
    let clone = lock_file(root, "clone.lock")?;
    assert!(try_exclusive_lock(&target)?);
    assert!(try_exclusive_lock(&clone)?);
    let direct = role.starts_with("direct-");
    let mut child = if direct {
        subprocess(root, "writer")?
    } else {
        let mut shell = Command::new("/bin/sh");
        shell
            .args(["-c", SPAWN_WRITER, "checkout-lock-witness"])
            .arg(std::env::current_exe()?)
            .arg(SUBPROCESS)
            .env(ROOT, root)
            .env(ROLE, "writer")
            .stdin(Stdio::null());
        shell
    };
    let target_metadata = target.metadata()?;
    let clone_metadata = clone.metadata()?;
    let identities = [
        (target_metadata.dev(), target_metadata.ino()),
        (clone_metadata.dev(), clone_metadata.ino()),
    ];
    match role {
        "owner-without-inheritance" => {}
        "direct-dup-owner" => {
            // SAFETY: the closure owns both source files, and F_DUPFD is
            // async-signal-safe. Fresh copies exist only in the spawned child.
            unsafe {
                child.pre_exec(move || {
                    for file in [&target, &clone] {
                        if libc::fcntl(file.as_raw_fd(), libc::F_DUPFD, 3) == -1 {
                            return Err(io::Error::last_os_error());
                        }
                    }
                    Ok(())
                });
            }
        }
        _ => inherit_mutation_locks(&mut child, &[&target, &clone])?,
    }
    let trace = File::create(root.join("pre-exec-holds"))?;
    // SAFETY: the callback only uses async-signal-safe descriptor operations.
    // Its owned trace file keeps the output descriptor open through the callback.
    unsafe {
        child.pre_exec(move || {
            let bytes =
                identities.map(|identity| b'0' + u8::from(holds_descriptor(identity, true)));
            if libc::write(trace.as_raw_fd(), bytes.as_ptr().cast(), bytes.len()) != 2 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    ensure!(child.status()?.success(), "inherited lock child failed");
    until("owner release", || Ok(root.join("release").exists()))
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

fn writer(root: &Path) -> Result<()> {
    let mut holds = String::new();
    for name in ["target.lock", "clone.lock"] {
        let file = std::fs::metadata(root.join(name))?;
        let found = holds_descriptor((file.dev(), file.ino()), false);
        holds.push_str(&format!("{name}={found}\n"));
    }
    std::fs::write(root.join("writer-holds"), holds)?;
    std::fs::write(root.join("descendant-ready"), b"")?;
    until("descendant release", || Ok(root.join("release").exists()))?;
    let original = std::fs::read_to_string(root.join("old"))?;
    let incoming = std::fs::read_to_string(root.join("new"))?;
    git(
        root,
        &["update-ref", "--no-deref", REF, &incoming, &original],
    )?;
    std::fs::write(root.join("descendant-done"), b"")?;
    Ok(())
}

#[test]
#[ignore = "subprocess controlled by the clone-lock lifetime test"]
fn lock_subprocess() -> Result<()> {
    let root = std::env::var_os(ROOT).context("lock witness root")?;
    let root = Path::new(&root);
    match std::env::var(ROLE)?.as_str() {
        role @ ("owner" | "owner-without-inheritance" | "direct-owner" | "direct-dup-owner") => {
            owner(root, role)
        }
        role @ ("git-owner" | "git-descendant" | "git-descendant-without-inheritance") => {
            git_owner(root, role)
        }
        "writer" => writer(root),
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

fn after_owner_death(role: &str) -> Result<([bool; 2], String)> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let (original, incoming) = prepare_ref(root)?;
    std::fs::write(root.join("old"), &original)?;
    std::fs::write(root.join("new"), &incoming)?;

    let _release = Release(root.join("release"));
    let mut owner = subprocess(root, role)?.spawn()?;
    let reached = until("mutating descendant", || {
        ensure!(
            owner.try_wait()?.is_none(),
            "lock owner exited before the witness"
        );
        Ok(root.join("descendant-ready").exists())
    });
    let killed = owner.kill();
    let status = owner.wait()?;
    reached?;
    killed?;
    assert!(!status.success());
    assert_eq!(git(root, &["rev-parse", REF])?.trim_end(), original);

    let held = held_locks(root)?;
    std::fs::write(root.join("release"), b"")?;
    until("descendant Git effect", || {
        Ok(root.join("descendant-done").exists())
    })?;
    until("successor checkout locks", || {
        let target = lock_file(root, "target.lock")?;
        let clone = lock_file(root, "clone.lock")?;
        Ok(try_exclusive_lock(&target)? && try_exclusive_lock(&clone)?)
    })?;
    assert_eq!(git(root, &["rev-parse", REF])?.trim_end(), incoming);
    let pre_exec = std::fs::read_to_string(root.join("pre-exec-holds"))?;
    let shell = if role.starts_with("direct-") {
        String::new()
    } else {
        format!(
            "shell: {}",
            std::fs::read_to_string(root.join("shell-holds"))?
        )
    };
    let writer = std::fs::read_to_string(root.join("writer-holds"))?;
    Ok((
        held,
        format!("pre-exec target/clone: {pre_exec}\n{shell}writer: {writer}"),
    ))
}

#[test]
fn surviving_mutator_descendant_holds_both_checkout_locks_after_owner_death() -> Result<()> {
    let (held, trace) = after_owner_death("owner")?;
    assert_eq!(
        held,
        [true, true],
        "successor took a lock before descendant exit\n{trace}"
    );
    Ok(())
}

#[test]
fn without_inheritance_the_same_witness_observes_both_locks_released_early() -> Result<()> {
    assert_eq!(
        after_owner_death("owner-without-inheritance")?.0,
        [false, false]
    );
    Ok(())
}

#[test]
fn directly_execed_writer_inherits_both_lock_descriptors() -> Result<()> {
    let (held, trace) = after_owner_death("direct-owner")?;
    assert!(
        trace.contains("writer: target.lock=true\nclone.lock=true\n"),
        "successor held state: {held:?}\n{trace}"
    );
    assert_eq!(held, [true, true], "{trace}");
    Ok(())
}

#[test]
fn directly_execed_writer_inherits_fresh_non_cloexec_duplicates() -> Result<()> {
    let (held, trace) = after_owner_death("direct-dup-owner")?;
    assert!(
        trace.contains("writer: target.lock=true\nclone.lock=true\n"),
        "successor held state: {held:?}\n{trace}"
    );
    assert_eq!(held, [true, true], "{trace}");
    Ok(())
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
    until(
        "direct Git exit",
        || Ok(held_locks(root)? == [false, false]),
    )?;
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
