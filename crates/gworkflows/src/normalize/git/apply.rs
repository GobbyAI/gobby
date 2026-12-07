//! Git apply options, checkout proof, and patch targets.

use crate::normalize::segments::{SegmentKind, ShellSegmentMetadata};
use crate::seams::{CheckoutReads, NodeCheckoutBackend};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApplyRewriteScope {
    Granted,
    Denied,
}

pub(crate) fn git_apply_options(_arguments: &[String]) -> Option<(BTreeSet<String>, Vec<String>)> {
    None
}

pub(crate) fn is_literal(_word: &str) -> bool {
    false
}

pub(crate) fn may_become_option(_word: &str) -> bool {
    false
}

pub(crate) fn safe_path(_path: &str) -> Option<String> {
    None
}

pub(crate) fn same_sides(_header: &str) -> Option<String> {
    None
}

pub(crate) fn strip_prefix(_path: &str) -> Option<String> {
    None
}

pub(crate) fn patch_targets_from_text(_text: &str) -> Option<BTreeSet<String>> {
    None
}

pub(crate) fn validated_patch_text<B: NodeCheckoutBackend>(
    _operands: &[String],
    _arguments: &[String],
    _git_cwd: Option<&str>,
    _root: Option<&Path>,
    _scope: ApplyRewriteScope,
    _reads: &CheckoutReads<'_, B>,
) -> Option<(String, PathBuf)> {
    None
}

pub(crate) fn classify_git_apply<B: NodeCheckoutBackend>(
    _arguments: &[String],
    _unknown_selector: bool,
    _git_cwd: Option<&str>,
    _root: Option<&Path>,
    _scope: ApplyRewriteScope,
    _reads: &CheckoutReads<'_, B>,
) -> ShellSegmentMetadata {
    let mut metadata = ShellSegmentMetadata::new(SegmentKind::Write);
    metadata.repo_mutation = true;
    metadata
}
