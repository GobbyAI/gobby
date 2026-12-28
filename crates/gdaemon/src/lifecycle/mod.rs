//! Native runtime ownership and backend lifecycle capabilities.

pub mod cron_guard;

pub mod pid_file;

pub(crate) mod no_worker;
pub mod ownership;

pub mod recovery;

pub mod reexec;

pub mod service_inventory;

pub mod shutdown_intent;

pub mod stop;

pub mod worker_channel;

pub mod worker_exchange;

pub mod worker_handshake;

pub mod worker_ops;

pub mod worker_queue;

#[cfg(test)]
pub(crate) mod test_channel;

#[cfg(any(unix, windows))]
pub mod backend;
pub mod services;
#[cfg(any(unix, windows))]
pub mod start_proof;
pub mod worker_phases;
