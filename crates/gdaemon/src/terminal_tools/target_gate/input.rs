//! Native send_keys uses the same bound route and ledger as composer release.
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::Duration;

use gobby_core::mcp::{ToolCaller, ToolContext};
use gobby_core::postgres_pool::{FenceCapture, Transaction};
use gobby_core::route_family::BoxFut;
use gobby_terminals::composer_ledger::{BlockReason, ComposerLedger, ComposerRead, HeldLineage};
use gobby_terminals::host::{HostOptions, READY_DEADLINE, open_control};
use gobby_terminals::repository::{self, Terminal};
use gobby_terminals::write::verified_submit::{
    ComposerKey, ComposerProbe, ComposerState, VerifiedSubmitLease, VerifiedSubmitRequest,
    VerifiedWrite, VerifiedWriteGuard,
};
use gobby_terminals::write::{
    Delivery, Kind, Origin, Outcome, Refusal, Runtime, Stage, Step, WriteFailure, WriteRequest,
};
use gobby_terminals::write_api::Route;
use regex::Regex;
use serde_json::{Value, json};
use tokio::sync::{Mutex, oneshot};
use tokio::time::{Instant, timeout, timeout_at};
use uuid::Uuid;

use super::super::{SendKeysArgs, indeterminate, named_key, refused, unconfirmed};
use super::foreground::{self, Foreground};
use super::{
    BindingCaller, LockedBinding, NativeTargetGate, VerifiedComposerCaller, lock_binding,
    same_binding,
};
use crate::mcp::in_process::ApiKeyDispatchCaller;
use crate::pane_detection::{
    ComposerState as FrameComposerState, DetectionState, IdleDetector, ManifestSet, plain_text,
};

const HELD_RECOVERY: &str = "The composer holds unsubmitted daemon text, such as a staged /compact. Clear all of it with one clear key, such as send_keys(keys='ctrl_u', literal=false), or rerun set_handoff to resubmit it.";
const DRAFT_RECOVERY: &str = "Keys never clear an operator draft or an unconfirmed composer. Once the pane shows no draft, free it from another session with gobby-sessions:release_composer.";
const NOT_IDLE: &str = "send_keys_composer_not_idle";

// A single atomic orders caller cancellation against entry to each host write.
const DISPATCHED: u8 = 1;
const CANCELLED: u8 = 2;

#[derive(Default)]
struct DispatchProgress(AtomicU8);

impl DispatchProgress {
    fn begin(&self) -> bool {
        self.0
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                (state & CANCELLED == 0).then_some(state | DISPATCHED)
            })
            .is_ok()
    }

    fn started(&self) -> bool {
        self.0.load(Ordering::Acquire) & DISPATCHED != 0
    }

    fn cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire) & CANCELLED != 0
    }

    fn cancel(&self) -> bool {
        self.0.fetch_or(CANCELLED, Ordering::AcqRel) & DISPATCHED != 0
    }
}

struct DispatchReply {
    answer: oneshot::Receiver<Value>,
    progress: Arc<DispatchProgress>,
}

impl Drop for DispatchReply {
    fn drop(&mut self) {
        self.progress.cancel();
    }
}

enum InputCaller {
    Session(VerifiedComposerCaller, Uuid),
    ApiKey(ApiKeyDispatchCaller),
}

impl InputCaller {
    fn from_context(ctx: &ToolContext) -> Option<Self> {
        match ctx.caller.as_ref()? {
            ToolCaller::ApiKey { .. } => {
                Some(Self::ApiKey(ApiKeyDispatchCaller::from_context(ctx)?))
            }
            ToolCaller::Session {
                user_id: Some(user),
                ..
            }
            | ToolCaller::Agent {
                user_id: Some(user),
                ..
            } => Some(Self::Session(
                VerifiedComposerCaller::from_context(ctx)?,
                Uuid::parse_str(user).ok()?,
            )),
            _ => None,
        }
    }

    fn live(&self) -> bool {
        match self {
            Self::Session(..) => true,
            Self::ApiKey(caller) => caller.is_live(),
        }
    }
}

/// The `parent_session_id` path between two sessions, both ends included, whichever is the
/// ancestor. A repeated id ends the walk, so a cycle cannot loop.
const ANCESTRY_PATH_SQL: &str = "WITH RECURSIVE chain(id, parent, path) AS (
    SELECT id, parent_session_id, ARRAY[id] FROM sessions WHERE id IN ($1, $2)
    UNION ALL
    SELECT sessions.id, sessions.parent_session_id, chain.path || sessions.id
    FROM chain JOIN sessions ON sessions.id = chain.parent
    WHERE sessions.id <> ALL(chain.path)
)
SELECT path FROM chain
WHERE (path[1] = $1 AND id = $2) OR (path[1] = $2 AND id = $1)
ORDER BY path LIMIT 1";

async fn ancestry_path(
    tx: &Transaction<'_>,
    one: Uuid,
    other: Uuid,
) -> Result<Option<Vec<Uuid>>, repository::RepositoryError> {
    let row = tx.query_opt(ANCESTRY_PATH_SQL, &[&one, &other]).await?;
    Ok(row.map(|row| row.get(0)))
}

/// Lock every session on the path between two sessions in id order, then read the path again.
/// False when they are unrelated or a link changed before its lock was held. The ends take
/// `lock_binding`'s lock strength; the sessions between them only need their links kept.
async fn lock_ancestry(
    tx: &Transaction<'_>,
    one: Uuid,
    other: Uuid,
) -> Result<bool, repository::RepositoryError> {
    let Some(path) = ancestry_path(tx, one, other).await? else {
        return Ok(false);
    };
    let mut ordered = path.clone();
    ordered.sort_unstable();
    for id in ordered {
        let lock = if id == one || id == other {
            "SELECT id FROM sessions WHERE id = $1 FOR UPDATE"
        } else {
            "SELECT id FROM sessions WHERE id = $1 FOR SHARE"
        };
        if tx.query_opt(lock, &[&id]).await?.is_none() {
            return Ok(false);
        }
    }
    Ok(ancestry_path(tx, one, other).await? == Some(path))
}

async fn lock_input_authority(
    tx: &Transaction<'_>,
    target: Uuid,
    caller: &InputCaller,
    bound: &Terminal,
) -> Result<Option<LockedBinding>, repository::RepositoryError> {
    let (principal, user) = match caller {
        InputCaller::Session(principal, user) => (BindingCaller::from(*principal), *user),
        InputCaller::ApiKey(caller) => (
            BindingCaller {
                session: caller.session,
                project: caller.project,
            },
            caller.user,
        ),
    };
    // Cross-project authority comes from the agent tree, so its locks precede the terminal row.
    let related = match caller {
        InputCaller::ApiKey(caller) if caller.project != Some(bound.project_id) => {
            lock_ancestry(tx, caller.session, target).await?
        }
        _ => false,
    };
    let Ok(binding) = lock_binding(tx, target, Some(principal), bound).await? else {
        return Ok(None);
    };
    let mut machines = vec![bound.machine_id];
    if matches!(caller, InputCaller::ApiKey(_)) {
        let Some(owner) = &binding.caller else {
            return Ok(None);
        };
        let Some(caller_machine) = owner.machine else {
            return Ok(None);
        };
        if owner.project != Some(bound.project_id) && !related {
            return Ok(None);
        }
        if caller_machine != bound.machine_id {
            machines.push(caller_machine);
        }
    }
    let owned = tx
        .query(
            "SELECT id FROM machines WHERE id = ANY($1) AND owner_user_id = $2 ORDER BY id FOR SHARE",
            &[&machines, &user],
        )
        .await?;
    Ok((owned.len() == machines.len()).then_some(binding))
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::terminal_tools) enum Boundary {
    BeforeForeground,
    AfterForeground,
    AfterFrame,
    BeforeDrain,
    BeforeWrite,
    LedgerBeforeDrain,
    ModalBeforeDrain,
    EpochBeforeWrite,
    RouteBeforeWrite,
    BeforeSettlement,
}

pub(in crate::terminal_tools) trait GateIo: Send + Sync {
    fn foreground<'a>(&'a self, shell: u32, context: Option<Value>) -> BoxFut<'a, Foreground>;
    /// An error means the host identity could not be confirmed. An unreadable
    /// frame from a confirmed host is a separate observation.
    fn snapshot<'a>(&'a self, terminal: &'a Terminal) -> BoxFut<'a, Result<Option<String>, ()>>;

    #[cfg(test)]
    fn checkpoint<'a>(&'a self, _at: Boundary) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }
}

struct HostIo {
    options: HostOptions,
    runner: PathBuf,
}

impl GateIo for HostIo {
    fn foreground<'a>(&'a self, shell: u32, context: Option<Value>) -> BoxFut<'a, Foreground> {
        let runner = self.runner.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                foreground::inspect(shell, context.as_ref(), &runner)
            })
            .await
            .unwrap_or(Foreground::Unconfirmed)
        })
    }

    fn snapshot<'a>(&'a self, terminal: &'a Terminal) -> BoxFut<'a, Result<Option<String>, ()>> {
        Box::pin(async move {
            let slot = terminal
                .locator
                .as_ref()
                .and_then(|locator| locator.get("host_terminal_id"))
                .and_then(Value::as_str)
                .ok_or(())?;
            let (mut client, info) = open_control(&self.options).await.map_err(|_| ())?;
            if terminal.host_epoch.as_deref() != Some(info.epoch.as_str()) {
                return Err(());
            }
            // Match the composer lookback and the native terminal history byte cap.
            Ok(client
                .snapshot(slot, "ansi", 262_144, 40)
                .await
                .ok()
                .map(|frame| frame.text))
        })
    }
}

impl NativeTargetGate {
    pub(in crate::terminal_tools) async fn api_key_admits(
        &self,
        ctx: &ToolContext,
        bound: &Terminal,
        budget: Duration,
    ) -> bool {
        let (Some(caller), Some(target)) =
            (ApiKeyDispatchCaller::from_context(ctx), bound.session_id)
        else {
            return false;
        };
        let caller = InputCaller::ApiKey(caller);
        timeout(
            budget,
            self.pool.transaction(None, async |tx| {
                Ok::<_, repository::RepositoryError>(
                    lock_input_authority(tx, target, &caller, bound)
                        .await?
                        .is_some()
                        && caller.live(),
                )
            }),
        )
        .await
        .is_ok_and(|result| result.is_ok_and(|admitted| admitted))
    }

    async fn input_io(&self, terminal: &Terminal) -> Option<Arc<dyn GateIo>> {
        #[cfg(test)]
        if let Some(io) = self.test_io.get() {
            return Some(Arc::clone(io));
        }
        let home = self.home.get()?;
        let machine = gobby_core::machine::read_machine_id_from_home(home).ok()?;
        if Uuid::parse_str(&machine).ok()? != terminal.machine_id {
            return None;
        }
        let options = HostOptions::from_pool(&self.pool, home, machine)
            .await
            .ok()??;
        let runner = crate::nodes::agents::sandbox::srt_runner_path(home);
        Some(Arc::new(HostIo { options, runner }))
    }

    pub(in crate::terminal_tools) async fn deliver_keys(
        self: &Arc<Self>,
        ctx: &ToolContext,
        bound: Terminal,
        args: &SendKeysArgs,
        wake: bool,
        key: &str,
        budget: Duration,
    ) -> Value {
        let Some(caller) = InputCaller::from_context(ctx) else {
            return unconfirmed();
        };
        let (Some(target_id), Some(route), Some(ledger)) =
            (bound.session_id, self.route(), self.ledger.get())
        else {
            return unconfirmed();
        };
        if bound.state != repository::State::Live
            || bound.host_epoch.as_deref().is_none_or(str::is_empty)
        {
            return unconfirmed();
        }
        let deadline = Instant::now() + budget;
        let Some(io) = timeout_at(deadline, self.input_io(&bound))
            .await
            .ok()
            .flatten()
        else {
            return unconfirmed();
        };
        let gate = Arc::clone(self);
        let ledger = Arc::clone(ledger);
        let args = args.clone();
        let key = key.to_owned();
        let progress = Arc::new(DispatchProgress::default());
        let (mut response, answer) = oneshot::channel();
        let mut reply = DispatchReply {
            answer,
            progress: Arc::clone(&progress),
        };
        tokio::spawn(FenceCapture::carry(async move {
            let attempt = Attempt {
                gate: &gate,
                route: &route,
                ledger: &ledger,
                bound: &bound,
                caller,
                target: target_id,
                deadline,
                io: &*io,
                progress: &progress,
            };
            let lease = tokio::select! {
                () = response.closed() => return,
                lease = route.coordinator().lock_verified_submit(bound.id) => lease,
            };
            // The request can stop admitting effects while the owned attempt settles its write.
            let answer = attempt.deliver(&lease, &args, wake, &key).await;
            let _ = response.send(answer);
        }));
        match timeout_at(deadline, &mut reply.answer).await {
            Ok(Ok(answer)) => answer,
            _ if reply.progress.cancel() => indeterminate(None),
            _ => unconfirmed(),
        }
    }
}

struct Attempt<'a> {
    gate: &'a NativeTargetGate,
    route: &'a Arc<Route>,
    ledger: &'a Arc<Mutex<ComposerLedger>>,
    bound: &'a Terminal,
    caller: InputCaller,
    target: Uuid,
    deadline: Instant,
    io: &'a dyn GateIo,
    progress: &'a DispatchProgress,
}

impl Attempt<'_> {
    async fn run_bound<T>(
        &self,
        action: impl AsyncFnOnce(Option<Value>) -> Option<T>,
    ) -> Result<Option<T>, repository::RepositoryError> {
        self.gate
            .pool
            .transaction(None, async |tx| {
                let Some(binding) =
                    lock_input_authority(tx, self.target, &self.caller, self.bound).await?
                else {
                    return Ok(None);
                };
                if (!self.progress.started() && (self.dispatch_expired() || !self.caller.live()))
                    || !self.gate.route_is_current(self.route)
                {
                    return Ok(None);
                }
                if !self.valid_ledger(&*self.ledger.lock().await) {
                    return Ok(None);
                }
                Ok(action(binding.context).await)
            })
            .await
    }

    fn dispatch_expired(&self) -> bool {
        self.progress.cancelled() || Instant::now() >= self.deadline
    }

    fn valid_ledger(&self, ledger: &ComposerLedger) -> bool {
        ledger.host_cursor().map(|(epoch, _)| epoch) == self.bound.host_epoch.as_deref()
            && !matches!(
                ledger.read_for_delivery(&self.bound.id.to_string()),
                ComposerRead::Blocked(BlockReason::Gap)
            )
    }

    async fn snapshot(&self, context: &Option<Value>) -> Option<Option<String>> {
        self.run_bound(async |current| {
            if &current != context {
                return None;
            }
            timeout(READY_DEADLINE, self.io.snapshot(self.bound))
                .await
                .ok()?
                .ok()
        })
        .await
        .ok()
        .flatten()
    }

    async fn deliver(
        &self,
        lease: &VerifiedSubmitLease<'_>,
        args: &SendKeysArgs,
        wake: bool,
        key: &str,
    ) -> Value {
        let shell = self
            .bound
            .process
            .as_ref()
            .and_then(|process| process.get("pgid"))
            .and_then(Value::as_u64)
            .and_then(|pgid| u32::try_from(pgid).ok())
            .filter(|pid| *pid > 0);
        let Some(shell) = shell else {
            return unconfirmed();
        };
        #[cfg(test)]
        self.io.checkpoint(Boundary::BeforeForeground).await;
        let Some((context, foreground)) = self
            .run_bound(async |context| {
                let observed = timeout(READY_DEADLINE, self.io.foreground(shell, context.clone()))
                    .await
                    .ok()?;
                Some((context, observed))
            })
            .await
            .ok()
            .flatten()
        else {
            return unconfirmed();
        };
        #[cfg(test)]
        self.io.checkpoint(Boundary::AfterForeground).await;
        let provider = match foreground {
            Foreground::Agent(provider) => provider,
            Foreground::BareShell => {
                return refused(
                    "send_keys_target_bare_shell",
                    "send_keys refused: the target is a bare shell. Use gobby-agents:send_message for cross-session communication.",
                );
            }
            Foreground::Unconfirmed => return unconfirmed(),
        };
        let terminal_id = self.bound.id.to_string();
        let name = (!args.literal).then(|| crate::casefold::casefold(&args.keys));
        let clear = name
            .as_deref()
            .is_some_and(|key| matches!(key, "ctrl_u" | "ctrl_k" | "backspace" | "delete"));
        let (composer, lineage) = {
            let ledger = self.ledger.lock().await;
            (
                ledger.read_for_delivery(&terminal_id),
                ledger.held_lineage(&terminal_id).filter(|_| clear),
            )
        };
        if wake && composer != ComposerRead::Empty && lineage.is_none() {
            let recovery = if matches!(composer, ComposerRead::Held { .. }) {
                HELD_RECOVERY
            } else {
                DRAFT_RECOVERY
            };
            return not_idle(
                "the target composer is occupied or unconfirmed",
                Some(recovery),
            );
        }
        let manifests: Option<ManifestSet> = if wake || lineage.is_some() {
            let Some(manifests) = self.manifests().await else {
                return unconfirmed();
            };
            Some(manifests)
        } else {
            None
        };
        let manifest = manifests
            .as_ref()
            .and_then(|set| set.for_provider(provider));
        if (wake || lineage.is_some()) && manifest.is_none() {
            return unconfirmed();
        }
        let detector = IdleDetector::new(manifest);
        let Some(Some(frame)) = self.snapshot(&context).await else {
            return unconfirmed();
        };
        #[cfg(test)]
        self.io.checkpoint(Boundary::AfterFrame).await;
        let plain = plain_text(&frame);
        let Some(last) = plain
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty())
        else {
            return unconfirmed();
        };
        if credential_prompt(last) {
            return refused(
                "send_keys_credential_prompt",
                "send_keys refused: the target shows a credential prompt. Use gobby-agents:send_message for cross-session communication.",
            );
        }
        if wake && let Some(manifest) = manifest {
            let activity = manifest.detect(&plain);
            let busy = ["turn_in_flight", "active_work"].into_iter().any(|rule| {
                let checked = manifest.match_rule(rule, &plain);
                checked.matched.is_some() || !checked.issues.is_empty()
            });
            if !activity.issues.is_empty()
                || busy
                || !activity.matched.is_some_and(|matched| {
                    matched.state == DetectionState::Idle || matched.rule_id == "status_bar"
                })
                || (lineage.is_none()
                    && detector.composer_read(Some(&frame)).state != FrameComposerState::Empty)
            {
                return not_idle("the target pane does not show an idle agent composer", None);
            }
        }
        let action = format!("mcp-send-keys:{}:{key}", self.target);
        let guard = Dispatch {
            attempt: self,
            context: &context,
            lineage,
            wake,
        };
        if guard.lineage.is_some() {
            let ComposerRead::Held { text, .. } = composer else {
                return unconfirmed();
            };
            let request = VerifiedSubmitRequest {
                terminal_id: self.bound.id,
                action_key: action,
                text: text.unwrap_or_default(),
                idempotency_key: key.into(),
            };
            return self
                .drain(lease, &guard, detector, provider, &request)
                .await;
        }
        let step = match name.as_deref() {
            Some(name) if named_key(name) => Step {
                kind: Kind::Key,
                payload: name.into(),
                submit: false,
            },
            Some(_) => {
                return refused(
                    "send_keys_named_key_unsupported",
                    format!("Unsupported named key for managed terminal: {}", args.keys),
                );
            }
            None => Step {
                kind: Kind::Text,
                payload: args.keys.trim_end_matches('\n').into(),
                submit: args.keys.ends_with('\n'),
            },
        };
        write_response(
            lease
                .write_guarded(
                    WriteRequest {
                        terminal_id: self.bound.id,
                        action_key: action,
                        origin: Origin::Daemon,
                        step,
                        lease: None,
                        idempotency_key: Some(key.into()),
                        fence: None,
                    },
                    &guard,
                )
                .await,
        )
    }

    async fn manifests(&self) -> Option<ManifestSet> {
        let client = self.gate.pool.get().await.ok()?;
        let rows = client
            .query("SELECT provider_id, content FROM detection_manifests", &[])
            .await
            .ok()?;
        let contents: Vec<(String, String)> =
            rows.iter().map(|row| (row.get(0), row.get(1))).collect();
        tokio::task::spawn_blocking(move || ManifestSet::from_rows_logged(&contents, |_| ()))
            .await
            .ok()
    }

    async fn drain(
        &self,
        lease: &VerifiedSubmitLease<'_>,
        guard: &Dispatch<'_>,
        detector: IdleDetector<'_>,
        provider: &str,
        request: &VerifiedSubmitRequest,
    ) -> Value {
        let probe = Readback {
            attempt: self,
            context: guard.context,
            detector,
            authority_lost: AtomicBool::new(false),
        };
        #[cfg(test)]
        {
            self.io.checkpoint(Boundary::LedgerBeforeDrain).await;
            self.io.checkpoint(Boundary::ModalBeforeDrain).await;
        }
        let sized = (!request.text.is_empty())
            .then(|| ComposerKey::EraseLeft(request.text.chars().count()));
        let tail = (0..8)
            .flat_map(|_| {
                if provider == "codex" {
                    [
                        None,
                        None,
                        Some(ComposerKey::Delete),
                        Some(ComposerKey::Backspace),
                    ]
                } else {
                    [
                        Some(ComposerKey::KillLeft),
                        Some(ComposerKey::KillRight),
                        Some(ComposerKey::Backspace),
                        Some(ComposerKey::Delete),
                    ]
                }
            })
            .flatten();
        for step in sized.into_iter().chain(tail) {
            match lease.composer_key(request, step, &probe, guard).await {
                Ok(Some(Delivery::Delivered)) if self.dispatch_expired() => break,
                Ok(Some(Delivery::Delivered)) => (),
                Ok(None) if self.progress.started() && self.dispatch_expired() => break,
                Ok(None) => return unconfirmed(),
                Ok(Some(Delivery::Uncertain { .. })) => return indeterminate(None),
                Err(Refusal::Write(WriteFailure {
                    stage: Stage::Partial,
                    ..
                })) => {
                    return indeterminate(None);
                }
                Err(_) => {
                    return not_idle(
                        "the held composer could not be cleared",
                        Some(HELD_RECOVERY),
                    );
                }
            }
        }
        match lease.settled_composer(&probe).await {
            Ok(ComposerState::Empty | ComposerState::Unreadable)
                if !probe.authority_lost.load(Ordering::Relaxed) => {}
            Ok(ComposerState::Draft(_)) => {
                return not_idle(
                    "the composer still shows a draft after the drain",
                    Some(HELD_RECOVERY),
                );
            }
            _ => return unconfirmed(),
        }
        #[cfg(test)]
        self.io.checkpoint(Boundary::BeforeSettlement).await;
        let settled = self
            .run_bound(async |current| {
                let mut ledger = self.ledger.lock().await;
                if &current != guard.context
                    || !self.gate.route_is_current(self.route)
                    || !guard.admits_ledger(&ledger)
                {
                    return None;
                }
                ledger.record_drain(&self.bound.id.to_string());
                Some(())
            })
            .await;
        if matches!(settled, Ok(Some(()))) {
            json!({"success": true, "cleared": true})
        } else {
            unconfirmed()
        }
    }
}

struct Dispatch<'a> {
    attempt: &'a Attempt<'a>,
    context: &'a Option<Value>,
    lineage: Option<HeldLineage>,
    wake: bool,
}

impl Dispatch<'_> {
    fn admits_ledger(&self, ledger: &ComposerLedger) -> bool {
        let attempt = self.attempt;
        let terminal_id = attempt.bound.id.to_string();
        attempt.valid_ledger(ledger)
            && match &self.lineage {
                Some(held) => ledger.held_lineage(&terminal_id).as_ref() == Some(held),
                None => !self.wake || ledger.read_for_delivery(&terminal_id) == ComposerRead::Empty,
            }
    }
}

impl VerifiedWriteGuard for Dispatch<'_> {
    fn allows<'a>(&'a self, terminal: &'a Terminal, _: VerifiedWrite) -> BoxFut<'a, bool> {
        Box::pin(async move { same_binding(self.attempt.bound, terminal) })
    }

    fn dispatch_guarded<'a>(
        &'a self,
        runtime: &'a dyn Runtime,
        terminal: &'a Terminal,
        step: &'a Step,
    ) -> BoxFut<'a, Option<Result<Delivery, WriteFailure>>> {
        Box::pin(async move {
            let attempt = self.attempt;
            if !same_binding(attempt.bound, terminal) {
                return None;
            }
            #[cfg(test)]
            if self.lineage.is_some() {
                attempt.io.checkpoint(Boundary::BeforeDrain).await;
            } else {
                attempt.io.checkpoint(Boundary::BeforeWrite).await;
                attempt.io.checkpoint(Boundary::RouteBeforeWrite).await;
                attempt.io.checkpoint(Boundary::EpochBeforeWrite).await;
            }
            let mut invoked = false;
            let result = attempt
                .run_bound(async |current| {
                    if &current != self.context
                        || !self.admits_ledger(&*attempt.ledger.lock().await)
                        || !attempt.gate.route_is_current(attempt.route)
                        || !attempt.caller.live()
                        || Instant::now() >= attempt.deadline
                        || !attempt.progress.begin()
                    {
                        return None;
                    }
                    invoked = true;
                    if self.lineage.is_some() {
                        Some(
                            runtime
                                .write_with_composer(
                                    terminal,
                                    step,
                                    Some(Arc::clone(attempt.ledger)),
                                )
                                .await,
                        )
                    } else {
                        Some(runtime.write(terminal, step).await)
                    }
                })
                .await;
            match result {
                Ok(verdict) => verdict,
                Err(_) if invoked => Some(Ok(Delivery::Uncertain {
                    detail: "terminal dispatch could not be settled".into(),
                })),
                Err(_) => None,
            }
        })
    }
}

struct Readback<'a> {
    attempt: &'a Attempt<'a>,
    context: &'a Option<Value>,
    detector: IdleDetector<'a>,
    authority_lost: AtomicBool,
}

impl ComposerProbe for Readback<'_> {
    fn read<'a>(&'a self, _: &'a Terminal) -> BoxFut<'a, ComposerState> {
        Box::pin(async move {
            // A cancelled probe has no authority verdict and must also veto settlement.
            if self.authority_lost.swap(true, Ordering::Relaxed) {
                return ComposerState::Unreadable;
            }
            let Some(read) = self.attempt.snapshot(self.context).await else {
                return ComposerState::Unreadable;
            };
            self.authority_lost.store(false, Ordering::Relaxed);
            let composer = self.detector.composer_read(read.as_deref());
            match composer.state {
                FrameComposerState::Empty => ComposerState::Empty,
                FrameComposerState::Draft => {
                    ComposerState::Draft(composer.line.unwrap_or_default())
                }
                FrameComposerState::Unknown => ComposerState::Unreadable,
            }
        })
    }
}

fn credential_prompt(line: &str) -> bool {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(password|passphrase|passcode|pin|api[ _-]?key|token|secret|otp)\b[^\n]*:\s*$",
        )
        .expect("static prompt pattern")
    })
    .is_match(line)
}

fn not_idle(reason: &str, recovery: Option<&str>) -> Value {
    json!({"success": false, "error_code": NOT_IDLE, "error": format!("send_keys refused: {reason}"), "recovery": recovery})
}

fn write_response(outcome: Result<Outcome, Refusal>) -> Value {
    match outcome {
        Ok(Outcome::Delivered) => json!({"success": true}),
        Ok(Outcome::Uncertain { .. }) => indeterminate(None),
        Err(Refusal::RetiredToken) => unconfirmed(),
        Err(Refusal::IdempotencyConflict) => refused(
            "idempotency_conflict",
            "idempotency key was already used with a different payload",
        ),
        Ok(Outcome::Suppressed | Outcome::Quarantined) => {
            json!({"success": false, "error": "send_keys failed"})
        }
        Err(error) => {
            let partial = matches!(
                error,
                Refusal::Write(WriteFailure {
                    stage: Stage::Partial,
                    ..
                })
            );
            let stage = if partial { "partial" } else { "none" };
            json!({"success": false, "error_code": "terminal_write_failed", "error": format!("terminal write failed at stage {stage}"), "stage": stage, "indeterminate": partial})
        }
    }
}
