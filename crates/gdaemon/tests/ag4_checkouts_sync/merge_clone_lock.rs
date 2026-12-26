use super::git;
use anyhow::{Context, Result, ensure};
use gobby_agents::checkout_merge_test::inherit_mutation_locks;
use gobby_core::durable_file::try_exclusive_lock;
use std::fs::{File, OpenOptions};
use std::mem::MaybeUninit;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::ag4_checkouts_fence::Release;

const SUBPROCESS: &str = "ag4_checkouts_sync::merge_clone_lock::lock_subprocess";
const ROOT: &str = "GOBBY_CHECKOUT_LOCK_WITNESS_ROOT";
const ROLE: &str = "GOBBY_CHECKOUT_LOCK_WITNESS_ROLE";
const REF: &str = "refs/heads/lock-witness";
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

fn owner(root: &Path, inherit: bool) -> Result<()> {
    let target = lock_file(root, "target.lock")?;
    let clone = lock_file(root, "clone.lock")?;
    assert!(try_exclusive_lock(&target)?);
    assert!(try_exclusive_lock(&clone)?);
    let mut child = Command::new("/bin/sh");
    child
        .args(["-c", SPAWN_WRITER, "checkout-lock-witness"])
        .arg(std::env::current_exe()?)
        .arg(SUBPROCESS)
        .env(ROOT, root)
        .env(ROLE, "writer")
        .stdin(Stdio::null());
    if inherit {
        inherit_mutation_locks(&mut child, &[&target, &clone])?;
    }
    ensure!(child.status()?.success(), "inherited lock child failed");
    until("owner release", || Ok(root.join("release").exists()))
}

fn writer(root: &Path) -> Result<()> {
    let mut holds = String::new();
    for name in ["target.lock", "clone.lock"] {
        let file = std::fs::metadata(root.join(name))?;
        let found = (3..256).any(|fd| {
            let mut stat = MaybeUninit::<libc::stat>::uninit();
            // SAFETY: fstat accepts a raw descriptor, including a closed one. The
            // result is read only on success, when fstat initialized it.
            if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } != 0 {
                return false;
            }
            let stat = unsafe { stat.assume_init() };
            stat.st_dev as u128 == file.dev() as u128 && stat.st_ino as u128 == file.ino() as u128
        });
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
        "owner" => owner(root, true),
        "owner-without-inheritance" => owner(root, false),
        "writer" => writer(root),
        _ => anyhow::bail!("unknown lock witness role"),
    }
}

fn after_owner_death(role: &str) -> Result<([bool; 2], String, String)> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "--initial-branch=main"])?;
    git(root, &["commit", "--allow-empty", "-m", "Synthetic base"])?;
    let original = git(root, &["rev-parse", "HEAD"])?.trim_end().to_owned();
    git(root, &["update-ref", REF, &original])?;
    git(root, &["commit", "--allow-empty", "-m", "Synthetic effect"])?;
    let incoming = git(root, &["rev-parse", "HEAD"])?.trim_end().to_owned();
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

    let held = [
        !try_exclusive_lock(&lock_file(root, "target.lock")?)?,
        !try_exclusive_lock(&lock_file(root, "clone.lock")?)?,
    ];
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
    Ok((
        held,
        std::fs::read_to_string(root.join("shell-holds"))?,
        std::fs::read_to_string(root.join("writer-holds"))?,
    ))
}

#[test]
fn surviving_mutator_descendant_holds_both_checkout_locks_after_owner_death() -> Result<()> {
    let (held, shell, writer) = after_owner_death("owner")?;
    assert_eq!(
        held,
        [true, true],
        "successor took a lock before descendant exit\nshell: {shell}writer: {writer}"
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
