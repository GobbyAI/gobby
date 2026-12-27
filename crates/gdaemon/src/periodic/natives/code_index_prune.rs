use std::time::Duration;

use gobby_codeindex::jobs::{native as code_index, prune};

use super::{Cadence, GroupSpec, NativeContext, NativeEntry, code_index_group};

pub(super) const ENTRY: NativeEntry = NativeEntry::generation(
    prune::STEP,
    prune::STEP,
    Some(code_index::FAMILY),
    true,
    group,
    prune::prune_step,
)
.cut(code_index::CUT, cut_active);

fn cut_active(id: &str, context: &NativeContext<'_>) -> bool {
    code_index::cut_active(id, context)
        && context
            .native_families
            .is_some_and(|families| families.contains("cron"))
}

fn group() -> GroupSpec {
    let mut group = code_index_group(prune::STEP, prune::STEP, true);
    let hour = Duration::from_secs(3600);
    group.cadence = Cadence {
        first_run: hour,
        next: hour,
    };
    group
}
