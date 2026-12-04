//! Web UI serving: the settings every UI path reads, and the HTTP proxy and the HMR socket of
//! the dev server.

pub mod config;
pub mod dev_proxy;
pub mod hmr;

#[cfg(test)]
mod tests;
