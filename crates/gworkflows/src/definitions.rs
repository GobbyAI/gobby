//! The stored rule-definition contract.

mod body;

pub use body::{BodyValidationError, RuleDefinitionBody};

#[cfg(test)]
#[path = "definitions/tests.rs"]
mod tests;
