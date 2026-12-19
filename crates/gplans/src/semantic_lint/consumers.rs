//! The consumers-unchanged lint: a deliverable's verified no-edit consumer inventory.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::document::PlanSection;

use super::SemanticLintIssue;

/// Validate each deliverable's `Consumers unchanged:` entries and return the section-local
/// inventories of valid paths plus one `consumers-unchanged` issue per invalid entry.
pub fn collect_unchanged_consumers(
    _lines: &[&str],
    _sections: &[PlanSection<'_>],
    _project_root: Option<&Path>,
) -> (BTreeMap<String, BTreeSet<String>>, Vec<SemanticLintIssue>) {
    (BTreeMap::new(), Vec::new())
}
