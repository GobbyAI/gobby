use gobby_terminals::control::Snapshot;
use gobby_terminals::frames::RenderEncoding;
use gobby_terminals::leases::{Backend, Requester, Viewer};
use gobby_terminals::repository::Terminal;
use gobby_terminals::write::BoxFuture;
use gobby_terminals::ws::{
    AttachFailure, CreateOutcome, CreateTerminal, EffectUnavailable, FrameStream, Locator,
    TerminalEffects, TerminalLease,
};

use super::*;
use crate::lifecycle::test_channel::ScriptedChannel;

struct UnusedEffects;

impl TerminalEffects for UnusedEffects {
    fn terminal(&self, _: Uuid) -> BoxFuture<'_, Result<Option<Terminal>, EffectUnavailable>> {
        panic!("focus refill uses the lease registry")
    }

    fn machine_owner(&self, _: Uuid) -> BoxFuture<'_, Result<Option<Uuid>, EffectUnavailable>> {
        panic!("focus refill reads no machine owner")
    }

    fn locate<'a>(&'a self, _: &'a Terminal) -> BoxFuture<'a, Result<Locator, AttachFailure>> {
        panic!("focus refill locates no host")
    }

    fn open<'a>(
        &'a self,
        _: &'a Locator,
        _: RenderEncoding,
    ) -> BoxFuture<'a, Result<Box<dyn FrameStream>, AttachFailure>> {
        panic!("focus refill opens no frame stream")
    }

    fn history<'a>(
        &'a self,
        _: &'a Terminal,
    ) -> BoxFuture<'a, Result<Snapshot, EffectUnavailable>> {
        panic!("focus refill reads no history")
    }

    fn create(&self, _: CreateTerminal) -> BoxFuture<'_, CreateOutcome> {
        panic!("focus refill creates no terminal")
    }

    fn kill<'a>(&'a self, _: &'a Terminal) -> BoxFuture<'a, Result<bool, String>> {
        panic!("focus refill kills no terminal")
    }
}

#[tokio::test]
async fn a_live_focus_is_resent_for_the_replacement_worker_generation() -> anyhow::Result<()> {
    let handle = Arc::new(TerminalHandle::default());
    handle.bind(TerminalLease::new(Arc::new(UnusedEffects)));
    let focus = TerminalFocus {
        handle,
        restored_sequence: AtomicU64::new(0),
    };
    let registry = focus.registry().expect("the terminal lease is bound");
    let terminal = Uuid::new_v4();
    let requester = Requester {
        connection: Uuid::new_v4(),
        caller: Uuid::new_v4(),
    };
    let attachment = registry
        .attach(terminal, requester, Viewer::Web, Backend::Native)
        .await?;
    registry.set_focus(attachment, requester, true).await?;

    for generation in [7, 8] {
        let mut session = WorkerSession::new(generation).expect("nonzero fixture generation");
        let reply = json!({
            "protocol_version": 1,
            "generation": generation,
            "operation_id": format!("{generation}:1"),
            "result": true,
        });
        let mut channel = ScriptedChannel::replying([Ok(serde_json::to_vec(&reply)?)]);
        focus
            .restore(&mut channel, &mut session)
            .await
            .expect("the worker acknowledged its complete focus set");
        assert_eq!(channel.requests.len(), 1);
        let request: Value = serde_json::from_slice(&channel.requests[0])?;
        assert_eq!(request["generation"], generation);
        assert_eq!(request["body"]["op"], OP);
        let params = &request["body"]["params"];
        assert_eq!(params["kind"], "snapshot");
        assert_eq!(params["epoch"], json!(registry.epoch()));
        assert_eq!(params["generation"], generation);
        assert_eq!(params["sequence"], 1);
        assert_eq!(params["focused_terminals"], json!([terminal]));
    }
    Ok(())
}
