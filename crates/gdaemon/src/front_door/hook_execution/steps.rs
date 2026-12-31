//! One delivery's adapter steps: the translation in and the rendering out.

use std::borrow::Cow;
use std::cell::RefCell;
use std::error::Error;
use std::io::{self, Cursor, ErrorKind, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::Arc;

use gobby_core::files_home::RelPath;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_core::telemetry::Telemetry;
use gobby_ingress::adapter_execution::AdapterExecutionError;
use gobby_ingress::adapters::agy::{AgyAdapter, AgyAdmission, AgyDispatches, render_hook};
use gobby_ingress::adapters::capabilities::{ContextChannel, provider_capabilities};
use gobby_ingress::adapters::claude::ClaudeAdapter;
use gobby_ingress::adapters::codex::CodexAdapter;
use gobby_ingress::adapters::context_delivery::ADDITIONAL_CONTEXT_LIMIT;
use gobby_ingress::adapters::degradation::{
    AdapterDegradation, AdapterDegradationKind, ContextEffect, ContextError, ContextPiece,
    carried_context, carried_context_variable,
};
use gobby_ingress::adapters::droid::DroidAdapter;
use gobby_ingress::adapters::grok::{GrokAdapter, GrokSpillReader};
use gobby_ingress::adapters::help_routing::{HelpRouting, SkillExpansion};
use gobby_ingress::adapters::{Adapter, AdapterKind};
use gobby_ingress::encodes_denial;
use gobby_ingress::envelope::{AdapterDelivery, Envelope};
use gobby_ingress::pipeline::response::count_adapter_degradation;
use gobby_sessions::model::SessionRow;
use gobby_sessions::variables::stored_or_default;
use gobby_workflows::definitions::PermissionDecision;
use gobby_workflows::engine::driver::SessionBinding;
use gobby_workflows::engine::receipt_effects::StagedEffects;
use gobby_workflows::event::{HookDecision, HookEvent, HookEventType, HookResponse};
use gobby_workflows::seams::{CheckoutReads, LocalCheckout};
use serde_json::{Map, Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

use super::failures::UnreadableInput;
use super::replay_evidence::DeliveryCaller;
use super::{CodexObservationsPort, failed, node_checkout::NodeCheckout};
use crate::nodes::hooks::codex_observations::CodexObservationLimits;
use crate::nodes::hooks::codex_observations::held_read::{ReadWindow, read_held};

type NativeError = Box<dyn Error + Send + Sync>;
type ContextEffects<'a> = dyn FnMut(ContextEffect) -> Result<(), String> + 'a;
type Recorder<'a> = dyn Fn(AdapterDegradation<'_>) + 'a;

/// The verified row as the proof a claim merge compares with the stored one. Its project is
/// the row's own, never the delivery's.
pub(in crate::front_door) fn row_binding(row: &SessionRow) -> SessionBinding {
    SessionBinding {
        session_id: row.id,
        machine_id: row.machine_id,
        project_id: row.project_id,
        source: row.source.clone(),
        external_id: row.external_id.clone(),
        // The delivery's agent is not known here.
        agent_matches: false,
    }
}

pub(super) struct RenderedDecision {
    pub(super) response: Map<String, Value>,
    pub(super) context_shown: bool,
    pub(super) step_notice_ids: Vec<Uuid>,
    /// The carried queue's remainder, staged under its channel's variable.
    pub(super) queue: StagedEffects,
}

impl RenderedDecision {
    /// The pass's `staged` effects as its receipt carries them. A receipt must not mark what the
    /// CLI never saw as delivered; shown context stages its notices and the queue's remainder.
    pub(super) fn carried(&self, staged: StagedEffects) -> StagedEffects {
        if !self.context_shown {
            return StagedEffects::default();
        }
        let mut staged = staged.merge(&self.queue);
        staged.retain_rendered_step_notices(&self.step_notice_ids);
        staged
    }
}

/// What a Codex step reads its session's rollout with.
pub(super) struct CodexReads {
    pub(super) port: Arc<CodexObservationsPort>,
    /// The transcript service's permits, which bound every blocking transcript read.
    pub(super) permits: Arc<Semaphore>,
    pub(super) limits: CodexObservationLimits,
}

/// What a Grok delivery's overflow file is read with: the sessions root and the proven session.
pub(super) struct GrokOverflow {
    pub(super) root: PathBuf,
    pub(super) session: String,
}

/// The bound session's own Droid or AGY transcript: a path below its held root, the tail
/// its adapter's reader may see, and whether the root is held readable (AGY) or private.
pub(super) struct TranscriptRead {
    pub(super) root: PathBuf,
    pub(super) relative: RelPath,
    pub(super) tail: u64,
    pub(super) readable: bool,
}

/// A transcript reader that reads its tail on the first read or seek, so a delivery its
/// adapter never reads costs nothing. Offsets are the file's own, so a tail that starts
/// mid-file drops its partial first line. A failed read answers every call with an error,
/// which the adapter takes as no transcript.
struct Transcript<'a> {
    read: &'a TranscriptRead,
    tail: Option<Option<(u64, Cursor<Vec<u8>>)>>,
}

impl<'a> Transcript<'a> {
    fn new(read: &'a TranscriptRead) -> Self {
        Self { read, tail: None }
    }

    /// The tail's start offset in the file, and the tail.
    fn tail(&mut self) -> io::Result<(u64, &mut Cursor<Vec<u8>>)> {
        let read = self.read;
        let (base, bytes) = self
            .tail
            .get_or_insert_with(|| {
                let window = ReadWindow::Tail(read.tail);
                let relative = read.relative.clone();
                let (bytes, base) = read_held(&read.root, relative, window, read.readable)?;
                Some((base, Cursor::new(bytes)))
            })
            .as_mut()
            .ok_or(ErrorKind::NotFound)?;
        Ok((*base, bytes))
    }
}

impl Read for Transcript<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.tail()?.1.read(buf)
    }
}

impl Seek for Transcript<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let (base, bytes) = self.tail()?;
        let end = base + bytes.get_ref().len() as u64;
        let target = match pos {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(delta) => end.checked_add_signed(delta),
            SeekFrom::Current(delta) => (base + bytes.position()).checked_add_signed(delta),
        };
        // Only the tail was read, so no offset before it can be reached.
        let within = target
            .and_then(|offset| offset.checked_sub(base))
            .ok_or(ErrorKind::InvalidInput)?;
        bytes.set_position(within);
        Ok(base + within)
    }
}

/// One delivery's adapter steps. Each step builds its adapter inside one synchronous call,
/// so no adapter, checkout read or Codex observation is held across an await. It owns the
/// delivery apart from its admission, so a step that reads files can run on the blocking pool.
pub(super) struct Translator {
    pub(super) kind: AdapterKind,
    /// The text of the saved result a Claude delivery's notice names, or why it was not read.
    pub(super) saved_result: io::Result<String>,
    /// Present only for a Grok delivery whose overflow file may be read.
    pub(super) overflow: Option<GrokOverflow>,
    /// Present only for a local Droid or AGY delivery whose bound session's transcript may
    /// be read.
    pub(super) transcript: Option<TranscriptRead>,
    pub(super) envelope: Envelope,
    pub(super) admitted_header: Option<String>,
    pub(super) live_decision_id: Option<String>,
    pub(super) platform_session_id: Option<String>,
    pub(super) scope: EpochScope,
    /// Present only for a Codex delivery.
    pub(super) codex: Option<CodexReads>,
    pub(super) hub: Uuid,
    /// The delivery's checked session row, when it has one.
    pub(super) row: Option<SessionRow>,
    pub(super) caller: DeliveryCaller,
    /// Where the adapters count the degradations they report.
    pub(super) telemetry: &'static Telemetry,
}

impl Translator {
    pub(super) fn delivery(&self) -> AdapterDelivery<'_> {
        self.envelope.delivery(
            self.admitted_header.as_deref(),
            self.live_decision_id.as_deref(),
            self.platform_session_id.as_deref(),
        )
    }

    /// `read` is the permit of a Grok delivery's overflow read or of a Droid or AGY
    /// delivery's transcript read. A hook that `decides` about a tool learns why its input could
    /// not be read, and one that `closes_archived` that its command never parses. Every other
    /// failure, and every other hook, gets the adapter's error.
    pub(super) async fn translate(
        self: &Arc<Self>,
        read: Option<OwnedSemaphorePermit>,
        decides: bool,
        closes_archived: bool,
    ) -> Result<Result<Option<HookEvent>, UnreadableInput>, AdapterExecutionError> {
        let permit = match read {
            None => self.codex_permit().await?,
            held => held,
        };
        self.step(permit, move |native, delivery, _| {
            native.to_event(delivery).map(Ok).or_else(|error| {
                let cause = UnreadableInput::of(error.as_ref());
                if decides || (closes_archived && cause == UnreadableInput::Parse) {
                    Ok(Err(cause))
                } else {
                    Err(error)
                }
            })
        })
        .await
    }

    /// The passes the event dispatches: AGY's own (agy.py:146-204), else the event once.
    pub(super) fn dispatches(&self, event: HookEvent) -> AgyDispatches {
        if self.kind != AdapterKind::Agy {
            return AgyDispatches::One(event);
        }
        AgyAdapter::new(self.scope, AgyAdmission::default(), &UnboundHelp)
            .dispatches(&self.delivery(), event)
    }

    /// Renders the pass's answer through a fresh adapter (a Codex render builds its
    /// observations again), and whether its context went with it. A denial whose
    /// context cannot be carried is rendered again without it, so the tool stays blocked; so
    /// is an AGY forced continuation, which is its denied turn end. A tool decision under a
    /// cutoff that is no denial also goes out without its context, and keeps the rest: its
    /// rewritten input and its permission. Any other answer keeps the error. An adapter with a
    /// context channel reads `carrier`'s session queue only when a receipt can carry its
    /// remainder (degradation.py:168-221), and each paging is counted under that queue's channel
    /// (degradation.py:201-213).
    pub(super) async fn render_decision(
        self: &Arc<Self>,
        response: HookResponse,
        carrier: Option<(Uuid, &Pool)>,
    ) -> Result<RenderedDecision, AdapterExecutionError> {
        let bare = bare(&response);
        let denies = matches!(response.decision, HookDecision::Deny | HookDecision::Block)
            || response.permission_decision == Some(PermissionDecision::Deny);
        let rest = (FenceCapture::cutoff().is_some() && !denies).then(|| HookResponse {
            context: None,
            context_parts: Vec::new(),
            ..response.clone()
        });
        let agy = self.kind == AdapterKind::Agy;
        let (channel, variable, pending) = match self.carried_queue(carrier).await {
            Some((channel, variable, pending)) => (Some(channel), Some(variable), pending),
            None => (None, None, None),
        };
        let permit = self.codex_permit().await?;
        self.step(permit, move |native, delivery, record| {
            let mut step_notice_ids = Vec::new();
            let mut remainder = None;
            let error = match native.to_native(response, pending, &mut |effect| {
                match effect {
                    ContextEffect::StepNoticesEmitted(ids) => step_notice_ids.extend(ids),
                    ContextEffect::Stage(rows) => remainder = Some(rows),
                    // The report's sizes stay out of the counter.
                    ContextEffect::Report(_) => record(AdapterDegradation {
                        provider: delivery.source,
                        hook_type: delivery.hook_type,
                        kind: AdapterDegradationKind::ContextPaged,
                        response_field: "context",
                        destination_channel: channel.unwrap_or(ContextChannel::None.as_str()),
                        detail: None,
                    }),
                }
                Ok(())
            }) {
                Err(error) if error.is::<ContextError>() => error,
                rendered => {
                    let queue = match remainder.zip(variable) {
                        // An emptied queue stages null, which clears it.
                        Some((rows, variable)) => StagedEffects {
                            session_variables: Some(json!({
                                variable: if rows.is_empty() { Value::Null } else { json!(rows) },
                            })),
                            ..StagedEffects::default()
                        },
                        None => StagedEffects::default(),
                    };
                    return rendered.map(|response| RenderedDecision {
                        response,
                        context_shown: true,
                        step_notice_ids,
                        queue,
                    });
                }
            };
            let without_context = match native.to_native(bare, None, &mut |_| Ok(())) {
                Ok(denial) if encodes_denial(&denial) || agy && forces_continue(&denial) => {
                    Some(denial)
                }
                _ => rest.and_then(|rest| native.to_native(rest, None, &mut |_| Ok(())).ok()),
            };
            let Some(response) = without_context else {
                return Err(error);
            };
            // hooks.py:868-872. The error names context parts, never their text.
            tracing::warn!("hook execution failed: {error}");
            Ok(RenderedDecision {
                response,
                context_shown: false,
                step_notice_ids: Vec::new(),
                queue: StagedEffects::default(),
            })
        })
        .await
    }

    /// Renders a person's `answer` in the provider's grammar. It carries no context.
    pub(super) fn render_answer(
        &self,
        answer: HookResponse,
    ) -> Result<Map<String, Value>, AdapterExecutionError> {
        self.with_adapter(NodeCheckout::current(), move |native, _, _| {
            native.to_native(answer, None, &mut |_| Ok(()))
        })
    }

    /// The channel and variable of the hook's carried queue and its rows: the queue
    /// is absent without a carrier or when it cannot be read (degradation.py:168-221), so
    /// context that needs a second page keeps today's typed error.
    async fn carried_queue(
        &self,
        carrier: Option<(Uuid, &Pool)>,
    ) -> Option<(&'static str, Cow<'static, str>, Option<Vec<ContextPiece>>)> {
        let hook_type = self.envelope.hook_type.as_str();
        let channel = match self.kind {
            AdapterKind::ClaudeCode
            | AdapterKind::CodexHooks
            | AdapterKind::Agy
            | AdapterKind::Grok => provider_capabilities(&self.envelope.source)?
                .context_channel_for(hook_type)
                .as_str(),
            AdapterKind::Droid => DroidAdapter::context_channel(hook_type)?,
            AdapterKind::Git => return None,
        };
        let variable = carried_context_variable(channel)?;
        let read = match carrier {
            Some((session_id, pool)) => Some(
                pool.read_snapshot(async |tx| stored_or_default(tx, session_id, &variable).await)
                    .await,
            ),
            None => None,
        };
        let pending = carried_context(
            read,
            |read| read.map(Option::unwrap_or_default),
            |_| tracing::warn!("the carried context queue could not be read"),
        );
        Some((channel, variable, pending))
    }

    /// The permit of a Codex step, whose observations read files. The caller owns the
    /// deadline, so waiting for a permit adds no timeout.
    async fn codex_permit(&self) -> Result<Option<OwnedSemaphorePermit>, AdapterExecutionError> {
        let Some(codex) = &self.codex else {
            return Ok(None);
        };
        let permit = Arc::clone(&codex.permits)
            .acquire_owned()
            .await
            .map_err(|_| failed("the transcript service is closed"))?;
        Ok(Some(permit))
    }

    /// Runs a step that reads files, one with a permit, on the blocking pool. The permit
    /// moves into the step, so an abandoned delivery frees it when the step ends.
    async fn step<T: Send + 'static>(
        self: &Arc<Self>,
        permit: Option<OwnedSemaphorePermit>,
        step: impl FnOnce(&dyn Native, &AdapterDelivery<'_>, &Recorder<'_>) -> Result<T, NativeError>
        + Send
        + 'static,
    ) -> Result<T, AdapterExecutionError> {
        let checkout = NodeCheckout::current();
        let Some(permit) = permit else {
            return self.with_adapter(checkout, step);
        };
        let translator = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            translator.with_adapter(checkout, step)
        })
        .await
        .map_err(|_| failed("the adapter step did not finish"))?
    }

    fn with_adapter<T>(
        &self,
        mut backend: NodeCheckout,
        step: impl FnOnce(&dyn Native, &AdapterDelivery<'_>, &Recorder<'_>) -> Result<T, NativeError>,
    ) -> Result<T, AdapterExecutionError> {
        let delivery = self.delivery();
        let hook_type = self.envelope.hook_type.as_str();
        let cwd = self
            .envelope
            .input_data
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or("");
        let local = LocalCheckout::default();
        let mut reads = CheckoutReads::new(self.scope, cwd, &local, &mut backend);
        // Every adapter counts through this one sink. A hook its provider does not declare
        // counts as `unknown`, and no detail reaches the counter.
        let record = |degradation: AdapterDegradation<'_>| {
            let hook_type = provider_capabilities(degradation.provider)
                .and_then(|provider| provider.get_hook(degradation.hook_type))
                .map_or("unknown", |hook| hook.hook_name);
            count_adapter_degradation(
                self.telemetry,
                AdapterDegradation {
                    hook_type,
                    detail: None,
                    ..degradation
                },
            );
        };
        let result = match &self.codex {
            Some(codex) => {
                let observations =
                    (codex.port.0)(self.scope, self.hub, self.row.as_ref(), codex.limits);
                step(
                    &CodexAdapter::new(hook_type, self.scope, &mut reads, observations.as_ref())
                        .with_degradation_recorder(&record),
                    &delivery,
                    &record,
                )
            }
            None => match self.kind {
                AdapterKind::Grok => step(
                    &GrokStep {
                        hook_type,
                        scope: self.scope,
                        overflow: self.overflow.as_ref(),
                        reads: RefCell::new(&mut reads),
                        record: &record,
                    },
                    &delivery,
                    &record,
                ),
                AdapterKind::Droid => step(
                    &DroidStep {
                        hook_type,
                        scope: self.scope,
                        transcript: self.transcript.as_ref(),
                        reads: RefCell::new(&mut reads),
                        record: &record,
                    },
                    &delivery,
                    &record,
                ),
                AdapterKind::Agy => step(
                    &AgyStep {
                        hook: render_hook(&delivery),
                        scope: self.scope,
                        transcript: self.transcript.as_ref(),
                        reads: RefCell::new(&mut reads),
                        record: &record,
                    },
                    &delivery,
                    &record,
                ),
                _ => step(
                    &ClaudeAdapter::new(hook_type, self.scope, &mut reads)
                        .with_spill_reader(&|_| match &self.saved_result {
                            Ok(text) => Ok(text.clone()),
                            Err(error) => Err(error.kind().into()),
                        })
                        .with_degradation_recorder(&record),
                    &delivery,
                    &record,
                ),
            },
        };
        result.map_err(|error| failed(error.to_string()))
    }
}

/// The two adapter steps the binding runs, over any adapter.
trait Native {
    fn to_event(&self, delivery: &AdapterDelivery<'_>) -> Result<Option<HookEvent>, NativeError>;
    /// `pending` is the session's carried queue for the hook's channel, absent when none
    /// can be carried.
    fn to_native(
        &self,
        response: HookResponse,
        pending: Option<Vec<ContextPiece>>,
        effects: &mut ContextEffects<'_>,
    ) -> Result<Map<String, Value>, NativeError>;
}

impl Native for ClaudeAdapter<'_, '_, NodeCheckout> {
    fn to_event(&self, delivery: &AdapterDelivery<'_>) -> Result<Option<HookEvent>, NativeError> {
        self.translate_to_hook_event(delivery)
    }

    fn to_native(
        &self,
        response: HookResponse,
        pending: Option<Vec<ContextPiece>>,
        effects: &mut ContextEffects<'_>,
    ) -> Result<Map<String, Value>, NativeError> {
        self.render_with_context(response, pending, ADDITIONAL_CONTEXT_LIMIT, effects)
    }
}

impl Native for CodexAdapter<'_, '_, NodeCheckout> {
    fn to_event(&self, delivery: &AdapterDelivery<'_>) -> Result<Option<HookEvent>, NativeError> {
        self.translate_to_hook_event(delivery)
    }

    fn to_native(
        &self,
        response: HookResponse,
        pending: Option<Vec<ContextPiece>>,
        effects: &mut ContextEffects<'_>,
    ) -> Result<Map<String, Value>, NativeError> {
        self.render_with_context(response, pending, ADDITIONAL_CONTEXT_LIMIT, effects)
    }
}

/// Grok's steps. A root that cannot be held reads no overflow, so the result keeps its text.
struct GrokStep<'a, 'checkout> {
    hook_type: &'a str,
    scope: EpochScope,
    overflow: Option<&'a GrokOverflow>,
    reads: RefCell<&'a mut CheckoutReads<'checkout, NodeCheckout>>,
    record: &'a dyn Fn(AdapterDegradation<'_>),
}

impl Native for GrokStep<'_, '_> {
    fn to_event(&self, delivery: &AdapterDelivery<'_>) -> Result<Option<HookEvent>, NativeError> {
        let mut reads = self.reads.borrow_mut();
        let reader = self
            .overflow
            .and_then(|overflow| GrokSpillReader::new(&overflow.root, &overflow.session).ok());
        Ok(GrokAdapter::new(self.scope)
            .with_degradation_recorder(self.record)
            .translate_event(delivery, &mut reads, reader.as_ref())?)
    }

    fn to_native(
        &self,
        response: HookResponse,
        pending: Option<Vec<ContextPiece>>,
        effects: &mut ContextEffects<'_>,
    ) -> Result<Map<String, Value>, NativeError> {
        Ok(GrokAdapter::new(self.scope)
            .with_degradation_recorder(self.record)
            .render_with_context(
                self.hook_type,
                &response,
                pending,
                ADDITIONAL_CONTEXT_LIMIT,
                effects,
            )?)
    }
}

/// Droid's steps. Without its session's transcript it takes the no-transcript outcome.
struct DroidStep<'a, 'checkout> {
    hook_type: &'a str,
    scope: EpochScope,
    transcript: Option<&'a TranscriptRead>,
    reads: RefCell<&'a mut CheckoutReads<'checkout, NodeCheckout>>,
    record: &'a dyn Fn(AdapterDegradation<'_>),
}

impl Native for DroidStep<'_, '_> {
    fn to_event(&self, delivery: &AdapterDelivery<'_>) -> Result<Option<HookEvent>, NativeError> {
        let mut reads = self.reads.borrow_mut();
        let mut transcript = self.transcript.map(Transcript::new);
        let event = DroidAdapter::new(self.scope, &UnboundHelp)
            .with_degradation_recorder(self.record)
            .translate_event(delivery, &mut reads, transcript.as_mut())?;
        if let Some(event) = &event
            && event.event_type == HookEventType::SessionStart
            && event.session_id.is_empty()
        {
            let input_key_count = delivery.input_data.as_object().map_or(0, Map::len);
            tracing::warn!(input_key_count, "Droid SessionStart missing session id");
        }
        Ok(event)
    }

    fn to_native(
        &self,
        response: HookResponse,
        pending: Option<Vec<ContextPiece>>,
        effects: &mut ContextEffects<'_>,
    ) -> Result<Map<String, Value>, NativeError> {
        Ok(DroidAdapter::new(self.scope, &UnboundHelp)
            .with_degradation_recorder(self.record)
            .render_with_context(
                self.hook_type,
                &response,
                pending,
                ADDITIONAL_CONTEXT_LIMIT,
                effects,
            )?)
    }
}

/// AGY's steps. Without its session's transcript a first prompt keeps what it was sent with.
/// Its answer renders as the hook its passes answer.
struct AgyStep<'a, 'checkout> {
    hook: &'a str,
    scope: EpochScope,
    transcript: Option<&'a TranscriptRead>,
    reads: RefCell<&'a mut CheckoutReads<'checkout, NodeCheckout>>,
    record: &'a dyn Fn(AdapterDegradation<'_>),
}

impl Native for AgyStep<'_, '_> {
    fn to_event(&self, delivery: &AdapterDelivery<'_>) -> Result<Option<HookEvent>, NativeError> {
        let mut reads = self.reads.borrow_mut();
        let mut transcript = self.transcript.map(Transcript::new);
        Ok(
            AgyAdapter::new(self.scope, AgyAdmission::default(), &UnboundHelp)
                .with_degradation_recorder(self.record)
                .translate_event(delivery, &mut reads, transcript.as_mut())?,
        )
    }

    fn to_native(
        &self,
        response: HookResponse,
        pending: Option<Vec<ContextPiece>>,
        effects: &mut ContextEffects<'_>,
    ) -> Result<Map<String, Value>, NativeError> {
        Ok(
            AgyAdapter::new(self.scope, AgyAdmission::default(), &UnboundHelp)
                .with_degradation_recorder(self.record)
                .render_with_context(
                    self.hook,
                    &response,
                    pending,
                    ADDITIONAL_CONTEXT_LIMIT,
                    effects,
                )?,
        )
    }
}

/// The decision of `response` without its context, which always fits the provider's grammar.
pub(super) fn bare(response: &HookResponse) -> HookResponse {
    HookResponse {
        decision: response.decision,
        reason: response.reason.clone(),
        permission_decision: response.permission_decision,
        ..HookResponse::default()
    }
}

/// Whether a rendered AGY answer forces another turn.
pub(super) fn forces_continue(rendered: &Map<String, Value>) -> bool {
    rendered.get("terminationBehavior").and_then(Value::as_str) == Some("force_continue")
        || rendered.get("decision").and_then(Value::as_str) == Some("continue")
}

/// Help routing until HOOK-2 supplies the installed policy: every prompt stays as sent.
struct UnboundHelp;

impl HelpRouting for UnboundHelp {
    fn help_prefix(&self, _prompt: &str) -> Option<String> {
        None
    }

    fn rewrite_skill_expansion(&self, _expansion: &SkillExpansion<'_>) -> Option<String> {
        None
    }
}

#[cfg(test)]
#[path = "steps_tests.rs"]
mod tests;
