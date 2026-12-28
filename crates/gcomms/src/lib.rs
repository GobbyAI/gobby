//! Workspace-private communications family: channels, messages and sends.
//!
//! The family is dormant by compiled default (Proxy). Under a `front_door.routes` Native
//! override it answers the message list from the hub pool; every other row stays with Python
//! until its route lands.

pub mod adapter;
pub mod answer_ledger;
pub mod attachment_send;
pub mod attachments;
pub mod channels;
pub mod commands;
pub mod decision_store;
pub mod discord;
mod discord_gateway;
pub mod email;
pub mod family;
mod http;
pub mod inbound;
pub mod inbound_access;
pub mod mcp;
pub mod message_chunks;
pub mod model;
pub mod outbound;
pub mod platform_http;
pub mod polling;
mod query;
pub mod rate_limiter;
pub mod responder;
pub mod retention;
pub mod runtime;
pub mod send;
pub mod slack;
pub mod sms;
pub mod store;
pub mod teams;
pub mod teams_webhook;
pub mod telegram_actions;
pub mod telegram_adapter;
mod telegram_attachments;
pub mod telegram_callbacks;
pub mod telegram_decisions;
mod telegram_edit;
pub mod telegram_fallback;
pub mod telegram_formatting;
pub mod telegram_http;
pub mod telegram_inbound;
pub mod telegram_link_previews;
pub mod telegram_press;
pub mod telegram_proxy;
pub mod telegram_questions;
mod telegram_stickers;
pub mod threads;
pub mod webhook;
pub mod webhook_ingress;
