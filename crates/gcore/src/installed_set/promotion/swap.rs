//! Dormant swap and settlement for staged workspace binaries.

use std::io;
use std::path::Path;

use super::release::{ReleaseIdentity, write_release_identity};
use super::stage::StagedCandidate;

#[cfg(test)]
mod tests;

pub struct SwapMember<'a> {
    pub staged: &'a StagedCandidate,
    pub receipt: Option<&'a ReleaseIdentity>,
    pub source_commit: Option<&'a str>,
}

pub struct SwapRequest<'a> {
    pub bin_dir: &'a Path,
    pub members: &'a [SwapMember<'a>],
    pub hold_token: Option<&'a str>,
}

#[derive(Debug, Default)]
pub struct SwapReport {
    pub promoted: Vec<&'static str>,
    pub warnings: Vec<String>,
    pub failure: Option<SwapFailure>,
}

#[derive(Debug)]
pub enum SwapFailure {
    Preparation(String),
    Swap {
        member: &'static str,
        cause: io::Error,
    },
    Settlement {
        unsettled: Vec<&'static str>,
        cause: io::Error,
        earlier_swap: Option<(&'static str, io::Error)>,
    },
}

pub fn swap_staged(
    request: SwapRequest<'_>,
    settle: impl FnMut(&str, &StagedCandidate) -> io::Result<()>,
) -> SwapReport {
    swap_with(
        request,
        settle,
        |from, to| std::fs::rename(from, to),
        write_release_identity,
    )
}

fn swap_with(
    _request: SwapRequest<'_>,
    _settle: impl FnMut(&str, &StagedCandidate) -> io::Result<()>,
    _rename: impl FnMut(&Path, &Path) -> io::Result<()>,
    _write_receipt: impl FnMut(&Path, &str, &ReleaseIdentity) -> io::Result<()>,
) -> SwapReport {
    SwapReport::default()
}
