//! The completion pipeline: what a dispatched call's result goes through before the
//! gateway shapes it for the client, in D99's order.
//!
//! 1. The dispatched pair is checked against the call's authorized scope; a dispatch that
//!    ran with another session or project answers `DISPATCH_SCOPE_MISMATCH` and nothing
//!    below runs.
//! 2. When the call took the policy pass, its native or worker after phase runs with the
//!    scope's pair and authority. Its failure keeps the result.
//! 3. The result is classified; a failed result is never offloaded.
//! 4. When the served kind offloads, a large result is stored in the dispatch project and
//!    replaced by its retrieval envelope.
//!
//! The schema-lease latch runs after this, at the call entry, on what completion answered.

use std::sync::Arc;

use gobby_core::json::{COMPACT, Json, dumps};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::project::GLOBAL_PROJECT_ID;
use gobby_core::route_family::BoxFut;
use gobby_core::tool_outcomes::{ToolOutcomeStatus, classify_raw_tool_result};
use gobby_core::tool_results::config::resolve;
use gobby_core::tool_results::envelope::{
    IntentMatch, OffloadDecision, ResultForm, build_envelope, decide, too_large_envelope,
};
use gobby_core::tool_results::store::{
    SaveRequest, StoreError, bounded_intent, intent_matches, read_config, save,
};
use gobby_workflows::evidence::tool_errors::{redact_tokens, token_argument};
use serde_json::{Value, json};

use super::authority::{AuthorityClass, AuthorizedScope, DispatchedPair};
use super::dispatch::{CallContext, CanonicalCall, PostDispatch};
use super::preflight::{self, AfterRequest, Served, WorkerHandle};
use crate::front_door::hook_runtime::gateway_slot::GatewaySlot;
use crate::lifecycle::worker_channel::WorkerLink;
use crate::lifecycle::worker_handshake::WorkerChannel;

pub mod native_after;
use native_after::{ArmedNativeAfter, NativeAfterFailure, NativeAfterOutcome};

/// The error code of a dispatch that ran with a pair other than the authorized one.
pub const DISPATCH_SCOPE_MISMATCH: &str = "DISPATCH_SCOPE_MISMATCH";

/// The reads every caller may make with the same answer. Only their large results are stored
/// under the global project when the call has no dispatch project; Python stores every one.
const PUBLIC_READS: [(&str, &str); 2] = [
    ("gobby-config", "get_config_schema"),
    ("gobby-config", "get_config_values"),
];

/// One dispatched call as completion sees it.
pub struct CompletionInput<'a> {
    /// How the call reached the gateway.
    pub served: Served,
    /// The call's context.
    pub context: &'a CallContext,
    /// The call as the caller made it.
    pub caller: &'a CanonicalCall,
    /// The call as it was dispatched.
    pub fin: &'a CanonicalCall,
    /// The call's one authority and authorized pair.
    pub scope: &'a AuthorizedScope,
    /// The session and project the dispatch actually ran with.
    pub dispatched_pair: DispatchedPair<'a>,
    /// Whether the call reached its handler.
    pub dispatched: bool,
    /// Whether the call took the policy pass, so its after phase runs.
    pub enforce: bool,
    /// Whether a large result is offloaded.
    pub offload: bool,
    /// Whether the call carries the CLI-internal marker.
    pub cli_internal: bool,
    /// The caller's stated intent, which selects the envelope's matches.
    pub intent: Option<&'a str>,
    /// The dispatched result.
    pub result: Value,
    /// Which kind of value the result is, as the dispatch that produced it says.
    pub form: ResultForm,
    pub native_after: Option<ArmedNativeAfter>,
}

/// The completion pipeline as the gateway's post-dispatch hook: the after phase over the
/// worker exchange, and the offload store over the hub pool.
pub struct Completion<C = WorkerLink> {
    worker: WorkerHandle<C>,
    pool: Arc<Pool>,
    native_after: Option<Arc<GatewaySlot>>,
}

enum AfterPhase {
    Skipped,
    Worker(bool),
    Native(Result<NativeAfterOutcome, NativeAfterFailure>),
}

impl<C> Completion<C> {
    /// Completion sending after phases on the exchange `worker` publishes and storing
    /// offloaded results through `pool`.
    pub fn new(worker: WorkerHandle<C>, pool: Arc<Pool>) -> Self {
        Self {
            worker,
            pool,
            native_after: None,
        }
    }

    pub fn with_native_after(mut self, slot: Option<Arc<GatewaySlot>>) -> Self {
        self.native_after = slot;
        self
    }
}

impl<C: WorkerChannel + Send + 'static> Completion<C> {
    /// Runs the op's after phase for `input` with its scope's pair and authority. Whatever
    /// it answers, the result stands; a failure is logged. Answers whether the phase recorded
    /// the call's step completion; it records nothing itself.
    async fn after_phase(&self, input: &CompletionInput<'_>) -> bool {
        let request = AfterRequest {
            caller: input.caller.clone(),
            dispatched: input.fin.clone(),
            scope: input.scope.clone(),
            cli_internal: input.cli_internal,
            result_type: match input.form {
                ResultForm::CallToolResult => "call_tool_result",
                ResultForm::Plain if input.result.is_object() => "dict",
                ResultForm::Plain => "other",
            }
            .to_owned(),
            result: input.result.clone(),
        };
        let (failure, direct_completion) = match preflight::after(&self.worker, &request).await {
            Ok(reply) => {
                let completed = reply.direct_completion && reply.refused.is_none();
                (reply.refused.or(reply.after_error), completed)
            }
            Err(error) => (Some(format!("{error:?}")), false),
        };
        if failure.is_some() {
            tracing::warn!(
                server = %input.fin.server,
                tool = %input.fin.tool,
                "the after phase did not complete; the result stands"
            );
        }
        direct_completion
    }

    async fn run_after(
        &self,
        input: &CompletionInput<'_>,
        armed: Option<ArmedNativeAfter>,
    ) -> AfterPhase {
        match armed {
            Some(armed) => {
                let outcome = armed.evaluate(input).await;
                if let Err(failure) = &outcome {
                    tracing::warn!(
                        ?failure,
                        "the native after phase did not complete; the result stands"
                    );
                }
                AfterPhase::Native(outcome)
            }
            None if self.native_after.is_some() && input.context.operator_after.is_some() => {
                AfterPhase::Skipped
            }
            None => AfterPhase::Worker(self.after_phase(input).await),
        }
    }

    async fn finish_after(&self, input: &CompletionInput<'_>, after: AfterPhase) -> Option<Value> {
        match after {
            AfterPhase::Skipped => {}
            AfterPhase::Worker(mark) => mark_direct_completion(input, mark),
            AfterPhase::Native(Ok(outcome)) => mark_direct_completion(input, outcome.mark),
            AfterPhase::Native(Err(_)) => return self.publish_standing(input),
        }
        self.prepare_reply(input).await
    }

    fn publish_standing(&self, input: &CompletionInput<'_>) -> Option<Value> {
        if let Some(budget) = &input.context.request_budget {
            publish_inline_reply(budget, &input.result, input.form);
        }
        None
    }

    async fn prepare_reply(&self, input: &CompletionInput<'_>) -> Option<Value> {
        ReplyPreparation::prepare(
            &self.pool,
            ReplyPreparation {
                context: input.context,
                call: input.fin,
                project_id: input.scope.dispatch_project_id(),
                session_id: input.scope.session_id(),
                offload: input.offload,
                intent: input.intent,
                result: &input.result,
                form: input.form,
            },
        )
        .await
    }
}

/// Reply shaping after the call path has verified the dispatch project and session.
pub(super) struct ReplyPreparation<'a> {
    pub context: &'a CallContext,
    pub call: &'a CanonicalCall,
    pub project_id: Option<&'a str>,
    pub session_id: Option<&'a str>,
    pub offload: bool,
    pub intent: Option<&'a str>,
    pub result: &'a Value,
    pub form: ResultForm,
}

impl ReplyPreparation<'_> {
    /// The chunks of the stored result that match `intent`, best first.
    async fn matches(
        pool: &Pool,
        result_id: &str,
        intent: &str,
        limit: usize,
    ) -> Result<Vec<IntentMatch>, StoreError> {
        let client = pool.get().await.map_err(TransactionError::from)?;
        intent_matches(&**client, result_id, intent, limit).await
    }

    /// The envelope that replaces `input`'s successful result, or `None` when it stays
    /// inline: `_maybe_offload_sync` after its classification, storing in the scope's
    /// dispatch project and session.
    async fn offload(pool: &Pool, input: &Self) -> Option<Value> {
        let (server, tool) = (input.call.server.as_str(), input.call.tool.as_str());
        let client = match pool.get().await {
            Ok(client) => client,
            Err(_) => {
                tracing::warn!(%server, %tool, "offload store unreachable; result inline");
                return None;
            }
        };
        let cfg = match read_config(&**client).await {
            Ok(mut source) => resolve(&mut source).ok()?,
            Err(_) => {
                tracing::warn!(%server, %tool, "offload config unreadable; result inline");
                return None;
            }
        };
        // The save checks out its own connection, so this one goes back first.
        drop(client);
        let result = Json::from(input.result);
        let envelope = match decide(&cfg, server, tool, &result, input.form, false) {
            OffloadDecision::Inline => return None,
            OffloadDecision::TooLarge(serialized) => {
                let total = serialized.text.chars().count();
                too_large_envelope(&cfg, server, tool, &serialized, total)
            }
            OffloadDecision::Store(serialized) => {
                let total = serialized.text.chars().count();
                let project_id = input.project_id.or_else(|| {
                    PUBLIC_READS
                        .contains(&(server, tool))
                        .then_some(GLOBAL_PROJECT_ID)
                });
                let saved = match project_id {
                    Some(project_id) => {
                        let request = SaveRequest {
                            project_id,
                            session_id: input.session_id,
                            server_name: server,
                            tool_name: tool,
                            content: &serialized.text,
                            content_kind: serialized.content_kind,
                            total_chars: total,
                            chunk_chars: cfg.chunk_chars,
                        };
                        save(pool, &request).await
                    }
                    None => Err(StoreError::EmptyProject),
                };
                match saved {
                    Ok(stored) => {
                        let matches = match bounded_intent(input.intent) {
                            Some(intent) => Self::matches(
                                pool,
                                &stored.result_id,
                                &intent,
                                cfg.intent_match_limit,
                            )
                            .await
                            .inspect_err(|_| {
                                tracing::warn!(%server, %tool, "intent search failed");
                            })
                            .ok(),
                            None => None,
                        };
                        build_envelope(
                            &cfg,
                            server,
                            tool,
                            &serialized,
                            total,
                            total,
                            Some(&stored.result_id),
                            matches.as_deref(),
                        )
                    }
                    Err(_) => {
                        tracing::warn!(%server, %tool, "result store failed");
                        build_envelope(&cfg, server, tool, &serialized, total, 0, None, None)
                    }
                }
            }
        };
        let decoded: Result<Value, String> = dumps(&envelope, COMPACT)
            .map_err(|error| format!("{error:?}"))
            .and_then(|text| serde_json::from_str(&text).map_err(|error| error.to_string()));
        decoded
            .inspect_err(|_| {
                tracing::warn!(%server, %tool, "offload envelope not encodable; result inline");
            })
            .ok()
    }

    pub(super) async fn prepare(pool: &Pool, input: Self) -> Option<Value> {
        let failed = classify_raw_tool_result(input.result).status == ToolOutcomeStatus::Failed;
        let offloaded = if input.offload && !failed {
            Self::offload(pool, &input).await
        } else {
            None
        };
        if let Some(budget) = &input.context.request_budget {
            if let Some(envelope) = &offloaded {
                budget.publish_reply(envelope, false);
            } else {
                publish_inline_reply(budget, input.result, input.form);
            }
        }
        offloaded
    }
}

/// Records the call's gateway step completion, before any reply is prepared, when the after
/// phase made one and the policy pass offered where to record it.
fn mark_direct_completion(input: &CompletionInput<'_>, completed: bool) {
    if completed && let Some(target) = input.context.direct_completion() {
        target.mark();
    }
}

/// The failure a call answers when its dispatch ran with a pair other than the authorized
/// one. It is not an argument refusal, so it latches no schema lease.
fn scope_mismatch(call: &CanonicalCall) -> Value {
    json!({
        "success": false,
        "error": "the call ran; dispatch scope mismatch",
        "error_code": DISPATCH_SCOPE_MISMATCH,
        "server_name": call.server,
        "tool_name": call.tool,
    })
}

impl<C: WorkerChannel + Send + 'static> PostDispatch for Completion<C> {
    fn arm_native<'a>(
        &'a self,
        finish: &'a Finish<'_>,
    ) -> BoxFut<'a, Result<Option<ArmedNativeAfter>, Value>> {
        Box::pin(async move {
            // Only the native MCP transport can supply the operator's verified owner
            // and selected session. Other operator calls retain their worker after path.
            if finish.context.operator_after.is_none()
                && finish
                    .context
                    .effect_authority
                    .as_ref()
                    .is_some_and(|authority| {
                        matches!(
                            authority.class(),
                            AuthorityClass::ApiKey | AuthorityClass::Browser
                        )
                    })
            {
                return Ok(None);
            }
            match self.native_after.as_deref().filter(|_| finish.enforce) {
                Some(slot) => ArmedNativeAfter::arm(slot, finish).await,
                None => Ok(None),
            }
        })
    }

    /// Completion observes nothing outside [`PostDispatch::complete`].
    fn after<'a>(
        &'a self,
        _ctx: &'a CallContext,
        _call: &'a CanonicalCall,
        _result: &'a Value,
    ) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }

    fn complete<'a>(&'a self, mut input: CompletionInput<'a>) -> BoxFut<'a, Value> {
        Box::pin(async move {
            if !input.dispatched {
                return input.result;
            }
            // Nothing below reads the dispatched pair; every later step reads the scope.
            if input
                .scope
                .check_dispatched(&input.dispatched_pair)
                .is_err()
            {
                tracing::warn!(
                    server = %input.fin.server,
                    tool = %input.fin.tool,
                    authorized_session = ?input.scope.session_id(),
                    authorized_project = ?input.scope.dispatch_project_id(),
                    dispatched_session = ?input.dispatched_pair.session_id,
                    dispatched_project = ?input.dispatched_pair.project_id,
                    "dispatch scope mismatch"
                );
                return scope_mismatch(input.fin);
            }
            let budget = input.context.request_budget.as_ref();
            if let Some(budget) = budget {
                budget.result_known();
            }
            let offloaded = if input.enforce {
                let armed = input.native_after.take();
                let native = armed.is_some();
                let after = self.run_after(&input, armed);
                if let Some(prepare_at) = budget.and_then(|budget| budget.prepare_reply_at()) {
                    // Keep normal after-before-offload ordering while there is time to do so.
                    // If after is still blocked, prepare the verified reply and resume the
                    // same future. The detached dispatch still owns both operations.
                    tokio::pin!(after);
                    tokio::select! {
                        biased;
                        completed = &mut after => {
                            self.finish_after(&input, completed).await
                        }
                        () = tokio::time::sleep_until(prepare_at) => {
                            // The reply is published before after answers, so the provider's
                            // after-tool may already have run: a late completion is not marked.
                            let prepare = async {
                                if native {
                                    // No offload without a completed native authority check.
                                    self.publish_standing(&input)
                                } else {
                                    self.prepare_reply(&input).await
                                }
                            };
                            let (reply, _late) = tokio::join!(prepare, after);
                            reply
                        }
                    }
                } else {
                    self.finish_after(&input, after.await).await
                }
            } else {
                self.prepare_reply(&input).await
            };
            offloaded.unwrap_or(input.result)
        })
    }
}

/// How a call entry completes one dispatched Native call.
pub struct Finish<'a> {
    pub served: Served,
    pub context: &'a CallContext,
    pub caller: &'a CanonicalCall,
    pub fin: &'a CanonicalCall,
    /// The session and project the handler was given.
    pub dispatched_pair: DispatchedPair<'a>,
    pub enforce: bool,
    pub offload: bool,
    pub cli_internal: bool,
    pub intent: Option<&'a str>,
    /// Which kind of value the dispatched result is.
    pub form: ResultForm,
}

/// What `hook` makes of `result`: the full completion when the call carries an authorized
/// scope, else the hook's observation of the unchanged result.
pub async fn finish(hook: &dyn PostDispatch, finish: Finish<'_>, result: Value) -> Value {
    complete(hook, finish, result, None).await
}

/// Redacts, in the string values of `result`, a `token` argument that policy put into the call.
/// A token the caller sent stays, because the caller already has it.
fn hide_supplied_token(finish: &Finish<'_>, result: &mut Value) {
    let supplied = token_argument(&finish.fin.arguments);
    if supplied.is_some() && supplied != token_argument(&finish.caller.arguments) {
        redact_strings(result, supplied);
    }
}

fn redact_strings(value: &mut Value, token: Option<&str>) {
    match value {
        Value::String(text) => *text = redact_tokens(text, [token]),
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| redact_strings(item, token)),
        Value::Object(fields) => fields
            .values_mut()
            .for_each(|field| redact_strings(field, token)),
        _ => {}
    }
}

/// [`finish`] for a natively served call. Every reader of the result, the caller included, gets
/// it without a token that policy supplied.
pub(super) async fn finish_native(
    hook: &dyn PostDispatch,
    finish: Finish<'_>,
    mut result: Value,
    native_after: Option<ArmedNativeAfter>,
) -> Value {
    hide_supplied_token(&finish, &mut result);
    complete(hook, finish, result, native_after).await
}

async fn complete(
    hook: &dyn PostDispatch,
    finish: Finish<'_>,
    result: Value,
    native_after: Option<ArmedNativeAfter>,
) -> Value {
    let Some(scope) = finish.context.authorized_scope.get() else {
        hook.after(finish.context, finish.fin, &result).await;
        return result;
    };
    hook.complete(CompletionInput {
        served: finish.served,
        context: finish.context,
        caller: finish.caller,
        fin: finish.fin,
        scope,
        dispatched_pair: finish.dispatched_pair,
        dispatched: true,
        enforce: finish.enforce,
        offload: finish.offload,
        cli_internal: finish.cli_internal,
        intent: finish.intent,
        result,
        form: finish.form,
        native_after,
    })
    .await
}

#[cfg(test)]
#[path = "completion/tests.rs"]
mod tests;

pub(super) fn publish_inline_reply(
    budget: &super::request_budget::RequestBudget,
    result: &Value,
    form: ResultForm,
) {
    let tool_result = matches!(form, ResultForm::CallToolResult)
        && result.get("content").is_some_and(Value::is_array)
        && result.get("error_code").is_none();
    budget.publish_reply(result, tool_result);
}
