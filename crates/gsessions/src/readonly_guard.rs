//! Classification for the dormant read-only query tool.

#[derive(Debug, PartialEq, Eq)]
pub enum StatementDecision {
    Allowed,
    Refused(&'static str),
}

pub fn classify_statement(_sql: &str) -> Option<StatementDecision> {
    None
}
