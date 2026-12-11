//! Lifecycle and transport integration suite for `gobby-daemon`.

#[path = "common/mod.rs"]
mod common;

#[cfg(unix)]
use common::admission_local;
use common::fixture_database;
use common::front_door as front_door_fixture;
use common::mcp_runtime;
use common::native_ws_transport as native_ws_fixture;
use common::seam_ws as seam_ws_fixture;

pub mod node_support {
    pub mod fake_hub;
    pub mod node_home;
    pub use node_home::NodeHome;
}

#[path = "family_lifecycle.rs"]
mod family_lifecycle;

#[path = "family_seam.rs"]
mod family_seam;

#[path = "front_door.rs"]
mod front_door;

#[path = "lease.rs"]
mod lease;

#[path = "lifecycle.rs"]
mod lifecycle;

#[path = "native_ws_transport.rs"]
mod native_ws_transport;

mod terminal_family_inventory;
mod terminal_family_writes;
mod terminal_family_ws;

#[path = "ws_broker.rs"]
mod ws_broker;

#[path = "seam_ws.rs"]
mod seam_ws;
