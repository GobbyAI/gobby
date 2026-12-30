//! Native WebSocket transport.
//!
//! `subscriptions` and `broker` have no listener, auth, database, or process
//! dependency: sockets arrive from the caller as sinks, so each can be
//! replayed against the shared Python corpus and in-memory writers.
//! `transport` terminates public WebSockets. The default relays over a Python
//! leg. The worker-independent form applies Python's entry semantics through
//! `admission` and drives the socket with no leg. `publish` serves the private
//! bind and publish endpoints for the authenticated backend.

mod admission;
pub mod broker;
mod connection;
mod dispatch;
pub(crate) mod lifetime;
pub mod publish;
mod queue_budget;
pub mod registry;
mod scheduler;
pub mod subscriptions;
pub mod transport;
pub(crate) mod transport_support;

pub(crate) use dispatch::BROWSER_REFUSED;

#[cfg(test)]
mod connection_tests;
#[cfg(test)]
mod tool_call_tests;
