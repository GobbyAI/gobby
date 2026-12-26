//! Dormant plan expansion compilation and validation.

mod contract;
mod validation;

pub use contract::{ContractCompileInput, compile_contract_spec};
pub use validation::{validate_applied_run, validate_compiled_spec};
