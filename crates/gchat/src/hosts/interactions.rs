//! Interaction requests scoped to the currently running turn.
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::admission::Caller;
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::time::{Instant, timeout_at};

use super::ChatHosts;
use super::state::{Callbacks, Session, SessionWrite};
use crate::turn_hooks::ToolRefusal;
use crate::ws_config::ChatMode;
use crate::ws_decisions::{
    ChatDecision, DecisionError, DecisionHost, DecisionOutcome, DecisionRequest, PlanDecision,
    ToolDecision,
};
use crate::ws_heartbeat::caller_permits;
use crate::ws_reconnect::{ReconnectHost, ReconnectPlan, ReconnectSnapshot};
use crate::ws_turn::TurnIdentity;

pub const APPROVAL_LIMIT: Duration = Duration::from_secs(300);
pub const PLAN_LIMIT: Duration = Duration::from_secs(600);
pub const QUESTION_LIMIT: Duration = Duration::from_secs(600);
pub const PERSIST_LIMIT: Duration = Duration::from_secs(5);
/// The error a question returns in place of its answers when its time is up.
pub(crate) const QUESTION_TIMED_OUT: &str = "Timed out waiting for user response";

#[derive(PartialEq, Eq)]
pub enum PlanOutcome {
    Approved,
    Changes(Option<String>),
    TimedOut,
}

impl fmt::Debug for PlanOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Approved => "Approved",
            Self::Changes(_) => "Changes",
            Self::TimedOut => "TimedOut",
        })
    }
}

pub fn extract_marked_plan(text: &str) -> Option<&str> {
    const START: &str = "<proposed_plan>";
    let lower = text.to_ascii_lowercase();
    let start = lower.find(START)? + START.len();
    let end = lower[start..]
        .find("</proposed_plan>")
        .map_or(text.len(), |n| start + n);
    Some(text[start..end].trim())
}

pub fn should_supersede_pending_plan(
    current: Option<(&str, bool)>,
    text: &str,
    structured: bool,
) -> bool {
    current.is_none_or(|(old, was_structured)| {
        old != text
            && (structured || (!was_structured && text.chars().count() >= old.chars().count()))
    })
}

#[derive(Default)]
pub struct PlanState {
    pending_mode: Option<ChatMode>,
    pub(super) approved: bool,
    pub(super) feedback: Option<Arc<str>>,
}

impl PlanState {
    pub fn set_mode(&mut self, mode: ChatMode) {
        self.approved = false;
        self.clear_feedback();
        if mode == ChatMode::Plan {
            self.pending_mode = None;
        }
    }

    pub fn request_changes(&mut self, feedback: Option<&str>) {
        self.clear_approval();
        self.feedback = feedback.map(Arc::from);
    }

    pub(super) fn clear_approval(&mut self) {
        self.approved = false;
        self.pending_mode = None;
    }

    pub fn clear_feedback(&mut self) {
        self.feedback = None;
    }

    pub fn approve(&mut self, mode: ChatMode) {
        self.approved = true;
        self.pending_mode = Some(mode);
        self.clear_feedback();
    }

    #[cfg(test)]
    pub fn context(&self, mode: ChatMode) -> Option<String> {
        managed_mode_context(mode, self.approved, self.feedback.as_deref())
    }

    pub fn take_approved_mode(&mut self, mode: ChatMode) -> Option<ChatMode> {
        if mode == ChatMode::Plan {
            return None;
        }
        self.pending_mode.take()
    }
}

pub(super) fn managed_mode_context(
    mode: ChatMode,
    approved: bool,
    feedback: Option<&str>,
) -> Option<String> {
    if mode != ChatMode::Plan {
        return None;
    }
    if approved {
        return Some(
            concat!(
                "<plan-mode status=\"approved\">\n",
                "The user has approved your plan, but you are still in PLAN MODE.\n",
                "Do not execute changes until the session is explicitly switched to YOLO.\n",
                "</plan-mode>"
            )
            .into(),
        );
    }
    let mut context = String::from(concat!(
        "<plan-mode status=\"active\">\n",
        "You are in PLAN MODE. Your role is to research and design, not execute.\n\n",
        "ALLOWED: Read, Glob, Grep, gcode via Bash for code navigation (gcode outline/search/symbol), read-only Bash (ls, cat, grep, git status/log/diff, find)\n",
        "BLOCKED: Edit, Write, NotebookEdit, write/destructive Bash/exec_command\n\n",
        "Answer questions normally. Only produce a plan when the user asks you to plan, design, or build something.\n\n",
        "When you do present a plan, structure it with:\n",
        "1. Summary of changes needed\n",
        "2. Files to modify and what changes to make\n",
        "3. Implementation order\n",
        "4. Verification steps\n\n",
        "When you present a plan as message text, the message MUST use this exact format:\n",
        "<proposed_plan>\n...the full plan...\n</proposed_plan>\n",
        "Without the <proposed_plan> wrapper the plan cannot reach the user's approval UI and is lost. Never wrap answers or status text in these tags.\n",
        "A plan delivered through a structured plan tool (ExitSpecMode, plan_update) is submitted as plain content — no tags.\n",
        "The user will approve or request changes via the chat UI.\n\n"
    ));
    if let Some(feedback) = feedback {
        context.push_str("USER FEEDBACK on previous plan:\n");
        context.push_str(feedback);
        context.push_str("\nAddress the feedback and present the revised plan. Prose plans go wrapped in <proposed_plan> tags again; structured plan tools (ExitSpecMode, plan_update) submit plain content.\n");
    }
    context.push_str("</plan-mode>");
    Some(context)
}

enum Kind {
    Tool { key: String, input: ApprovalInput },
    Question(Value),
    Plan(ReconnectPlan),
}

enum ApprovalInput {
    Paired(Option<serde_json::Map<String, Value>>),
    WithoutCall(serde_json::Map<String, Value>),
}

impl ApprovalInput {
    fn arguments(&self) -> Option<&serde_json::Map<String, Value>> {
        match self {
            Self::Paired(arguments) => arguments.as_ref(),
            Self::WithoutCall(arguments) => Some(arguments),
        }
    }
}

enum Reply {
    Allowed,
    ApprovalUnconfirmed,
    Answer(Value),
    Plan(PlanOutcome),
}

pub(super) struct Pending {
    kind: Kind,
    turn: Arc<()>,
    reply: oneshot::Sender<Reply>,
    token: Arc<()>,
}

impl ChatHosts {
    pub async fn release_plan_as_changes(&self, target: &TurnIdentity) {
        let _gate = self.registry.lock(target).await;
        let Some(session) = self.session(target) else {
            return;
        };
        let mut state = session.state();
        let mut released = false;
        for (_, decision) in state
            .pending
            .extract_if(|_, pending| matches!(pending.kind, Kind::Plan(_)))
        {
            released |= decision
                .reply
                .send(Reply::Plan(PlanOutcome::Changes(None)))
                .is_ok();
        }
        if released {
            state.plan.request_changes(None);
        }
    }
}

struct Registration<'a> {
    session: &'a Session,
    id: &'a str,
    token: Arc<()>,
    close_without_call: Option<&'a Arc<()>>,
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        let mut state = self.session.state();
        let pending = state
            .pending
            .get(self.id)
            .is_some_and(|entry| Arc::ptr_eq(&entry.token, &self.token));
        let removed = if pending {
            state.pending.remove(self.id)
        } else {
            None
        };
        if let Some(turn) = removed
            .as_ref()
            .map(|entry| &entry.turn)
            .or(self.close_without_call)
            && let Some(hooks) = state.current_hooks(turn)
        {
            hooks.with_notifications(|state, notifications| {
                notifications.remove_approval(state, &self.token);
            });
        }
    }
}

impl Session {
    async fn wait(
        &self,
        turn: &Arc<()>,
        request_id: &str,
        id: &str,
        kind: Kind,
        limit: Duration,
    ) -> Result<Option<Reply>, ToolRefusal> {
        let (reply, mut receiver) = oneshot::channel();
        let token = Arc::new(());
        let close_without_call = matches!(
            &kind,
            Kind::Tool {
                input: ApprovalInput::WithoutCall(_),
                ..
            }
        )
        .then_some(turn);
        {
            let mut state = self.state();
            let duplicate = state.pending.values().any(|entry| {
                matches!(
                    (&entry.kind, &kind),
                    (Kind::Plan(_), Kind::Plan(_)) | (Kind::Question(_), Kind::Question(_))
                )
            });
            if !state.matches_callback(turn, request_id)
                || id.is_empty()
                || state.pending.contains_key(id)
                || duplicate
            {
                return Err(ToolRefusal::Stopped);
            }
            if let Some(hooks) = state.current_hooks(turn) {
                hooks.with_notifications(|state, notifications| match &kind {
                    Kind::Tool { key, input } => notifications.pending_approval(
                        state,
                        id,
                        key,
                        Arc::clone(&token),
                        input.arguments(),
                        matches!(input, ApprovalInput::WithoutCall(_)),
                    ),
                    Kind::Plan(plan) => notifications.pending_plan(state, plan),
                    Kind::Question(_) => {}
                });
            }
            state.pending.insert(
                id.into(),
                Pending {
                    kind,
                    turn: turn.clone(),
                    reply,
                    token: token.clone(),
                },
            );
        }
        let registration = Registration {
            session: self,
            id,
            token,
            close_without_call,
        };
        // Shutdown can close the channel after the timer's runtime has gone away.
        tokio::select! {
            biased;
            result = &mut receiver => result.map(Some).map_err(|_| ToolRefusal::Stopped),
            () = tokio::time::sleep(limit) => {
                {
                    let mut state = self.state();
                    if !state.is_live(turn) {
                        return Err(ToolRefusal::Stopped);
                    }
                    if state.pending.get(id).is_some_and(|entry| Arc::ptr_eq(&entry.token, &registration.token)) {
                        state.pending.remove(id);
                        if let Some(hooks) = state.current_hooks(turn) {
                            hooks.with_notifications(|state, notifications| {
                                notifications.remove_approval(state, &registration.token);
                            });
                        }
                        return Ok(None);
                    }
                }
                receiver.await.map(Some).map_err(|_| ToolRefusal::Stopped)
            }
        }
    }
}

impl Callbacks {
    pub async fn approval(&self, turn: &str, id: &str, key: &str) -> Result<(), ToolRefusal> {
        self.wait_for_approval(turn, id, key, ApprovalInput::Paired(None))
            .await
    }

    /// Ask approval for the replacement input that the paired provider call will execute.
    pub async fn approval_with_replaced_input(
        &self,
        turn: &str,
        id: &str,
        key: &str,
        arguments: serde_json::Map<String, Value>,
    ) -> Result<(), ToolRefusal> {
        self.wait_for_approval(turn, id, key, ApprovalInput::Paired(Some(arguments)))
            .await
    }

    async fn wait_for_approval(
        &self,
        turn: &str,
        id: &str,
        key: &str,
        input: ApprovalInput,
    ) -> Result<(), ToolRefusal> {
        let session = self.session.upgrade().ok_or(ToolRefusal::Stopped)?;
        match session
            .wait(
                &self.token,
                turn,
                id,
                Kind::Tool {
                    key: key.into(),
                    input,
                },
                APPROVAL_LIMIT,
            )
            .await?
        {
            Some(Reply::Allowed) => Ok(()),
            Some(Reply::ApprovalUnconfirmed) => Err(ToolRefusal::ApprovalUnconfirmed),
            _ => Err(ToolRefusal::Stopped),
        }
    }

    /// Requests approval for a tool whose call event will be omitted by the host.
    /// The arguments must be the inputs released by an affirmative decision.
    pub async fn approval_without_call(
        &self,
        turn: &str,
        id: &str,
        key: &str,
        arguments: serde_json::Map<String, Value>,
    ) -> Result<(), ToolRefusal> {
        self.wait_for_approval(turn, id, key, ApprovalInput::WithoutCall(arguments))
            .await
    }

    pub async fn plan(
        &self,
        turn: &str,
        id: &str,
        plan: ReconnectPlan,
    ) -> Result<PlanOutcome, ToolRefusal> {
        let session = self.session.upgrade().ok_or(ToolRefusal::Stopped)?;
        match session
            .wait(&self.token, turn, id, Kind::Plan(plan), PLAN_LIMIT)
            .await?
        {
            Some(Reply::Plan(outcome)) => Ok(outcome),
            None => {
                let _ = session.ports.plan_timed_out(&session.target).await;
                session.interrupt_turn(&self.token).await;
                Ok(PlanOutcome::TimedOut)
            }
            _ => Err(ToolRefusal::Stopped),
        }
    }

    pub async fn question(
        &self,
        turn: &str,
        id: &str,
        input: Value,
        can_replace: bool,
    ) -> Result<Value, ToolRefusal> {
        if !can_replace {
            return Err(ToolRefusal::Item);
        }
        let questions = input
            .get("questions")
            .filter(|value| value.is_array())
            .ok_or(ToolRefusal::Item)?;
        let session = self.session.upgrade().ok_or(ToolRefusal::Stopped)?;
        let answers = match session
            .wait(
                &self.token,
                turn,
                id,
                Kind::Question(questions.clone()),
                QUESTION_LIMIT,
            )
            .await?
        {
            Some(Reply::Answer(answers)) => answers,
            None => json!({"error": QUESTION_TIMED_OUT}),
            _ => return Err(ToolRefusal::Stopped),
        };
        Ok(json!({"questions":questions,"answers":answers}))
    }
}

impl DecisionHost for ChatHosts {
    fn resolve<'a>(
        &'a self,
        caller: &'a Caller,
        request: DecisionRequest<'a>,
    ) -> BoxFut<'a, Result<DecisionOutcome, DecisionError>> {
        Box::pin(async move {
            let Some(conversation) = request.conversation_id else {
                return Ok(DecisionOutcome::NotPending);
            };
            let target = TurnIdentity {
                conversation_id: conversation.into(),
                project_id: request.project_id.into(),
                session_id: request.session_id.into(),
            };
            if !caller_permits(caller, Some(request.project_id), Some(request.session_id)) {
                return Ok(DecisionOutcome::NotPending);
            }
            let Some(session) = self.session(&target) else {
                return Ok(DecisionOutcome::NotPending);
            };
            let persist = {
                let mut state = session.state();
                let id = match request.decision {
                    ChatDecision::Tool { tool_call_id, .. }
                    | ChatDecision::Answer { tool_call_id, .. } => tool_call_id,
                    ChatDecision::Plan { tool_call_id, .. } => tool_call_id.unwrap_or("review"),
                };
                let Some(entry) = state.pending.get(id) else {
                    return Ok(DecisionOutcome::NotPending);
                };
                if !matches!(
                    (&entry.kind, request.decision),
                    (Kind::Tool { .. }, ChatDecision::Tool { .. })
                        | (Kind::Question(_), ChatDecision::Answer { .. })
                        | (Kind::Plan(_), ChatDecision::Plan { .. })
                ) {
                    return Ok(DecisionOutcome::NotPending);
                }
                let Some(Pending {
                    kind,
                    turn,
                    reply,
                    token,
                }) = state.pending.remove(id)
                else {
                    return Ok(DecisionOutcome::NotPending);
                };
                match request.decision {
                    ChatDecision::Tool {
                        decision: ToolDecision::ApproveAlways,
                        ..
                    } => {
                        let Kind::Tool { key, .. } = kind else {
                            return Ok(DecisionOutcome::NotPending);
                        };
                        state.writes += 1;
                        let write = SessionWrite(session.clone());
                        let deadline = Instant::now() + PERSIST_LIMIT;
                        // A shutting-down runtime may drop the write task inside spawn.
                        drop(state);
                        Some(tokio::spawn(async move {
                            let result = if Instant::now() < deadline {
                                timeout_at(
                                    deadline,
                                    write.0.ports.persist_approval(&write.0.target, &key),
                                )
                                .await
                                .ok()
                            } else {
                                None
                            };
                            match result {
                                Some(Ok(())) => {
                                    if write.0.record_approval(&turn, &token, &key) {
                                        let _ = reply.send(Reply::Allowed);
                                    }
                                }
                                Some(Err(_)) => {
                                    tracing::warn!("Chat approval persistence failed");
                                    let _ = reply.send(Reply::ApprovalUnconfirmed);
                                }
                                None => {
                                    tracing::warn!("Chat approval persistence timed out");
                                    let _ = reply.send(Reply::ApprovalUnconfirmed);
                                }
                            }
                            drop(write);
                        }))
                    }
                    ChatDecision::Tool { decision, .. } => {
                        if decision == ToolDecision::Approve {
                            if let Some(hooks) = state.current_hooks(&turn) {
                                hooks.with_notifications(|state, notifications| {
                                    notifications.allow(state, &token);
                                });
                            }
                            let _ = reply.send(Reply::Allowed);
                        } else if let Some(hooks) = state.current_hooks(&turn) {
                            hooks.with_notifications(|state, notifications| {
                                notifications.remove_approval(state, &token);
                            });
                        }
                        None
                    }
                    ChatDecision::Answer { answers, .. } => {
                        let _ = reply.send(Reply::Answer(Value::Object(answers.clone())));
                        None
                    }
                    ChatDecision::Plan { decision, .. } => {
                        let Some(started) = &state.started else {
                            return Ok(DecisionOutcome::NotPending);
                        };
                        let mode = started.config.mode;
                        let outcome = match decision {
                            PlanDecision::RequestChanges { feedback } => {
                                state.plan.request_changes(feedback);
                                PlanOutcome::Changes(feedback.map(str::to_owned))
                            }
                            PlanDecision::Approve { .. } | PlanDecision::SelectOption { .. } => {
                                state.plan.approve(mode);
                                if let Some(hooks) = state.current_hooks(&turn) {
                                    hooks.plan_approved();
                                }
                                PlanOutcome::Approved
                            }
                        };
                        let _ = reply.send(Reply::Plan(outcome));
                        return Ok(DecisionOutcome::PlanResolved {
                            mode,
                            notify_client: true,
                        });
                    }
                }
            };
            if let Some(task) = persist {
                let _ = task.await;
            }
            Ok(DecisionOutcome::Quiet)
        })
    }
}

impl ReconnectHost for ChatHosts {
    fn pending<'a>(&'a self, target: &'a TurnIdentity) -> BoxFut<'a, Option<ReconnectSnapshot>> {
        Box::pin(async move {
            let session = self.session(target)?;
            let state = session.state();
            if state.pending.is_empty() {
                return None;
            }
            let mut snapshot = ReconnectSnapshot {
                target: target.clone(),
                plan: None,
                interactions: Vec::new(),
            };
            for (id, entry) in &state.pending {
                match &entry.kind {
                    Kind::Tool { key, input } => {
                        let mut interaction =
                            json!({"interaction_id":id,"kind":"tool","tool_name":key});
                        if let Some(arguments) = input.arguments() {
                            interaction["arguments"] = json!(arguments);
                        }
                        snapshot.interactions.push(interaction);
                    }
                    Kind::Question(questions) => snapshot
                        .interactions
                        .push(json!({"interaction_id":id,"kind":"question","questions":questions})),
                    Kind::Plan(plan) => {
                        snapshot.plan = Some(ReconnectPlan {
                            content: plan.content.clone(),
                            allowed_prompts: plan.allowed_prompts.clone(),
                            source: plan.source.clone(),
                            options: plan.options.clone(),
                        })
                    }
                }
            }
            Some(snapshot)
        })
    }
}
