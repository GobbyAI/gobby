//! Session delivery orchestration.

pub mod activation;
pub mod coordinator;
pub mod lookup;
pub mod managed;
pub mod preparation;
pub mod refs;

#[cfg(test)]
mod terminal_context;
#[cfg(test)]
mod test_support;
