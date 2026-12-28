//! The daemon's side of the web chat hosts: one module for each provider.

pub mod claude;

mod context_route;
#[cfg(test)]
mod persona;

#[cfg(test)]
mod config;
#[cfg(test)]
mod stored;
#[cfg(test)]
mod tests;
