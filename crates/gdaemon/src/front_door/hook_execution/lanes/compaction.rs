//! The compaction lane: help routing, the compaction owners, the transcript reader and the summary
//! scheduler. Every owner acts only on a session admitted to the delivery's machine and project.
//! The summary scheduler is unbound: it refuses.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use gobby_agents::attention::AttentionStore;
use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::Pool;
use gobby_ingress::pipeline::compaction::CompactionReader;
use gobby_ingress::seams::HandlerError;
use gobby_ingress::sessions::lookup::BoundSession;
use gobby_sessions::hook_rows::{HookMutationScope, HookRows};
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::status_sink_from;
use gobby_sessions::transcript_service::TranscriptHost;
use gobby_workflows::event::HookEventType;
use tokio::sync::watch;
use uuid::Uuid;

use super::{
    CompactionDelivery, CompactionPart, HelpRoutingSource, LaneHandles, SummaryScheduler,
    TurnComposer, WorkerHandoff,
};
use crate::front_door::sessions::services;
use crate::hook_handlers::compaction::{
    CompactionAttention, CompactionEffect, CompactionPorts, CompactionSessions, CompactionTarget,
    CompactionTerminal,
};
use crate::hook_handlers::composer::compaction_ports::NativeCompactionSessions;
use crate::hook_handlers::composer::provider_recovery::WakeBinding;
use crate::hook_pre_compact::publish_pre_compact_attention;

mod help;
mod reader;
mod summaries;
mod task_context;
mod terminal;

pub(super) fn part(
    handles: &LaneHandles,
    turns: Arc<dyn TurnComposer>,
    worker_handoff: Arc<dyn WorkerHandoff>,
) -> Arc<dyn CompactionPart> {
    Arc::new(Compaction {
        pool: Arc::clone(&handles.pool),
        sink: status_sink_from(
            Arc::clone(&handles.publisher),
            Some(Arc::clone(&handles.status)),
            Some(Arc::clone(&handles.activity)),
        ),
        hub: handles.hub,
        user_home: handles.user_home.clone(),
        config: handles.config.clone(),
        transcripts: Arc::clone(&handles.transcripts),
        attention: Arc::clone(&handles.attention),
        tasks: task_context::ClaimedTasks {
            pool: Arc::clone(&handles.pool),
            config: handles.config.clone(),
        },
        terminal: terminal::TerminalOwners {
            turns,
            handoff: worker_handoff,
            worker: Arc::clone(&handles.worker_ops),
        },
        summaries: summaries::Summaries { services },
    })
}

pub(super) fn help_routing(handles: &LaneHandles) -> Arc<dyn HelpRoutingSource> {
    Arc::new(help::InstalledHelp {
        pool: Arc::clone(&handles.pool),
    })
}

pub(super) fn summary_scheduler(_handles: &LaneHandles) -> Arc<dyn SummaryScheduler> {
    Arc::new(UnboundSummaries)
}

struct UnboundSummaries;

impl SummaryScheduler for UnboundSummaries {
    fn schedule(&self, _target: CompactionTarget) -> Result<(), HandlerError> {
        Err(HandlerError::SeamUnavailable {
            message: "the compaction lane's summary scheduler is unbound".to_owned(),
        })
    }
}

struct Compaction {
    pool: Arc<Pool>,
    sink: StatusSink,
    hub: Uuid,
    user_home: PathBuf,
    config: watch::Receiver<ConfigEpoch>,
    transcripts: Arc<TranscriptHost>,
    attention: Arc<AttentionStore>,
    tasks: task_context::ClaimedTasks,
    terminal: terminal::TerminalOwners,
    summaries: summaries::Summaries,
}

impl CompactionPart for Compaction {
    fn delivery<'a>(
        &'a self,
        bound: Option<&'a BoundSession>,
        scope: HookMutationScope,
        shutting_down: bool,
        now: DateTime<Utc>,
    ) -> Box<dyn CompactionDelivery + 'a> {
        let admitted = bound.and_then(|bound| Some((bound, admitted(bound, scope)?)));
        Box::new(Owners {
            part: self,
            bound: admitted.map(|(bound, _)| bound),
            scope,
            shutting_down,
            now,
            sessions: admitted.map(|(_, binding)| NativeCompactionSessions {
                pool: &self.pool,
                rows: Box::new(HookRows::new(&self.pool, &self.sink, None, self.hub)),
                binding,
                tasks: &self.tasks,
            }),
            terminal: admitted.map(|(_, binding)| terminal::BoundTerminal {
                owners: &self.terminal,
                binding,
            }),
        })
    }

    fn transcript(&self) -> Arc<dyn CompactionReader> {
        Arc::new(reader::LaneReader {
            pool: Arc::clone(&self.pool),
            sink: Arc::clone(&self.sink),
            hub: self.hub,
            user_home: self.user_home.clone(),
            config: self.config.clone(),
            transcripts: Arc::clone(&self.transcripts),
            scanned: Mutex::new(None),
        })
    }
}

impl CompactionAttention for Compaction {
    fn publish<'a>(&'a self, _: CompactionTarget, bound: &'a BoundSession) -> CompactionEffect<'a> {
        Box::pin(async move {
            let hub = self.hub.to_string();
            publish_pre_compact_attention(
                HookEventType::PreCompact,
                Some(bound),
                &hub,
                Some(&self.attention),
            )
            .await
        })
    }
}

/// The binding of `bound` when its row lies in the delivery's machine and project.
fn admitted(bound: &BoundSession, scope: HookMutationScope) -> Option<WakeBinding<'_>> {
    let row = bound.row();
    let machine = Uuid::parse_str(row.machine_id.as_deref()?).ok()?;
    let project = Uuid::parse_str(&row.project_id).ok()?;
    if machine != scope.machine_id || project != scope.project_id {
        return None;
    }
    Some(WakeBinding {
        session: Uuid::parse_str(&row.id).ok()?,
        scope,
        source: &row.source,
        external_id: &row.external_id,
    })
}

struct Owners<'a> {
    part: &'a Compaction,
    bound: Option<&'a BoundSession>,
    scope: HookMutationScope,
    shutting_down: bool,
    now: DateTime<Utc>,
    sessions: Option<NativeCompactionSessions<'a, Box<HookRows<'a>>>>,
    terminal: Option<terminal::BoundTerminal<'a>>,
}

impl CompactionDelivery for Owners<'_> {
    fn ports(&self) -> CompactionPorts<'_> {
        CompactionPorts {
            bound: self.bound,
            scope: self.scope,
            shutting_down: self.shutting_down,
            now: self.now,
            attention: Some(self.part),
            sessions: self
                .sessions
                .as_ref()
                .map(|sessions| sessions as &dyn CompactionSessions),
            terminal: self
                .terminal
                .as_ref()
                .map(|terminal| terminal as &dyn CompactionTerminal),
            summaries: Some(&self.part.summaries),
        }
    }
}
