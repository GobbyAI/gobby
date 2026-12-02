//! Rule registry publication and delivery disposition migration.

use std::path::Path;

use gobby_core::postgres_pool::Pool;

pub struct RuleFile<'a> {
    pub relative_path: &'a Path,
    pub text: &'a str,
    pub project_id: Option<&'a str>,
}

pub struct RuleScan<'a> {
    pub files: &'a [RuleFile<'a>],
    pub tag: &'a str,
    pub project_id: Option<&'a str>,
    pub authoritative: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct RuleSyncReport {
    pub synced: usize,
    pub updated: usize,
    pub skipped: usize,
    pub orphaned: usize,
    pub disposition_updated: usize,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct DispositionReport {
    pub updated: usize,
    pub skipped: usize,
    pub errors: Vec<String>,
}

pub async fn sync_bundled_rules(_pool: &Pool, _scan: RuleScan<'_>) -> RuleSyncReport {
    RuleSyncReport::default()
}

pub async fn migrate_rule_delivery_dispositions(_pool: &Pool) -> DispositionReport {
    DispositionReport::default()
}
