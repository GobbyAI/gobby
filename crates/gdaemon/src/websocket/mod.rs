//! Native WebSocket transport.
//!
//! `subscriptions` and `broker` have no listener, auth, database, or process
//! dependency: sockets arrive from the caller as sinks, so each can be
//! replayed against the shared Python corpus and in-memory writers.
//! `transport` terminates public WebSockets. The default relays over a Python
//! leg, with a worker-independent driver ready for native admission. `publish`
//! serves the private bind and publish endpoints for the authenticated backend.

pub mod broker;
mod connection;
mod dispatch;
pub mod publish;
pub mod registry;
mod scheduler;
pub mod subscriptions;
pub mod transport;
mod transport_support;

#[cfg(test)]
mod connection_tests;
