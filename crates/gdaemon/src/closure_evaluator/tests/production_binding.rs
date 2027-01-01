use std::collections::BTreeMap;
use std::future::Future;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use anyhow::Result;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{ConfigEpoch, Extensions};
use gobby_ingress::family::{HOOKS_FAMILY, HooksFamily};
use gobby_tasks::closure::{ClosureDecision, ClosureEvaluatorPort};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, watch};

use crate::family_start::{ConfigEpochSource, PrepareInputs, prepare};
use crate::front_door::FrontDoorState;
use crate::lifecycle::worker_channel::{attach, read_frame};
use crate::lifecycle::worker_exchange::{ExchangeDriver, StopFlag};
use crate::lifecycle::worker_handshake::{WORKER_PROTOCOL_VERSION, WorkerSession};
use crate::lifecycle::worker_ops::{WorkerOpClient, WorkerOps};
use crate::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};

use super::{agent, decision, rules, snapshot};

struct Unpublished;

impl ConfigEpochSource for Unpublished {
    fn read(&self) -> Pin<Box<dyn Future<Output = Result<ConfigEpoch>> + Send + '_>> {
        Box::pin(async { Ok(ConfigEpoch::unpublished()) })
    }
}

static HOOKS: HooksFamily<FrontDoorState> = HooksFamily::new(|state| state.context.as_ref());

async fn worker_answers(mut socket: tokio::net::UnixStream) -> Result<Value> {
    let frame = read_frame(&mut socket, 128 * 1024)
        .await
        .map_err(|_| anyhow::anyhow!("read closure worker request frame"))?;
    let request: Value = serde_json::from_slice(&frame)?;
    let body = serde_json::to_vec(&json!({
        "protocol_version": WORKER_PROTOCOL_VERSION,
        "generation": request["generation"],
        "operation_id": request["operation_id"],
        "result": decision(false, &["second blocker", "first blocker"]),
    }))?;
    socket.write_u32(u32::try_from(body.len())?).await?;
    socket.write_all(&body).await?;
    Ok(request)
}

fn inputs(backend: RouteBackend, extensions: Extensions, home: &Path) -> PrepareInputs {
    PrepareInputs {
        serve_pool: None,
        home: home.to_path_buf(),
        routes: BTreeMap::from([(HOOKS_FAMILY.to_owned(), backend)]),
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
        backend: None,
        lease: None,
        epoch_source: Arc::new(Unpublished),
        cpu_count: 4,
        families: vec![&HOOKS],
        extensions,
        startup: None,
    }
}

async fn exercise(backend: RouteBackend) -> Result<()> {
    let session = WorkerSession::new(1).expect("nonzero synthetic generation");
    let spawn = attach(session)?;
    let [socket, _credential]: [OwnedFd; 2] = spawn
        .child_fds
        .try_into()
        .expect("worker socket and credential descriptors");
    let socket = std::os::unix::net::UnixStream::from(socket);
    socket.set_nonblocking(true)?;
    let socket = tokio::net::UnixStream::from_std(socket)?;
    let (retire, _retires) = mpsc::unbounded_channel();
    let (driver, client) = ExchangeDriver::spawn(
        spawn.attachment.link,
        spawn.attachment.session,
        retire.clone(),
    );
    let client = WorkerOpClient::new(client, driver.generation(), StopFlag::new(), retire);
    let (_sender, receiver) = watch::channel(Some(client));
    let mut extensions = Extensions::new();
    extensions.insert(WorkerOps::new(receiver));
    let home = tempfile::tempdir()?;

    let started = prepare(inputs(backend, extensions, home.path()))
        .await
        .map_err(|error| anyhow::anyhow!("starting worker closure test families: {error:?}"))?;
    let evaluator = started
        .ctx
        .extension::<ClosureEvaluatorPort>()
        .unwrap_or_else(|| panic!("hooks {backend:?}: production closure evaluator is unbound"));
    let snapshot = snapshot();
    let agent = agent();
    let rules = rules();
    let (reply, request) = tokio::try_join!(
        async { Ok::<_, anyhow::Error>(evaluator.0.evaluate(&snapshot, &agent, &rules).await?) },
        async { tokio::time::timeout(super::EVALUATION_BOUND, worker_answers(socket)).await? },
    )?;
    assert_eq!(
        reply,
        ClosureDecision {
            allowed: false,
            blockers: vec!["second blocker".to_owned(), "first blocker".to_owned()],
            policy_revision: "synthetic-policy-revision".to_owned(),
            snapshot_revision: "synthetic-snapshot-revision".to_owned(),
        }
    );
    assert_eq!(request["body"]["op"], super::super::CLOSURE_POLICY_OP);
    assert_eq!(
        request["body"]["params"],
        json!({ "snapshot": snapshot, "agent": agent, "rules": rules })
    );
    Ok(())
}

#[tokio::test]
async fn production_task_close_binding_uses_worker_for_proxy() -> Result<()> {
    exercise(RouteBackend::Proxy).await
}

#[tokio::test]
async fn production_task_close_binding_uses_worker_for_compare() -> Result<()> {
    exercise(RouteBackend::Compare).await
}

/// No worker is attached, so a call of the worker op fails instead of deciding.
#[tokio::test]
async fn production_task_close_binding_decides_without_the_worker_for_native() -> Result<()> {
    let ops: WorkerOps = WorkerOps::new(watch::channel(None).1);
    let mut extensions = Extensions::new();
    extensions.insert(ops);
    let home = tempfile::tempdir()?;
    let started = prepare(inputs(RouteBackend::Native, extensions, home.path()))
        .await
        .map_err(|error| anyhow::anyhow!("starting native closure test families: {error:?}"))?;
    let evaluator = started
        .ctx
        .extension::<ClosureEvaluatorPort>()
        .expect("hooks native: production closure evaluator is unbound");
    let decision = evaluator
        .0
        .evaluate(&snapshot(), &agent(), &rules())
        .await?;
    assert!(!decision.allowed);
    assert_eq!(decision.blockers, ["synthetic reason"]);
    Ok(())
}
