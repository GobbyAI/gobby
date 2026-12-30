//! Webhook ingress bound to the generation each request captured.
//!
//! Ingress selects a channel once per request, through [`IngressView`]. The capture is one
//! generation's config, adapter and gate, read in one section. Each credential reference
//! in the captured config names that generation's admitted value, which only
//! [`GenerationSecrets`] resolves, and the per-request [`Admitting`] adapter takes the
//! generation's gate before any sink write and holds it through the acknowledgment.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use axum::Router;
use gobby_comms::adapter::{
    AdapterCall, AdapterError, ChannelAdapter, FetchedAttachment, InboundAttachment,
    InboundDelivery, InboundMessage, OutboundAttachment, OutboundMessage, SecretLookup,
};
use gobby_comms::model::ChannelConfig;
use gobby_comms::polling::InboundSink;
use gobby_comms::runtime::{ActiveChannel, ActiveChannels, Admission, ChannelRuntime, Gate};
use gobby_comms::teams_webhook::TeamsKeySource;
use gobby_comms::telegram_decisions::{EditError, StoredEdit};
use gobby_comms::webhook_ingress::{VerifiedTeamsDelivery, WebhookIngress, webhook_router};
use gobby_core::family::ConfigEpoch;
use gobby_core::route_family::BoxFut;
use tokio::sync::watch;

use super::CommsActivation;
use super::providers::{Instance, ProviderAdapters};

const RETIRED: &str = "channel generation retired";

/// The provider webhook router over `activation`, delivering admitted requests to `sink`,
/// with the given Teams key source and clock. The daemon passes the composed real sink.
/// `providers` must be the activation's factory: a channel it did not build is not active.
pub fn compose_ingress(
    activation: &CommsActivation,
    providers: &Arc<ProviderAdapters>,
    sink: Arc<dyn InboundSink>,
    config: watch::Receiver<ConfigEpoch>,
    keys: Arc<dyn TeamsKeySource>,
    clock: fn() -> SystemTime,
) -> Router {
    let view = IngressView {
        runtime: activation.runtime().clone(),
        providers: Arc::clone(providers),
    };
    let secrets = GenerationSecrets(Arc::clone(providers));
    let ingress = WebhookIngress::new(Arc::new(view), sink, Arc::new(secrets), keys, clock);
    webhook_router(Some(Arc::new(ingress)), config)
}

/// Exposes only A6 provider generations, each with its admitted overlay. Telegram and any
/// adapter another factory built answer `None`.
struct IngressView {
    runtime: ChannelRuntime,
    providers: Arc<ProviderAdapters>,
}

impl ActiveChannels for IngressView {
    fn active_channel(&self, name: &str) -> Option<ActiveChannel> {
        let (active, gate) = self.runtime.admitting_channel(name)?;
        let instance = self.providers.instance_of(active.adapter.as_ref())?;
        Some(ActiveChannel {
            config: instance.overlay(&active.config),
            adapter: Arc::new(Admitting {
                instance,
                gate,
                held: Mutex::default(),
            }),
        })
    }

    /// Read only by the Teams duplicate-identity check, which needs configs alone. Each
    /// entry is a full capture, so no bare `Instance` ever reaches ingress.
    fn active_channels(&self) -> Vec<ActiveChannel> {
        let active = self.runtime.active_channels().into_iter();
        active
            .filter_map(|active| self.active_channel(&active.config.name))
            .collect()
    }
}

/// The only lookup ingress gets: `generation/<serial>/<key>` answers the value that live
/// generation admitted for that setting. A store name never resolves here.
struct GenerationSecrets(Arc<ProviderAdapters>);

impl SecretLookup for GenerationSecrets {
    fn resolve(&self, name: &str) -> Option<String> {
        let (serial, key) = name.strip_prefix("generation/")?.split_once('/')?;
        self.0.by_serial(serial.parse().ok()?)?.value(key)
    }
}

/// One request's adapter: parsing admits through the captured generation's gate, and the
/// admission is held until `deliver` drops this adapter, after storage and acknowledgment.
struct Admitting {
    instance: Arc<Instance>,
    gate: Arc<Gate>,
    held: Mutex<Option<Admission>>,
}

impl Admitting {
    /// Refuses a retired generation with fixed text: `deliver` answers 500 with no write.
    fn admit(&self) -> Result<(), AdapterError> {
        let admission = self.gate.admit();
        let admission = admission.ok_or_else(|| AdapterError::Transient(RETIRED.into()))?;
        *self.held.lock().unwrap_or_else(PoisonError::into_inner) = Some(admission);
        Ok(())
    }
}

impl ChannelAdapter for Admitting {
    fn supports_webhooks(&self) -> bool {
        self.instance.supports_webhooks()
    }

    fn supports_polling(&self) -> bool {
        self.instance.supports_polling()
    }

    fn connect<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        secrets: &'a dyn SecretLookup,
    ) -> AdapterCall<'a, ()> {
        self.instance.connect(channel, secrets)
    }

    fn disconnect(&self) -> AdapterCall<'_, ()> {
        self.instance.disconnect()
    }

    fn inbound<'a>(
        &'a self,
        delivery: InboundDelivery<'a>,
    ) -> AdapterCall<'a, Vec<InboundMessage>> {
        match self.admit() {
            Ok(()) => self.instance.inbound(delivery),
            Err(refused) => Box::pin(async move { Err(refused) }),
        }
    }

    fn inbound_verified_teams<'a>(
        &'a self,
        delivery: VerifiedTeamsDelivery<'a>,
    ) -> AdapterCall<'a, Vec<InboundMessage>> {
        Box::pin(async move {
            // Queue verified observations before admitting them. Retirement can refuse queued
            // work, and admitted writes complete in order before the next one starts.
            let _observation = self.instance.teams_observations.lock().await;
            self.admit()?;
            self.instance.inbound_verified_teams(delivery).await
        })
    }

    fn acknowledge<'a>(&'a self, stored: &'a [InboundMessage]) -> AdapterCall<'a, ()> {
        self.instance.acknowledge(stored)
    }

    fn outbound<'a>(&'a self, message: &'a OutboundMessage) -> AdapterCall<'a, Option<String>> {
        self.instance.outbound(message)
    }

    fn edit_stored<'a>(&'a self, edit: StoredEdit<'a>) -> BoxFut<'a, Result<(), EditError>> {
        self.instance.edit_stored(edit)
    }

    fn send_attachment<'a>(
        &'a self,
        message: &'a OutboundMessage,
        attachment: &'a OutboundAttachment,
        bytes: &'a [u8],
    ) -> AdapterCall<'a, Option<String>> {
        self.instance.send_attachment(message, attachment, bytes)
    }

    fn fetch_attachment<'a>(
        &'a self,
        attachment: &'a InboundAttachment,
        into: &'a Path,
        max_bytes: u64,
    ) -> AdapterCall<'a, FetchedAttachment> {
        self.instance.fetch_attachment(attachment, into, max_bytes)
    }
}
