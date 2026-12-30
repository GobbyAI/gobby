//! The daemon's side of the web chat hosts: one module for each provider.

pub mod claude;
pub mod observe;
pub mod runtime;
pub mod session_create;

mod context_route;
mod persona;

mod config;
mod stored;
#[cfg(test)]
mod tests;
