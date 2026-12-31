use std::collections::{BTreeSet, HashSet};
use std::ffi::{OsStr, OsString};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use rustix::fd::OwnedFd;
use rustix::fs::{Dev, FileType, fstat};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::time::timeout;

use super::fs::{self, Entries, Identity, profile_lock as lock};
use super::hub::Workspace;
use super::{Clock, Finding, age};

#[cfg(test)]
#[path = "workspace_tests.rs"]
mod tests;

const TAG: &str = "CACHEDIR.TAG";
const SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55\n";
const RUSTC: &str = ".rustc_info.json";
const SRT_HOME: &str = "gobby-test-srt-home";
const QUIET_SECONDS: i64 = 12 * 60 * 60;
const PROBE_BYTES: u64 = 1024 * 1024;

fn marker(name: &OsStr) -> bool {
    lock(name) || name == TAG || name == RUSTC
}

fn triple(name: &OsStr) -> bool {
    let mut count = 0;
    for part in name.as_encoded_bytes().split(|byte| *byte == b'-') {
        if part.is_empty() || !part.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_') {
            return false;
        }
        count += 1;
    }
    (3..=5).contains(&count)
}

fn session_seq(name: &OsStr) -> Option<i64> {
    let seq = name.to_str()?.strip_prefix("session-")?;
    if seq.starts_with('0') || !seq.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    seq.parse().ok()
}

fn hidden(name: &OsStr) -> bool {
    name.as_encoded_bytes().starts_with(b".")
}

fn targets(project: &Path) -> Vec<(i64, PathBuf)> {
    let Ok(project_fd) = fs::open_dir(project) else {
        return Vec::new();
    };
    let mut targets = Vec::new();
    for definition in fs::names(&project_fd).unwrap_or_default() {
        let Ok(def) = fs::child_dir(&project_fd, &definition) else {
            continue;
        };
        let path = project.join(definition);
        session_targets(&def, &path, &mut targets);
        if let Ok(history) = fs::child_dir(&def, OsStr::new("history")) {
            session_targets(&history, &path.join("history"), &mut targets);
        }
    }
    targets
}

fn session_targets(container: &OwnedFd, path: &Path, targets: &mut Vec<(i64, PathBuf)>) {
    for name in fs::names(container).unwrap_or_default() {
        if let Some(session) = session_seq(&name)
            && let Ok(fd) = fs::child_dir(container, &name)
            && let Ok(info) = fstat(&fd)
        {
            discover(
                &fd,
                &path.join(name),
                Identity::new(&info).inode.0,
                session,
                true,
                targets,
            );
        }
    }
}

fn discover(
    fd: &OwnedFd,
    path: &Path,
    device: Dev,
    session: i64,
    root: bool,
    targets: &mut Vec<(i64, PathBuf)>,
) {
    let Ok(names) = fs::names(fd) else { return };
    if !root
        && [TAG, RUSTC].iter().any(|name| {
            fs::stat(fd, OsStr::new(name)).is_ok_and(|info| fs::kind(&info) != FileType::Directory)
        })
    {
        targets.push((session, path.to_owned()));
        return;
    }
    for name in names.into_iter().filter(|name| !hidden(name)) {
        if let Ok(child) = fs::child_dir(fd, &name)
            && fstat(&child).is_ok_and(|info| Identity::new(&info).inode.0 == device)
        {
            discover(&child, &path.join(name), device, session, false, targets);
        }
    }
}

struct Inventory {
    entries: Entries,
    newest: (i64, u32),
    size: u64,
    problem: Option<String>,
    locks: Vec<Vec<OsString>>,
    files: Vec<String>,
    profiles: BTreeSet<Vec<OsString>>,
    triples_with_tmp: BTreeSet<OsString>,
    linked: HashSet<(Dev, u64)>,
    device: Dev,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Area {
    Root,
    Profile,
    ProfileContent,
    Auxiliary,
    Triple,
    Other,
}

impl Inventory {
    fn read(fd: &OwnedFd) -> Result<Self> {
        let root = Identity::new(&fstat(fd)?);
        let mut inventory = Self {
            entries: Entries::from([(Vec::new(), root)]),
            newest: root.mtime,
            size: 0,
            problem: None,
            locks: Vec::new(),
            files: Vec::new(),
            profiles: BTreeSet::new(),
            triples_with_tmp: BTreeSet::new(),
            linked: HashSet::new(),
            device: root.inode.0,
        };
        inventory.problem = match fs::read_prefix(fd, TAG, SIGNATURE.len() as u64) {
            Ok(bytes) if bytes != SIGNATURE => {
                inventory.problem = Some("unrecognized Cargo cache tag".into());
                return Ok(inventory);
            }
            Ok(_) => match fs::read_prefix(fd, RUSTC, 1) {
                Ok(bytes) if bytes.is_empty() => Some("empty Cargo rustc metadata".into()),
                Ok(_) => None,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    Some("missing Cargo rustc metadata".into())
                }
                Err(error) => return Err(error.into()),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Some("missing Cargo cache tag".into())
            }
            Err(error) => return Err(error.into()),
        };
        inventory.scan(fd, &mut Vec::new(), Area::Root)?;
        if inventory.problem.is_none()
            && (inventory.profiles.is_empty()
                || inventory.profiles.iter().any(|profile| {
                    !inventory
                        .locks
                        .iter()
                        .any(|entry| &entry[..entry.len() - 1] == profile)
                })
                || inventory.triples_with_tmp.iter().any(|triple| {
                    !inventory
                        .profiles
                        .iter()
                        .any(|profile| profile.len() == 2 && &profile[0] == triple)
                }))
        {
            inventory.problem = Some("Cargo profile lock could not be verified".into());
        }
        Ok(inventory)
    }

    fn check(&self) -> Result<()> {
        if let Some(problem) = &self.problem {
            bail!("{problem}");
        }
        Ok(())
    }

    fn refuse(&mut self, path: &[OsString]) {
        self.problem
            .get_or_insert_with(|| format!("unrecognized Cargo output: {}", display(path)));
    }

    fn area(&mut self, prefix: &[OsString], inherited: Area, names: &[OsString]) -> Area {
        match inherited {
            Area::Profile | Area::ProfileContent => return Area::ProfileContent,
            Area::Auxiliary => return Area::Auxiliary,
            _ => (),
        }
        let Some(name) = prefix.last() else {
            return Area::Root;
        };
        let under_triple = prefix.len() == 2 && triple(&prefix[0]);
        if prefix.len() == 1 && name == SRT_HOME {
            return Area::Auxiliary;
        }
        if under_triple && name == "tmp" {
            self.triples_with_tmp.insert(prefix[0].clone());
            return Area::Auxiliary;
        }
        if (prefix.len() == 1 || under_triple)
            && (name == "debug" || name == "release" || names.iter().any(|name| lock(name)))
        {
            self.profiles.insert(prefix.to_vec());
            return Area::Profile;
        }
        if prefix.len() == 1 && triple(name) {
            return Area::Triple;
        }
        if prefix.len() != 1 || name != "tmp" {
            self.refuse(prefix);
        }
        Area::Other
    }

    fn scan(&mut self, fd: &OwnedFd, prefix: &mut Vec<OsString>, inherited: Area) -> Result<()> {
        let names = fs::names(fd)?;
        let area = self.area(prefix, inherited, &names);
        for name in names {
            let info = fs::stat(fd, &name)?;
            let id = Identity::new(&info);
            let kind = fs::kind(&info);
            let local = id.inode.0 == self.device;
            let directory = kind == FileType::Directory;
            prefix.push(name.clone());
            self.entries.insert(prefix.clone(), id);
            self.newest = self.newest.max(id.mtime);
            let folded = name.to_string_lossy().to_ascii_lowercase();
            let foreign = matches!(folded.as_str(), ".git" | ".gobby-checkout")
                || (folded == SRT_HOME && !(directory && prefix.len() == 1 && name == SRT_HOME));
            if !local || foreign {
                self.refuse(prefix);
            } else if area == Area::Profile && lock(&name) {
                if kind == FileType::RegularFile && id.size == 0 {
                    self.locks.push(prefix.clone());
                } else {
                    self.refuse(prefix);
                }
            } else if matches!(area, Area::Profile | Area::ProfileContent | Area::Auxiliary)
                && matches!(
                    kind,
                    FileType::Directory | FileType::RegularFile | FileType::Symlink
                )
            {
                if area == Area::Profile && !directory {
                    self.files.push(display(prefix));
                }
            } else if !(matches!(area, Area::Root | Area::Triple)
                && (directory || (kind == FileType::RegularFile && (name == TAG || name == RUSTC))))
            {
                self.refuse(prefix);
            }
            if directory && local {
                let child = fs::verified_child(fd, &name, id)?;
                self.scan(&child, prefix, area)?;
            } else if !directory && !self.linked.contains(&id.inode) {
                self.size = self.size.saturating_add(id.size);
                if info.st_nlink > 1 {
                    self.linked.insert(id.inode);
                }
            }
            prefix.pop();
        }
        Ok(())
    }

    fn lock(&self, folder: &Path) -> Result<Vec<OwnedFd>> {
        self.locks
            .iter()
            .map(|entry| {
                let (name, prefix) = entry.split_last().expect("profile lock has a name");
                let parent = fs::open_dir(&folder.join(prefix.iter().collect::<PathBuf>()))?;
                fs::lock_profile(&parent, name, self.entries[entry])
            })
            .collect()
    }
}

fn display(path: &[OsString]) -> String {
    path.iter()
        .collect::<PathBuf>()
        .to_string_lossy()
        .into_owned()
}

async fn output(mut cmd: Command, seconds: u64) -> Result<Output> {
    let mut child = cmd
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().expect("probe stdout is piped");
    let stderr = child.stderr.take().expect("probe stderr is piped");
    let result = timeout(Duration::from_secs(seconds), async {
        let (stdout, stderr, status) =
            tokio::try_join!(read_probe(stdout), read_probe(stderr), async {
                Ok::<_, anyhow::Error>(child.wait().await?)
            },)?;
        Ok::<_, anyhow::Error>(Output {
            stdout,
            stderr,
            status,
        })
    })
    .await;
    match result {
        Ok(Ok(output)) => Ok(output),
        failed => {
            // Keep the deadline even if the child has not exited yet. Tokio reaps on drop.
            let _ = child.start_kill();
            failed?
        }
    }
}

async fn read_probe(pipe: impl AsyncRead + Unpin) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    pipe.take(PROBE_BYTES + 1).read_to_end(&mut bytes).await?;
    ensure!(
        bytes.len() as u64 <= PROBE_BYTES,
        "Cargo activity probe exceeded its output limit"
    );
    Ok(bytes)
}

async fn check_git(folder: &Path) -> Result<()> {
    for ancestor in folder.ancestors().skip(1) {
        match ancestor.join(".git").symlink_metadata() {
            Ok(_) => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        }
        let path = folder.strip_prefix(ancestor)?;
        let mut pathspec = OsString::from(":(icase,literal)");
        pathspec.push(path);
        let mut cmd = Command::new("git");
        cmd.args(["--no-pager", "--no-optional-locks", "-C"])
            .arg(ancestor)
            .args([
                "--git-dir=.git",
                "--work-tree=.",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.hooksPath=/dev/null",
                "ls-files",
                "--cached",
                "-z",
                "--",
            ])
            .arg(pathspec);
        for (key, _) in
            std::env::vars_os().filter(|(key, _)| key.as_encoded_bytes().starts_with(b"GIT_"))
        {
            cmd.env_remove(key);
        }
        let result = output(cmd, 10)
            .await
            .ok()
            .filter(|out| out.status.success() && out.stderr.is_empty());
        let result =
            result.ok_or_else(|| anyhow::anyhow!("Cargo target Git index could not be checked"))?;
        ensure!(
            result.stdout.is_empty(),
            "Git tracks files in the Cargo target"
        );
    }
    Ok(())
}

pub(super) async fn unoccupied(path: &Path, tree: bool, locks: &[OwnedFd]) -> bool {
    let mut cmd = Command::new("lsof");
    cmd.args(["-nP", "-F0pf"]);
    if tree {
        cmd.arg("+D");
    }
    cmd.arg(path);
    let Ok(result) = output(cmd, 30).await else {
        return false;
    };
    if !result.stderr.is_empty() || !matches!(result.status.code(), Some(0 | 1)) {
        return false;
    }
    if result.stdout.is_empty() {
        return result.status.code() == Some(1);
    }
    let own = format!("p{}", std::process::id());
    let expected: HashSet<_> = locks
        .iter()
        .map(|fd| format!("f{}", fd.as_raw_fd()))
        .collect();
    let mut owner_seen = false;
    let mut file_seen = false;
    for field in result
        .stdout
        .split(|b| *b == b'\0' || *b == b'\n')
        .filter(|field| !field.is_empty())
    {
        let Ok(field) = std::str::from_utf8(field) else {
            return false;
        };
        if field == own {
            owner_seen = true;
        } else if owner_seen && expected.contains(field) {
            file_seen = true;
        } else {
            return false;
        }
    }
    owner_seen && file_seen
}

fn check_mounts(folder: &Path, mounts: &[PathBuf]) -> Result<()> {
    if let Some(mount) = mounts
        .iter()
        .find(|mount| mount.starts_with(folder) || folder.starts_with(mount))
    {
        bail!("Cargo target crosses a mount point: {}", mount.display());
    }
    Ok(())
}

pub(super) async fn sweep(workspace: &Workspace, now: Clock, apply: bool) -> Vec<Finding> {
    let mounts = super::mounts::read();
    let mut findings = Vec::new();
    for (session, folder) in targets(&workspace.project) {
        let mut finding = Finding::new(&folder, "refused", 0, "");
        finding.session = Some(session);
        finding.age_seconds = Some(None);
        match classify(
            workspace,
            &folder,
            session,
            mounts.as_deref().ok(),
            now,
            apply,
            &mut finding,
        )
        .await
        {
            Ok(action) => finding.action = action,
            Err(error) => finding.detail = error.to_string(),
        }
        findings.push(finding);
    }
    findings
}

async fn classify(
    workspace: &Workspace,
    folder: &Path,
    session: i64,
    mounts: Option<&[PathBuf]>,
    now: Clock,
    apply: bool,
    finding: &mut Finding,
) -> Result<&'static str> {
    check_mounts(
        folder,
        mounts.ok_or_else(|| anyhow::anyhow!("Cargo target mount points could not be checked"))?,
    )?;
    let inventory = Inventory::read(&fs::open_dir(folder)?)?;
    finding.size_bytes = inventory.size;
    finding.age_seconds = Some(Some(age(now, inventory.newest)));
    inventory.check()?;
    let ended = workspace
        .sessions
        .get(&session)
        .copied()
        .ok_or_else(|| anyhow::anyhow!("no local session record"))?;
    check_git(folder).await?;
    if !ended && age(now, inventory.newest) < QUIET_SECONDS {
        return Ok("keep-recent");
    }
    let locks = inventory.lock(folder)?;
    ensure!(
        unoccupied(folder, true, &locks).await,
        "folder is in use or open files could not be checked"
    );
    if apply {
        workspace.confirm(session, ended).await?;
        check_mounts(folder, &super::mounts::read()?)?;
        let parent_path = folder
            .parent()
            .expect("target is below a session directory");
        let name = folder.file_name().expect("target has a name");
        let parent = fs::open_dir(parent_path)?;
        let current = Inventory::read(&fs::child_dir(&parent, name)?)?;
        ensure!(
            current.problem.is_none() && current.entries == inventory.entries,
            "Cargo output changed after the process check"
        );
        check_git(folder).await?;
        ensure!(
            unoccupied(folder, true, &locks).await,
            "folder is in use or open files could not be checked"
        );
        workspace.confirm(session, ended).await?;
        let fd = fs::child_dir(&parent, name)?;
        fs::remove_tree(folder, &parent, name, &fd, &inventory.entries, marker)?;
    }
    drop(locks);
    finding.profile_files = inventory.files;
    Ok(if apply { "removed" } else { "would-remove" })
}
