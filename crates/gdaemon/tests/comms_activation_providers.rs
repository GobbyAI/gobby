//! A6 witnesses: Slack, Teams, Twilio, Discord and Telegram composed through the native owner.
//!
//! Every row composes `CommsActivation` with the isolated hub, a credential store seeded with
//! synthetic values only, `ProviderAdapters::for_loopback`, and the unmounted webhook router.
//! Every provider is a loopback fake; nothing reaches a real provider.

mod discord;
mod email_oauth;
pub(super) mod fixtures;
mod rate_limits;
mod slack;
mod sms;
mod teams;
mod telegram;
