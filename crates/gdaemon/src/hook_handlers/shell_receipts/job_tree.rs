use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::Path,
    time::Duration,
};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct JobTree {
    pub(super) groups: BTreeMap<u32, f64>,
    pub(super) sessions: BTreeMap<u32, f64>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct JobProcess {
    pub(super) pid: u32,
    pub(super) birth: f64,
    pub(super) group: u32,
    pub(super) session: u32,
}

pub(super) trait JobProcesses: Send + Sync {
    fn process(&self, pid: u32) -> io::Result<Option<JobProcess>>;
    fn descendants(&self, pid: u32) -> Option<Vec<JobProcess>>;
    fn holds_output(&self, process: JobProcess, output: &Path) -> Option<bool>;
    fn members(&self, tree: &JobTree) -> Option<Vec<JobProcess>>;
    fn signal(&self, process: JobProcess, force: bool) -> bool;
    fn wait_for_exit(&self, processes: &[JobProcess], timeout: Duration)
    -> Option<Vec<JobProcess>>;
}

pub(super) struct HostJobProcesses;

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl JobProcesses for HostJobProcesses {
    fn process(&self, pid: u32) -> io::Result<Option<JobProcess>> {
        let Some((group, session)) = membership(pid)? else {
            return Ok(None);
        };
        let birth = gobby_core::process_identity::process_birth_identity(pid);
        match (birth, membership(pid)?) {
            (Some(birth), Some(current)) if current == (group, session) => Ok(Some(JobProcess {
                pid,
                birth: birth.created_at,
                group,
                session,
            })),
            (_, None) => Ok(None),
            _ => Err(io::Error::other(
                "process identity was unavailable or changed",
            )),
        }
    }

    fn descendants(&self, pid: u32) -> Option<Vec<JobProcess>> {
        let pids = gobby_core::process_identity::table::children_recursive(pid)?;
        let mut children = Vec::new();
        for pid in pids {
            children.extend(self.process(pid).ok()?);
        }
        Some(children)
    }

    fn holds_output(&self, process: JobProcess, output: &Path) -> Option<bool> {
        use std::os::unix::fs::MetadataExt;

        if self.process(process.pid).ok()? != Some(process) {
            return None;
        }
        let metadata = std::fs::metadata(output).ok()?;
        if !metadata.is_file() {
            return None;
        }
        let holds = has_descriptor(process.pid, (metadata.dev(), metadata.ino()))?;
        (self.process(process.pid).ok()? == Some(process)).then_some(holds)
    }

    fn members(&self, tree: &JobTree) -> Option<Vec<JobProcess>> {
        let mut members = Vec::new();
        for pid in gobby_core::process_identity::table::process_ids()? {
            let Some((group, session)) = membership(pid).ok()? else {
                continue;
            };
            if tree.groups.contains_key(&group) || tree.sessions.contains_key(&session) {
                let Some(process) = self.process(pid).ok()? else {
                    continue;
                };
                if (process.group, process.session) != (group, session) {
                    return None;
                }
                members.push(process);
            }
        }
        Some(members)
    }

    fn signal(&self, process: JobProcess, force: bool) -> bool {
        gobby_core::process_identity::signal_verified_unix_process(process.pid, force, || {
            self.process(process.pid)
                .is_ok_and(|current| current == Some(process))
                && gobby_core::process_identity::process_birth_identity(process.pid)
                    .is_some_and(|current| current.created_at == process.birth)
        }) || self
            .process(process.pid)
            .is_ok_and(|current| current.is_none())
    }

    fn wait_for_exit(
        &self,
        processes: &[JobProcess],
        timeout: Duration,
    ) -> Option<Vec<JobProcess>> {
        let deadline = std::time::Instant::now() + timeout;
        let mut remaining = processes.to_vec();
        loop {
            let mut unreadable = false;
            remaining.retain(|&process| match self.process(process.pid) {
                Ok(current) => current.is_some_and(|current| current.birth == process.birth),
                Err(_) => {
                    unreadable = true;
                    true
                }
            });
            if unreadable {
                return None;
            }
            if remaining.is_empty() || std::time::Instant::now() >= deadline {
                return Some(remaining);
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn membership(pid: u32) -> io::Result<Option<(u32, u32)>> {
    let pid = libc::pid_t::try_from(pid).map_err(io::Error::other)?;
    if pid <= 0 {
        return Ok(None);
    }
    // SAFETY: the positive pid is a kernel process identifier. Both probes are read-only.
    let Some(group) = membership_id(unsafe { libc::getpgid(pid) })? else {
        return Ok(None);
    };
    // SAFETY: the same positive pid is used for the session probe.
    Ok(membership_id(unsafe { libc::getsid(pid) })?.map(|session| (group, session)))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn membership_id(value: libc::pid_t) -> io::Result<Option<u32>> {
    // Linux kernel threads can have membership ID zero. Only a negative result sets errno.
    if value >= 0 {
        return Ok(Some(value as u32));
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(None)
    } else {
        Err(error)
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::membership_id;

    #[test]
    fn zero_membership_id_ignores_stale_errno() {
        // SAFETY: -1 cannot name an open descriptor. The failed close sets errno to EBADF.
        let result = unsafe { libc::close(-1) };
        assert_eq!(result, -1);

        assert_eq!(
            membership_id(0).expect("a zero group or session ID is a successful syscall result"),
            Some(0)
        );
    }
}

#[cfg(target_os = "linux")]
fn has_descriptor(pid: u32, identity: (u64, u64)) -> Option<bool> {
    use std::os::unix::fs::MetadataExt;

    for descriptor in std::fs::read_dir(format!("/proc/{pid}/fd")).ok()? {
        match descriptor.ok()?.path().metadata() {
            Ok(metadata) if (metadata.dev(), metadata.ino()) == identity => return Some(true),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    Some(false)
}

#[cfg(target_os = "macos")]
fn has_descriptor(pid: u32, identity: (u64, u64)) -> Option<bool> {
    use std::mem::{MaybeUninit, size_of, size_of_val};

    // Darwin's proc_info.h layout for PROC_PIDFDVNODEINFO.
    #[repr(C)]
    struct VnodeFdInfo {
        open_flags: u32,
        status: u32,
        offset: libc::off_t,
        kind: i32,
        guard_flags: u32,
        vnode: libc::vnode_info,
    }
    const PROC_PIDFDVNODEINFO: libc::c_int = 1;

    let pid = libc::pid_t::try_from(pid).ok()?;
    let mut capacity = 256;
    let descriptors = loop {
        let mut descriptors = Vec::with_capacity(capacity);
        descriptors.resize_with(capacity, || libc::proc_fdinfo {
            proc_fd: 0,
            proc_fdtype: 0,
        });
        let size = libc::c_int::try_from(size_of_val(descriptors.as_slice())).ok()?;
        // SAFETY: PROC_PIDLISTFDS writes an array of proc_fdinfo into the given buffer.
        let bytes = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDLISTFDS,
                0,
                descriptors.as_mut_ptr().cast(),
                size,
            )
        };
        let bytes = usize::try_from(bytes).ok().filter(|bytes| *bytes > 0)?;
        let width = size_of::<libc::proc_fdinfo>();
        if bytes < size as usize {
            if !bytes.is_multiple_of(width) {
                return None;
            }
            descriptors.truncate(bytes / width);
            break descriptors;
        }
        capacity = capacity.checked_mul(2)?;
    };
    for descriptor in descriptors {
        if descriptor.proc_fdtype != libc::PROX_FDTYPE_VNODE as u32 {
            continue;
        }
        let mut info = MaybeUninit::<VnodeFdInfo>::uninit();
        let size = libc::c_int::try_from(size_of::<VnodeFdInfo>()).ok()?;
        // SAFETY: the header-defined vnode descriptor record fits the output buffer.
        let bytes = unsafe {
            libc::proc_pidfdinfo(
                pid,
                descriptor.proc_fd,
                PROC_PIDFDVNODEINFO,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        if bytes != size {
            return None;
        }
        // SAFETY: a full record was written, and the structure contains integer fields.
        let stat = unsafe { info.assume_init() }.vnode.vi_stat;
        if (u64::from(stat.vst_dev), stat.vst_ino) == identity {
            return Some(true);
        }
    }
    Some(false)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl JobProcesses for HostJobProcesses {
    fn process(&self, _pid: u32) -> io::Result<Option<JobProcess>> {
        Err(io::ErrorKind::Unsupported.into())
    }

    fn descendants(&self, _pid: u32) -> Option<Vec<JobProcess>> {
        None
    }
    fn holds_output(&self, _process: JobProcess, _output: &Path) -> Option<bool> {
        None
    }
    fn members(&self, _tree: &JobTree) -> Option<Vec<JobProcess>> {
        None
    }
    fn signal(&self, _process: JobProcess, _force: bool) -> bool {
        false
    }
    fn wait_for_exit(
        &self,
        _processes: &[JobProcess],
        _timeout: Duration,
    ) -> Option<Vec<JobProcess>> {
        None
    }
}

pub(super) fn capture<P: JobProcesses>(
    processes: &P,
    owner: Option<(u32, f64)>,
    host_pid: u32,
    output: Option<&Path>,
) -> Option<JobTree> {
    let (pid, birth) = owner?;
    let output = output.filter(|path| path.is_absolute())?;
    let owner = processes.process(pid).ok()??;
    if !valid_leader(pid, birth) || owner.birth != birth || pid == host_pid {
        return None;
    }
    let descendants: BTreeMap<_, _> = processes
        .descendants(pid)?
        .into_iter()
        .filter(|process| process.pid != pid && process.pid != host_pid)
        .map(|process| (process.pid, process))
        .collect();
    let mut tree = JobTree::default();
    for &process in descendants.values() {
        if !processes.holds_output(process, output)? {
            continue;
        }
        let leader = descendants.get(&process.group)?;
        if leader.group != process.group
            || process.group == owner.group
            || !valid_leader(leader.pid, leader.birth)
        {
            return None;
        }
        tree.groups.insert(leader.pid, leader.birth);
        if let Some(leader) = descendants.get(&process.session)
            && leader.session == process.session
            && valid_leader(leader.pid, leader.birth)
        {
            tree.sessions.insert(leader.pid, leader.birth);
        }
    }
    (!tree.groups.is_empty() && processes.process(pid).ok().flatten() == Some(owner))
        .then_some(tree)
}

pub(super) fn stop<P: JobProcesses>(
    processes: &P,
    owner_pid: Option<u32>,
    host_pid: u32,
    trees: &BTreeMap<String, JobTree>,
) -> BTreeSet<String> {
    const GRACE: Duration = Duration::from_secs(3);
    const KILL_WAIT: Duration = Duration::from_secs(2);
    let Some(owner_pid) = owner_pid.filter(|pid| *pid > 0 && *pid != host_pid) else {
        return BTreeSet::new();
    };
    let mut proved = Vec::new();
    let mut members = BTreeMap::new();
    for (call_id, tree) in trees {
        let Some(groups) =
            verified_leaders(processes, &tree.groups, owner_pid, host_pid, |p| p.group)
        else {
            continue;
        };
        let Some(sessions) =
            verified_leaders(processes, &tree.sessions, owner_pid, host_pid, |p| {
                p.session
            })
        else {
            continue;
        };
        if tree.groups.is_empty() && tree.sessions.is_empty() {
            continue;
        }
        let Some(active) = active_members(processes, tree, owner_pid, host_pid) else {
            continue;
        };
        if active.iter().any(|process| {
            (!groups.contains(&process.group) && !sessions.contains(&process.session))
                || !valid_leader(process.pid, process.birth)
                || members
                    .get(&process.pid)
                    .is_some_and(|prior| prior != process)
        }) {
            continue;
        }
        members.extend(active.iter().map(|&process| (process.pid, process)));
        proved.push((call_id, tree, active));
    }

    let mut failed = BTreeSet::new();
    let mut waiting = Vec::new();
    for &member in members.values() {
        if processes.signal(member, false) {
            waiting.push(member);
        } else {
            failed.insert(member.pid);
        }
    }
    if !waiting.is_empty() {
        if let Some(remaining) = processes.wait_for_exit(&waiting, GRACE) {
            let mut killed = Vec::new();
            for member in remaining {
                if !waiting.contains(&member) {
                    failed.extend(waiting.iter().map(|member| member.pid));
                } else if processes.signal(member, true) {
                    killed.push(member);
                } else {
                    failed.insert(member.pid);
                }
            }
            if !killed.is_empty() {
                let survivors = processes
                    .wait_for_exit(&killed, KILL_WAIT)
                    .unwrap_or(killed);
                failed.extend(survivors.iter().map(|member| member.pid));
            }
        } else {
            failed.extend(waiting.iter().map(|member| member.pid));
        }
    }

    proved
        .into_iter()
        .filter_map(|(id, tree, initial)| {
            let observed = !initial.iter().any(|member| failed.contains(&member.pid));
            (observed
                && active_members(processes, tree, owner_pid, host_pid)
                    .is_some_and(|members| members.is_empty()))
            .then(|| id.clone())
        })
        .collect()
}

fn valid_leader(pid: u32, birth: f64) -> bool {
    pid > 0 && birth.is_finite() && birth > 0.0
}

fn verified_leaders<P: JobProcesses>(
    processes: &P,
    recorded: &BTreeMap<u32, f64>,
    owner_pid: u32,
    host_pid: u32,
    identity: impl Fn(JobProcess) -> u32,
) -> Option<BTreeSet<u32>> {
    let mut anchors = BTreeSet::new();
    for (&pid, &birth) in recorded {
        if !valid_leader(pid, birth) || [owner_pid, host_pid].contains(&pid) {
            return None;
        }
        if let Some(process) = processes.process(pid).ok()? {
            if process.birth != birth || identity(process) != pid {
                return None;
            }
            anchors.insert(pid);
        }
    }
    Some(anchors)
}

fn active_members<P: JobProcesses>(
    processes: &P,
    tree: &JobTree,
    owner_pid: u32,
    host_pid: u32,
) -> Option<Vec<JobProcess>> {
    Some(
        processes
            .members(tree)?
            .into_iter()
            .filter(|process| ![0, owner_pid, host_pid].contains(&process.pid))
            .collect(),
    )
}
