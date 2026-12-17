use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::Path,
    time::Duration,
};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub(super) struct JobTree {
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

#[expect(dead_code, reason = "the RED scaffold has no process effects")]
pub(super) trait JobProcesses: Send + Sync {
    fn process(&self, pid: u32) -> io::Result<Option<JobProcess>>;
    fn descendants(&self, pid: u32) -> Option<Vec<JobProcess>>;
    fn holds_output(&self, process: JobProcess, output: &Path) -> Option<bool>;
    fn members(&self, tree: &JobTree) -> Option<Vec<JobProcess>>;
    fn signal(&self, process: JobProcess, force: bool) -> bool;
    fn wait_for_exit(&self, processes: &[JobProcess], timeout: Duration)
    -> Option<Vec<JobProcess>>;
}

pub(super) fn capture<P: JobProcesses>(
    _processes: &P,
    _owner: Option<(u32, f64)>,
    _host_pid: u32,
    _output: Option<&Path>,
) -> Option<JobTree> {
    None
}

pub(super) fn stop<P: JobProcesses>(
    _processes: &P,
    _owner_pid: Option<u32>,
    _host_pid: u32,
    _trees: &BTreeMap<String, JobTree>,
) -> BTreeSet<String> {
    BTreeSet::new()
}
