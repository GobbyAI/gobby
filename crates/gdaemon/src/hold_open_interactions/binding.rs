//! The hold-open lane's [`Interactions`] over the pending interaction store, and the one place
//! that builds that store.
//!
//! Dormant: only the web-chat start calls [`bind`]'s work, and serve composes that start behind
//! `pending_interaction_cut`, which is off. A start without a production [`ConversationLookup`]
//! binds nothing; a tool held without one would wait where no client could see it.

use std::sync::Arc;

use anyhow::anyhow;
use gobby_core::family::Extensions;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use gobby_agents::turn::TurnReducer;
use gobby_comms::telegram_questions::TelegramQuestionController;

use super::question::QuestionInteractions;
use super::{
    ConnectionFrames, ConversationLookup, Held, IngressAuthority, NewInteraction, PendingContext,
    PendingInteractionStore, PendingToolFrames, pending_tool_frame,
};
use crate::front_door::hook_execution::lanes::{HoldAdmission, Interactions};
use crate::front_door::hook_runtime::hold_open::{Hook, Interaction};

/// Python's default `timeout_seconds`; the hook route passes no other.
pub(crate) const TIMEOUT_SECONDS: u32 = 300;

/// Holds a web-chat tool or question in the store until it is answered, a port of the create,
/// broadcast and wait steps of `hook_hold_open.py`. Answers are the store's, unchanged, and the
/// lane maps the decision. The store enters and resolves the session's turn wait itself.
///
/// An error is fixed text. The store's cause stays out of it, because the lane's caller may
/// log or return it.
///
/// Publishing is best effort, as in Python: a refused publish leaves the tool held until it is
/// answered or times out.
pub struct NativeInteractions {
    pub(super) store: Arc<PendingInteractionStore>,
    frames: PendingToolFrames,
    questions: Option<Arc<TelegramQuestionController>>,
}

impl NativeInteractions {
    pub fn new(store: Arc<PendingInteractionStore>, frames: PendingToolFrames) -> Self {
        Self {
            store,
            frames,
            questions: None,
        }
    }

    /// Asks a terminal session's questions through `questions`. [`bind`] leaves it out.
    pub fn with_questions(self, questions: Arc<TelegramQuestionController>) -> Self {
        Self {
            questions: Some(questions),
            ..self
        }
    }

    async fn create(
        &self,
        request: NewInteraction<'_>,
        admitted: Option<(
            &super::IngressAuthority,
            tokio::time::Instant,
            std::time::Duration,
        )>,
    ) -> anyhow::Result<Held> {
        match admitted {
            Some((proof, deadline, write_timeout)) => {
                self.store
                    .create_admitted(request, proof.clone(), deadline, write_timeout)
                    .await
            }
            None => self.store.create(request).await,
        }
        .map_err(|_| anyhow!("pending interaction could not be stored"))
    }

    pub(super) async fn resolve_with(
        &self,
        session: Uuid,
        source: &str,
        interaction: Interaction<'_>,
        admitted: Option<(
            &super::IngressAuthority,
            tokio::time::Instant,
            std::time::Duration,
        )>,
    ) -> anyhow::Result<Value> {
        let held = match interaction {
            Interaction::Tool { name, arguments } => {
                let payload = json!({"tool_name": name, "arguments": arguments});
                let held = self
                    .create(
                        NewInteraction {
                            session_id: session,
                            kind: "tool",
                            provider: source,
                            tool_name: Some(name),
                            payload: &payload,
                            timeout_seconds: TIMEOUT_SECONDS,
                        },
                        admitted,
                    )
                    .await?;
                let frame = pending_tool_frame(session, held.id(), name, arguments);
                self.frames.publish(session, &frame);
                held
            }
            Interaction::Question { question } => {
                let payload = json!({"question": question});
                self.create(
                    NewInteraction {
                        session_id: session,
                        kind: "ask_user",
                        provider: source,
                        tool_name: None,
                        payload: &payload,
                        timeout_seconds: TIMEOUT_SECONDS,
                    },
                    admitted,
                )
                .await?
            }
        };
        Ok(held.wait().await)
    }
}

impl Interactions for NativeInteractions {
    fn pending_count(&self, session: Uuid) -> BoxFut<'_, anyhow::Result<usize>> {
        Box::pin(async move {
            if !self.store.available() {
                return Err(super::HoldAuthorityUnavailable.into());
            }
            let count = self
                .store
                .count_pending(session)
                .await
                .map_err(|_| anyhow!("pending interactions could not be counted"))?;
            Ok(usize::try_from(count)?)
        })
    }

    fn resolve<'a>(
        &'a self,
        session: Uuid,
        source: &'a str,
        interaction: Interaction<'a>,
        authority: Option<&'a gobby_ingress::adapter_execution::InteractionAuthority>,
        deadline: tokio::time::Instant,
        write_timeout: std::time::Duration,
    ) -> BoxFut<'a, anyhow::Result<Value>> {
        Box::pin(async move {
            let proof = authority
                .and_then(|authority| authority.proof::<super::IngressAuthority>())
                .ok_or(super::HoldAuthorityUnavailable)?;
            self.resolve_with(
                session,
                source,
                interaction,
                Some((proof, deadline, write_timeout)),
            )
            .await
            .map_err(|_| super::HoldAuthorityUnavailable.into())
        })
    }

    /// Asks a terminal session's question in Telegram under the delivery's own proof. `None`
    /// leaves the terminal's prompt to decide: no controller is bound (N4), the delivery has no
    /// proof, nobody answered in time, or anything failed. The caller would refuse the tool on
    /// an error, so a failed question is only logged.
    ///
    /// The finished tool needs no proof, because it can only end a wait.
    fn terminal_question<'a>(
        &'a self,
        session: Uuid,
        hook: Hook,
        call_id: &'a str,
        arguments: &'a Map<String, Value>,
        admission: HoldAdmission<'a>,
    ) -> BoxFut<'a, anyhow::Result<Option<Value>>> {
        Box::pin(async move {
            let Some(questions) = &self.questions else {
                return Ok(None);
            };
            let input = Value::Object(arguments.clone());
            match hook {
                Hook::Permission => {
                    let proof = admission
                        .authority
                        .and_then(|authority| authority.proof::<IngressAuthority>());
                    let Some(proof) = proof else {
                        return Ok(None);
                    };
                    let pending = Arc::new(QuestionInteractions {
                        store: Arc::clone(&self.store),
                        proof: proof.clone(),
                        deadline: admission.deadline,
                        write_timeout: admission.write_timeout,
                    });
                    let ask = questions.ask(pending, session, call_id, &input);
                    let asked = match proof {
                        IngressAuthority::Native(capture) => capture.clone().scope(ask).await,
                        IngressAuthority::Worker(_) => ask.await,
                    };
                    Ok(asked.unwrap_or_else(|_| {
                        tracing::warn!("a terminal question could not be asked in Telegram");
                        None
                    }))
                }
                Hook::AfterTool => {
                    questions
                        .terminal_answer(session, call_id, &input)
                        .await
                        .map_err(|_| anyhow!("the terminal question could not be settled"))?;
                    Ok(None)
                }
                Hook::BeforeTool | Hook::AskUser => Ok(None),
            }
        })
    }
}

/// What [`bind`] built.
pub struct Bound {
    pub interactions: Arc<NativeInteractions>,
    /// The rows the startup expiry expired. The store has already abandoned their turn waits.
    pub expired: Vec<PendingContext>,
}

/// Builds the process's one store, expires every row an earlier process left pending, and
/// inserts that same store into `extensions` for the web decision host.
///
/// Without a conversation lookup it answers `None`, touches no row and inserts nothing. A failed
/// expiry is logged and answers [`StartupExpiryFailed`] before anything is inserted or bound, so
/// no store serves a hold an earlier process left behind. Python's startup still binds after a
/// failed expiry; this is named difference N-27031-1 (#26936 item 13).
///
/// The expiry covers every pending row in the hub, so exactly one owner may run it: the
/// `pending_interaction_expire` startup work belongs to this call or to a pre-spawn slot, never
/// both. Never call this while a Python worker still serves `pending_interactions`; it would
/// expire the holds that worker's clients are waiting on.
pub async fn bind(
    pool: Arc<Pool>,
    connections: Arc<dyn ConnectionFrames>,
    lookup: Option<Arc<dyn ConversationLookup>>,
    turns: Arc<dyn TurnReducer>,
    extensions: &mut Extensions,
) -> Result<Option<Bound>, StartupExpiryFailed> {
    bind_within(
        pool,
        connections,
        lookup,
        turns,
        None,
        extensions,
        super::store::DEFAULT_WRITE_TIMEOUT,
    )
    .await
}

pub(super) async fn bind_within(
    pool: Arc<Pool>,
    connections: Arc<dyn ConnectionFrames>,
    lookup: Option<Arc<dyn ConversationLookup>>,
    turns: Arc<dyn TurnReducer>,
    questions: Option<Arc<TelegramQuestionController>>,
    extensions: &mut Extensions,
    write_timeout: std::time::Duration,
) -> Result<Option<Bound>, StartupExpiryFailed> {
    let Some(lookup) = lookup else {
        return Ok(None);
    };
    let store = PendingInteractionStore::new(pool, turns);
    let expired = store
        .expire_all_pending_within(write_timeout)
        .await
        .map_err(|_| {
            tracing::warn!("pending interactions could not be expired at startup");
            StartupExpiryFailed
        })?;
    extensions.insert_shared(Arc::clone(&store));
    let frames = PendingToolFrames::new(connections, Some(lookup));
    let mut interactions = NativeInteractions::new(store, frames);
    if let Some(questions) = questions {
        interactions = interactions.with_questions(questions);
    }
    Ok(Some(Bound {
        interactions: Arc::new(interactions),
        expired,
    }))
}

/// The startup expiry failed, so nothing was bound or published. Fixed text: the store's cause
/// stays out of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartupExpiryFailed;

impl std::fmt::Display for StartupExpiryFailed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("pending interactions could not be expired at startup")
    }
}

impl std::error::Error for StartupExpiryFailed {}
