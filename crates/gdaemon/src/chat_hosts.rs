//! The daemon's side of the web chat hosts: one module for each provider.

pub mod claude;

#[cfg(test)]
mod config;
#[cfg(test)]
mod stored;
#[cfg(test)]
mod tests;
