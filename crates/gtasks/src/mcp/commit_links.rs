//! The dormant MCP binding for the commit-link tools: `link_commit`, `unlink_commit` and
//! `auto_link_commits` over [`crate::commits`].

use std::sync::Arc;

use gobby_core::postgres_pool::Pool;

use super::Fragment;

pub(super) fn fragments(_pool: Arc<Pool>, _current_machine: String) -> Vec<Fragment> {
    Vec::new()
}
