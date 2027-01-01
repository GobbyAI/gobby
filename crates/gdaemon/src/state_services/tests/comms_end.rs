//! The native communications owner among a lease's services: it ends first, and its time is not
//! taken from the services after it.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use gobby_agents::messaging::{Message, WakeDispatcher, WakeOutcome};
use gobby_comms::adapter::{
    AdapterCall, ChannelAdapter, FetchedAttachment, InboundAttachment, InboundDelivery,
    InboundMessage, OutboundAttachment, OutboundMessage, SecretLookup,
};
use gobby_comms::model::ChannelConfig;
use gobby_comms::runtime::AdapterFactory;
use gobby_core::domain_error::DomainError;
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::postgres_pool::PoolSettings;
use gobby_core::route_family::BoxFut;
use gobby_runtime::secrets::SecretStore;

use super::*;
use crate::comms_activation::{CommsActions, CommsActivation, NativeCommsInputs};
use crate::lifecycle::backend::{BackendConfig, SupervisorExit};
use crate::lifecycle::pid_file::{Role, claim_pid_file};
use crate::lifecycle::stop::budget::TEARDOWN_END;
use crate::lifecycle::worker_handshake::RunnerMode;

/// A connected channel whose disconnect never ends.
#[derive(Default)]
struct StuckChannel(AtomicBool);

impl ChannelAdapter for StuckChannel {
    fn supports_webhooks(&self) -> bool {
        false
    }

    fn supports_polling(&self) -> bool {
        false
    }

    fn connect<'a>(&'a self, _: &'a ChannelConfig, _: &'a dyn SecretLookup) -> AdapterCall<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn disconnect(&self) -> AdapterCall<'_, ()> {
        self.0.store(true, Ordering::SeqCst);
        Box::pin(std::future::pending())
    }

    fn inbound<'a>(&'a self, _: InboundDelivery<'a>) -> AdapterCall<'a, Vec<InboundMessage>> {
        panic!("the fixture receives nothing")
    }

    fn acknowledge<'a>(&'a self, _: &'a [InboundMessage]) -> AdapterCall<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn outbound<'a>(&'a self, _: &'a OutboundMessage) -> AdapterCall<'a, Option<String>> {
        panic!("the fixture sends nothing")
    }

    fn send_attachment<'a>(
        &'a self,
        _: &'a OutboundMessage,
        _: &'a OutboundAttachment,
        _: &'a [u8],
    ) -> AdapterCall<'a, Option<String>> {
        panic!("the fixture sends nothing")
    }

    fn fetch_attachment<'a>(
        &'a self,
        _: &'a InboundAttachment,
        _: &'a Path,
        _: u64,
    ) -> AdapterCall<'a, FetchedAttachment> {
        panic!("the fixture receives nothing")
    }
}

struct OneChannel(Arc<StuckChannel>);

impl AdapterFactory for OneChannel {
    fn adapter(&self, _: &str) -> Option<Arc<dyn ChannelAdapter>> {
        Some(self.0.clone())
    }
}

struct NoWakes;

impl WakeDispatcher for NoWakes {
    fn dispatch<'a>(
        &'a self,
        _: &'a [Message],
    ) -> BoxFut<'a, Result<Vec<WakeOutcome>, DomainError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// An owner started over a hub that answers nothing, with one connected [`StuckChannel`].
pub(crate) struct StuckOwner {
    channel: Arc<StuckChannel>,
    _home: tempfile::TempDir,
}

impl StuckOwner {
    pub(crate) async fn start() -> Result<(Self, CommsLease)> {
        let home = tempfile::tempdir()?;
        let root = home.path().canonicalize()?;
        // The owner takes only a private attachment folder.
        std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
            .create(root.join("comms_attachments"))?;
        let pool = Arc::new(Pool::build(
            "postgresql://fixture@127.0.0.1:1/fixture",
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-comms-end-test".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )?);
        let fence = WriteFence::new("comms-end-fixture", 1);
        pool.rebind_fence(fence.clone());
        let (_, config) = config_channel(ConfigEpoch::unpublished());
        let channel = Arc::new(StuckChannel::default());
        let inputs = NativeCommsInputs {
            pool: pool.clone(),
            machine_id: Uuid::new_v4(),
            adapters: Arc::new(OneChannel(channel.clone())),
            secrets: Arc::new(SecretStore::new(pool, root.clone())),
            actions: CommsActions::Native(Arc::new(NoWakes)),
        };
        let activation = CommsActivation::compose(true, &root, config, inputs)
            .map_err(|error| anyhow::anyhow!("compose the owner: {error}"))?
            .context("the native owner is enabled")?;
        let activation = Arc::new(activation);
        let mut stops = activation.runtime().stops();
        let lease = CommsLease::start(activation.clone(), fence);
        // The start first ends what an earlier lease left, and then finds no hub.
        let _ = tokio::time::timeout(Duration::from_secs(5), stops.changed()).await;
        let config = ChannelConfig {
            id: Uuid::new_v4(),
            name: "stuck".into(),
            channel_type: "slack".into(),
            enabled: true,
            config_json: Default::default(),
            webhook_secret: None,
        };
        activation.runtime().activate(&config).await?;
        let owner = Self {
            channel,
            _home: home,
        };
        Ok((owner, lease))
    }

    pub(crate) fn disconnects(&self) -> bool {
        self.channel.0.load(Ordering::SeqCst)
    }
}

/// `services` with `comms` among them.
pub(crate) fn with_comms(comms: CommsLease, services: ActiveServices) -> ActiveServices {
    ActiveServices {
        comms: Some(comms),
        ..services
    }
}

#[tokio::test(start_paused = true)]
async fn the_owner_ends_first_and_the_services_after_it_keep_their_allocation() -> Result<()> {
    let long = TEARDOWN_END - T4_SERVICES;
    let short = Duration::from_millis(300);
    for left in [long, short] {
        let home = tempfile::tempdir()?;
        let claim =
            claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?.context("test claim")?;
        let config = BackendConfig::from_command_json(home.path(), None)?;
        let supervisor =
            BackendSupervisor::with_runner(None, claim, config, RunnerMode::Rust).without_child();
        let (owner, comms) = StuckOwner::start().await?;
        let owner = Arc::new(owner);

        let (retention_stop, mut stopping) = watch::channel(false);
        let ended_first = Arc::new(Mutex::new(None));
        let (seen, stuck) = (ended_first.clone(), owner.clone());
        let retention = tokio::spawn(async move {
            let _ = stopping.wait_for(|stopping| *stopping).await;
            *seen.lock().unwrap() = Some(stuck.disconnects());
            std::future::pending::<()>().await;
        });
        let active = ActiveServices {
            retention_stop,
            ..with_comms(comms, services(None, Some(retention)))
        };

        let start = Instant::now();
        let control = supervisor.stop_control();
        control.commit_signal(start + left + T4_SERVICES - TEARDOWN_END);
        end_services(
            Some(active),
            &supervisor,
            LeaseEnd::Ended,
            false,
            None,
            None,
        )
        .await?;
        let took = start.elapsed();
        assert_eq!(
            *ended_first.lock().unwrap(),
            Some(true),
            "{left:?}: the channels end before the other services"
        );
        // Whatever the owner used is added to the allocation, up to the stop's own end.
        assert!(took > T4_SERVICES + short / 2, "{left:?}: took {took:?}");
        let latest = left.min(FAMILY_STOP_BUDGET) + T4_SERVICES + T4_TOLERANCE;
        assert!(took <= latest, "{left:?}: took {took:?}");
    }
    Ok(())
}

#[test]
fn only_an_exit_that_gives_the_lease_away_keeps_it_from_recording() {
    for (outcome, end) in [
        (Ok(SupervisorExit::LeaseLost), LeaseEnd::Lost),
        (Ok(SupervisorExit::Standby), LeaseEnd::Lost),
        (Ok(SupervisorExit::RestartTerminals), LeaseEnd::Kept),
        (Ok(SupervisorExit::Stopped), LeaseEnd::Ended),
        (Ok(SupervisorExit::StopTerminals), LeaseEnd::Ended),
        (Ok(SupervisorExit::Refused), LeaseEnd::Ended),
        (Err(anyhow::anyhow!("synthetic failure")), LeaseEnd::Ended),
    ] {
        assert_eq!(LeaseEnd::of(&outcome), end, "{outcome:?}");
    }
}
