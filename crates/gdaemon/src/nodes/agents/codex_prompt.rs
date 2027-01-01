//! Codex prompt delivery. Codex cancels MCP startup when a first turn begins, so the daemon types
//! the prompt once the composer renders instead of putting it on argv. The wait and the order
//! are the same on every machine; a [`Seat`] says how one machine reads and types.
use super::NodeAgents;
use crate::{
    node_commands::{CONTRACT_VERSION, SpawnPayload},
    nodes::hooks::drain,
    state::NodeServices,
};
use anyhow::{Context, bail};
use gobby_terminals::control::{ControlError, Inventory, WriteKind, WriteRequest};
use serde_json::json;
use std::{
    future::Future,
    io,
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::time::{Instant, sleep, sleep_until, timeout, timeout_at};

const COMPOSER: &str = "›";
const POLL: Duration = Duration::from_secs(1);
const SETTLE: Duration = Duration::from_secs(1);
pub(crate) const ENTER_DELAY: Duration = Duration::from_secs(3);
/// Budget for the composer to render before delivery gives up.
const DEADLINE: Duration = Duration::from_secs(105);
const PROBE_DEADLINE: Duration = Duration::from_secs(5);
const REPORT_DEADLINE: Duration = Duration::from_secs(10);
const FAILURE: &str = "/api/nodes/runs/prompt-delivery-failure";
pub(crate) const PANE_LINES: usize = 40;
const PANE_BYTES: usize = 262_144;

/// How delivery ended before the prompt was fully typed.
pub(crate) enum Stop {
    /// The run ended or belongs to another owner, who settles its outcome.
    Cancelled,
    /// A write may have landed, so the prompt is not retried and no failure is posted.
    Indeterminate(String),
    Failed {
        code: &'static str,
        detail: String,
    },
}

pub(crate) enum Liveness {
    Live,
    /// With the terminal's final text, when the host still had one.
    Exited(Option<String>),
    Unknown,
}

/// The terminal of one launch, as the machine that runs it reads and types it.
pub(crate) trait Seat: Sync {
    fn run_id(&self) -> String;
    fn terminal_id(&self) -> String;
    /// Whether delivery has nothing left to do. `None` when that cannot be read.
    fn ended(&self) -> impl Future<Output = Option<bool>> + Send;
    /// The text on screen. `None` when it cannot be read.
    fn pane(&self, deadline: Instant) -> impl Future<Output = Option<String>> + Send;
    fn liveness(&self, deadline: Instant) -> impl Future<Output = Liveness> + Send;
    /// Type the prompt, wait [`ENTER_DELAY`], then press Enter.
    fn type_prompt(&self) -> impl Future<Output = Result<(), Stop>> + Send;
    /// `pane` is raw and was read before anything was typed.
    fn report(
        &self,
        code: &'static str,
        detail: &str,
        pane: &str,
    ) -> impl Future<Output = ()> + Send;
}

#[derive(Default)]
struct Probe {
    captures: u64,
    snapshot_errors: u64,
    liveness_errors: u64,
    /// The last snapshot with text. A failure report gets it raw.
    pane: String,
}

/// The prompt that must be typed after this launch.
pub(crate) fn typed_prompt(payload: &SpawnPayload) -> Option<String> {
    (payload.provider == "codex" && !payload.prompt.is_empty()).then(|| payload.prompt.clone())
}

/// Wait for the composer, type the prompt once and report a failure.
pub(crate) async fn run(seat: &impl Seat) {
    let mut probe = Probe::default();
    let typed = match wait_for_composer(seat, &mut probe).await {
        Ok(()) => {
            sleep(SETTLE).await;
            seat.type_prompt().await
        }
        Err(stop) => Err(stop),
    };
    match typed {
        Ok(()) | Err(Stop::Cancelled) => {}
        Err(Stop::Indeterminate(error)) => {
            tracing::warn!(
                target: "gobby.nodes.agents",
                "codex prompt {}: write outcome unknown, not retried: {error}",
                seat.run_id()
            );
        }
        Err(Stop::Failed { code, detail }) => {
            if seat.ended().await != Some(true) {
                seat.report(code, &detail, &probe.pane).await;
            }
        }
    }
}

async fn wait_for_composer(seat: &impl Seat, probe: &mut Probe) -> Result<(), Stop> {
    let deadline = Instant::now() + DEADLINE;
    // Polls stay on one cadence from the start. A late probe re-anchors the cadence instead of
    // replaying every missed slot.
    let mut slot = Instant::now();
    loop {
        if seat.ended().await == Some(true) {
            return Err(Stop::Cancelled);
        }
        if Instant::now() >= deadline {
            let detail = format!(
                "captures={} snapshot_errors={} liveness_errors={}",
                probe.captures, probe.snapshot_errors, probe.liveness_errors
            );
            return Err(Stop::Failed {
                code: "codex_composer_not_ready",
                detail,
            });
        }
        match seat.pane(deadline).await {
            Some(text) => {
                probe.captures += 1;
                // A marker that arrives after the budget is not accepted.
                let ready = text.contains(COMPOSER) && Instant::now() < deadline;
                if !text.is_empty() {
                    probe.pane = text;
                }
                if ready {
                    return Ok(());
                }
            }
            None => probe.snapshot_errors += 1,
        }
        match seat.liveness(deadline).await {
            Liveness::Exited(last) => {
                // The final text carries the process's own output into the failure report.
                if let Some(text) = last.filter(|text| !text.is_empty()) {
                    probe.pane = text;
                }
                return Err(Stop::Failed {
                    code: "codex_terminal_exited_before_composer",
                    detail: format!("terminal {} left the host inventory", seat.terminal_id()),
                });
            }
            Liveness::Live => {}
            Liveness::Unknown => probe.liveness_errors += 1,
        }
        slot += POLL;
        let now = Instant::now();
        if slot <= now {
            slot = now + POLL;
        }
        sleep_until(slot.min(deadline)).await;
    }
}

/// The latest instant one probe may run: its own timeout, never past the composer budget.
pub(crate) fn probe_limit(deadline: Instant) -> Instant {
    deadline.min(Instant::now() + PROBE_DEADLINE)
}

pub async fn deliver(node: Arc<NodeServices>, run_id: String, prompt: String) {
    let run = {
        let state = node.agents.state.lock().await;
        state.runs.get(&run_id).cloned()
    };
    let Some(launched) = run else { return };
    let Some(host_terminal_id) = launched.host_terminal_id.clone() else {
        return;
    };
    self::run(&NodeSeat {
        node,
        run_id,
        terminal_id: launched.terminal_id.clone(),
        host_terminal_id,
        prompt,
    })
    .await;
}

pub fn schedule(agents: &NodeAgents, payload: &SpawnPayload) {
    let Some(prompt) = typed_prompt(payload) else {
        return;
    };
    let Some(node) = agents.services.get().and_then(Weak::upgrade) else {
        return;
    };
    let run_id = payload.run_id.clone();
    let delivery = tokio::spawn(deliver(node, run_id.clone(), prompt));
    // Watches the delivery task so a panic or runtime abort is logged rather than dropped.
    tokio::spawn(async move {
        if let Err(error) = delivery.await {
            tracing::warn!(
                target: "gobby.nodes.agents",
                "node codex prompt {run_id}: delivery ended abnormally: {error}"
            );
        }
    });
}

/// A launch on a node, typed through its terminal host and reported to the hub.
struct NodeSeat {
    node: Arc<NodeServices>,
    run_id: String,
    terminal_id: String,
    host_terminal_id: String,
    prompt: String,
}

impl Seat for NodeSeat {
    fn run_id(&self) -> String {
        self.run_id.clone()
    }

    fn terminal_id(&self) -> String {
        self.terminal_id.clone()
    }

    /// A cancel record ends delivery.
    async fn ended(&self) -> Option<bool> {
        let state = self.node.agents.state.lock().await;
        Some(state.cancelled.contains_key(&self.run_id))
    }

    async fn pane(&self, deadline: Instant) -> Option<String> {
        snapshot(&self.node, &self.host_terminal_id, probe_limit(deadline))
            .await
            .ok()
    }

    async fn liveness(&self, deadline: Instant) -> Liveness {
        match inventory(&self.node, probe_limit(deadline)).await {
            Ok(inventory)
                if Instant::now() < deadline && !is_live(&inventory, &self.terminal_id) =>
            {
                // The host keeps a retired terminal's final text.
                Liveness::Exited(self.pane(deadline).await)
            }
            Ok(_) => Liveness::Live,
            Err(_) => Liveness::Unknown,
        }
    }

    async fn type_prompt(&self) -> Result<(), Stop> {
        self.write(WriteRequest {
            host_terminal_id: self.host_terminal_id.clone(),
            kind: WriteKind::Text,
            data: self.prompt.as_bytes().to_vec(),
            submit: Some(false),
        })
        .await?;
        sleep(ENTER_DELAY).await;
        self.write(WriteRequest {
            host_terminal_id: self.host_terminal_id.clone(),
            kind: WriteKind::Key,
            data: b"enter".to_vec(),
            submit: None,
        })
        .await
    }

    async fn report(&self, code: &'static str, detail: &str, pane: &str) {
        if let Err(error) = post_failure(&self.node, &self.run_id, code, detail, pane).await {
            tracing::warn!(
                target: "gobby.nodes.agents",
                "node codex prompt {}: failure report not delivered: {error:#}",
                self.run_id
            );
        }
    }
}

impl NodeSeat {
    async fn write(&self, request: WriteRequest) -> Result<(), Stop> {
        if self.ended().await == Some(true) {
            return Err(Stop::Cancelled);
        }
        match self.node.agents.host.write_once(&request).await {
            Ok(_) => Ok(()),
            Err(ControlError::NotSent(error)) => Err(Stop::Failed {
                code: "codex_prompt_delivery_failed",
                detail: format!("write not sent: {error}"),
            }),
            Err(error @ ControlError::Host { .. }) => Err(Stop::Failed {
                code: "codex_prompt_delivery_failed",
                detail: error.to_string(),
            }),
            Err(error) => Err(Stop::Indeterminate(error.to_string())),
        }
    }
}

async fn inventory(node: &NodeServices, until: Instant) -> Result<Inventory, ControlError> {
    timeout_at(
        until,
        node.agents
            .host
            .call(|client| Box::pin(async move { client.list().await })),
    )
    .await
    .unwrap_or_else(|_| Err(io::Error::from(io::ErrorKind::TimedOut).into()))
}

async fn snapshot(
    node: &NodeServices,
    host_terminal_id: &str,
    until: Instant,
) -> Result<String, ControlError> {
    let host_terminal_id = host_terminal_id.to_owned();
    timeout_at(
        until,
        node.agents.host.call(move |client| {
            let host_terminal_id = host_terminal_id.clone();
            Box::pin(async move {
                client
                    .snapshot(&host_terminal_id, "text", PANE_BYTES, PANE_LINES)
                    .await
                    .map(|snapshot| snapshot.text)
            })
        }),
    )
    .await
    .unwrap_or_else(|_| Err(io::Error::from(io::ErrorKind::TimedOut).into()))
}

fn is_live(inventory: &Inventory, terminal_id: &str) -> bool {
    inventory
        .terminals
        .iter()
        .any(|terminal| terminal["terminal_id"].as_str() == Some(terminal_id))
}

async fn post_failure(
    node: &NodeServices,
    run_id: &str,
    code: &str,
    detail: &str,
    pane: &str,
) -> anyhow::Result<()> {
    let payload = json!({
        "v": CONTRACT_VERSION,
        "run_id": run_id,
        "code": code,
        "detail": detail,
        "pane": pane,
    });
    let request = drain::request(node, FAILURE, &payload, None).await?;
    let response = timeout(REPORT_DEADLINE, node.relay.forward(request))
        .await
        .context("prompt delivery failure report timed out")?;
    if !response.status().is_success() {
        bail!("prompt delivery failure hub returned {}", response.status());
    }
    Ok(())
}
