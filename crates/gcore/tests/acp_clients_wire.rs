#[path = "acp_clients_wire/acp.rs"]
mod acp;
#[cfg(unix)]
#[path = "acp_clients_wire/claude.rs"]
mod claude;
#[path = "acp_clients_wire/fixtures.rs"]
mod fixtures;
#[path = "acp_clients_wire/protocol.rs"]
mod protocol;
#[path = "acp_clients_wire/provider_contracts.rs"]
mod provider_contracts;
#[cfg(unix)]
#[path = "acp_clients_wire/supervision.rs"]
mod supervision;
