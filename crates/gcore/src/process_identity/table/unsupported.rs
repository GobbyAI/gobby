//! A system whose process table Gobby does not read. Every answer is "cannot be read".

use std::path::PathBuf;

pub(super) fn start_time(_pid: u32) -> Option<f64> {
    None
}

pub(super) fn cmdline(_pid: u32) -> Option<Vec<String>> {
    None
}

pub(super) fn cwd(_pid: u32) -> Option<PathBuf> {
    None
}

pub(super) fn parents() -> Option<Vec<(u32, u32)>> {
    None
}

pub(super) fn is_alive(_pid: u32) -> bool {
    false
}

pub(super) fn listening_on(_port: u16) -> Option<Vec<u32>> {
    None
}
