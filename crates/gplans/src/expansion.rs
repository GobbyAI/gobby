//! Dormant plan expansion compilation and validation.

mod contract;
mod model;
mod validation;

pub use contract::{ContractCompileInput, compile_contract_spec};
pub use model::normalize_model_spec;
pub use validation::{validate_applied_run, validate_compiled_spec};
