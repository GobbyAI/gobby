#[path = "acp_clients_wire/acp.rs"]
mod acp;
#[cfg(unix)]
#[path = "acp_clients_wire/claude.rs"]
mod claude;
#[cfg(unix)]
#[path = "acp_clients_wire/claude_version.rs"]
mod claude_version;
#[cfg(unix)]
#[path = "acp_clients_wire/codex.rs"]
mod codex;
#[path = "acp_clients_wire/fixtures.rs"]
mod fixtures;
#[path = "acp_clients_wire/protocol.rs"]
mod protocol;
#[path = "acp_clients_wire/provider_contracts.rs"]
mod provider_contracts;
#[cfg(unix)]
#[path = "acp_clients_wire/supervision.rs"]
mod supervision;
#[path = "acp_clients_wire/terminal.rs"]
mod terminal;

#[path = "acp_clients_wire/agy_receipts.rs"]
mod agy_receipts;
