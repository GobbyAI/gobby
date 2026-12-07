//! Rule definitions and evaluation contracts for the Gobby daemon.

pub mod definitions;
pub mod event;
pub mod family;
pub mod matching;
pub mod normalize;
pub mod templates;

pub use family::RULES;
