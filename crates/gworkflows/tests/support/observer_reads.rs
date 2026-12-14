//! Red 9b: test-owned mirror of the node-aware observer read seam. Every read is scripted and
//! recorded; nothing opens a file, a socket, a subprocess or a database.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use gobby_core::route_family::BoxFut;
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::lifecycle_fixtures::{ObservationKind, ObserverResult, Observers, hook};

pub use gobby_workflows::engine::observers::{
    ClaimRepair, ContextConfig, ObserverRead as Read, ObserverReads, SessionRow, TaskLink, TaskRow,
    VariableMutator,
};

#[derive(Debug, Clone, PartialEq)]
pub enum ReadCall {
    Session,
    TerminalLive,
    /// Verified session, requested transcript path and an optional tail bound in bytes.
    Transcript {
        session_id: Uuid,
        path: String,
        tail: Option<u64>,
    },
    /// A locked variable mutation over the declared keys.
    Mutate {
        keys: Vec<String>,
    },
    /// A stored variable subset read of the declared keys.
    Subset {
        keys: Vec<String>,
    },
    /// A stored task read by id.
    Task {
        id: String,
    },
    /// A stored task read by ref within a project.
    TaskByRef {
        project_id: Option<String>,
        task_ref: String,
    },
    /// A checkout root resolution.
    CheckoutRoot {
        raw: String,
    },
    /// The session's claimed-task list.
    ClaimedTasks,
    /// The session's task links.
    TaskLinks,
    /// A session lineage check.
    IsAncestor {
        ancestor: Uuid,
        descendant: Uuid,
    },
    /// A claim repair of a task for the session.
    ClaimTask {
        id: String,
        expected_owner: Uuid,
    },
    /// A session-task link write.
    LinkTask {
        id: String,
        action: String,
    },
}

pub struct ScriptedReads {
    pub session: Read<SessionRow>,
    /// Each session read's answer by id; an id not listed answers `session`.
    pub sessions: HashMap<Uuid, Read<SessionRow>>,
    pub terminal_live: Read<bool>,
    pub transcript: Read<String>,
    pub config: Option<ContextConfig>,
    /// The declared TDD skill name, if any.
    pub tdd_skill: Option<String>,
    /// The stored session variables `mutate_variables` edits and `variable_subset` reads.
    pub stored: Mutex<Map<String, Value>>,
    /// `Available` lets a mutation through; anything else is answered without touching `stored`.
    pub mutate: Read<()>,
    /// `Available` answers a subset from `stored`; anything else is answered as scripted.
    pub subset: Read<()>,
    /// Each task read's answer by id; an id not listed is `Missing`.
    pub tasks: HashMap<String, Read<TaskRow>>,
    /// Each by-ref task read's answer by ref, whatever the project; a ref not listed is
    /// `Missing`.
    pub task_refs: HashMap<String, Read<TaskRow>>,
    /// Each checkout root's resolution by raw value; a root not listed resolves to itself.
    pub roots: HashMap<String, Read<String>>,
    pub claimed_tasks: Read<Vec<TaskRow>>,
    pub task_links: Read<Vec<TaskLink>>,
    /// Each lineage check's answer by (ancestor, descendant); a pair not listed is
    /// `Available(false)`.
    pub ancestry: HashMap<(Uuid, Uuid), Read<bool>>,
    pub claim: Read<ClaimRepair>,
    pub link: Read<()>,
    pub calls: Mutex<Vec<ReadCall>>,
    /// Every session id a read was asked for, in order.
    pub asked: Mutex<Vec<Uuid>>,
}

impl Default for ScriptedReads {
    fn default() -> Self {
        Self {
            session: Read::Missing,
            sessions: HashMap::new(),
            terminal_live: Read::Missing,
            transcript: Read::Missing,
            config: None,
            tdd_skill: None,
            stored: Mutex::new(Map::new()),
            mutate: Read::Available(()),
            subset: Read::Available(()),
            tasks: HashMap::new(),
            task_refs: HashMap::new(),
            roots: HashMap::new(),
            claimed_tasks: Read::Missing,
            task_links: Read::Missing,
            ancestry: HashMap::new(),
            claim: Read::Available(ClaimRepair::Applied),
            link: Read::Available(()),
            calls: Mutex::new(Vec::new()),
            asked: Mutex::new(Vec::new()),
        }
    }
}

pub fn deadline_read<T>() -> Read<T> {
    Read::Deadline
}

/// The scripted outcome of a store call that did not go through.
fn refused<T>(outcome: &Read<()>) -> Option<Read<T>> {
    match outcome {
        Read::Available(()) => None,
        Read::Missing => Some(Read::Missing),
        Read::Unavailable => Some(Read::Unavailable),
        Read::Deadline => Some(Read::Deadline),
    }
}

fn owned(keys: &[&str]) -> Vec<String> {
    keys.iter().map(|key| (*key).to_owned()).collect()
}

impl ScriptedReads {
    pub fn calls(&self) -> Vec<ReadCall> {
        self.calls.lock().expect("fixture read calls").clone()
    }

    pub fn asked_ids(&self) -> Vec<Uuid> {
        self.asked.lock().expect("fixture asked ids").clone()
    }

    fn record(&self, call: ReadCall) {
        self.calls.lock().expect("fixture read calls").push(call);
    }

    fn ask(&self, session_id: Uuid) {
        self.asked
            .lock()
            .expect("fixture asked ids")
            .push(session_id);
    }
}

impl ObserverReads for ScriptedReads {
    fn session<'a>(&'a self, session_id: Uuid) -> BoxFut<'a, Read<SessionRow>> {
        Box::pin(async move {
            self.ask(session_id);
            self.record(ReadCall::Session);
            self.sessions
                .get(&session_id)
                .unwrap_or(&self.session)
                .clone()
        })
    }

    fn terminal_live<'a>(&'a self, session_id: Uuid) -> BoxFut<'a, Read<bool>> {
        Box::pin(async move {
            self.ask(session_id);
            self.record(ReadCall::TerminalLive);
            self.terminal_live.clone()
        })
    }

    fn transcript<'a>(
        &'a self,
        session_id: Uuid,
        path: &'a str,
        tail: Option<u64>,
    ) -> BoxFut<'a, Read<String>> {
        Box::pin(async move {
            self.record(ReadCall::Transcript {
                session_id,
                path: path.into(),
                tail,
            });
            self.transcript.clone()
        })
    }

    fn context_config(&self) -> Option<ContextConfig> {
        self.config.clone()
    }

    fn tdd_skill(&self) -> Option<String> {
        self.tdd_skill.clone()
    }

    /// The mutator sees the declared keys `stored` holds and nothing else; a `true` answer
    /// writes the declared keys back, removing those it dropped. A key outside the declared
    /// set fails the test, as `mutate_in` refuses the write.
    fn mutate_variables<'a>(
        &'a self,
        session_id: Uuid,
        keys: &'a [&'a str],
        mutator: VariableMutator<'a>,
    ) -> BoxFut<'a, Read<()>> {
        Box::pin(async move {
            self.ask(session_id);
            self.record(ReadCall::Mutate { keys: owned(keys) });
            if let Some(outcome) = refused(&self.mutate) {
                return outcome;
            }
            let mut stored = self.stored.lock().expect("fixture stored variables");
            let mut scope: Map<String, Value> = keys
                .iter()
                .filter_map(|key| Some(((*key).to_owned(), stored.get(*key)?.clone())))
                .collect();
            if mutator(&mut scope) {
                let undeclared: Vec<&String> = scope
                    .keys()
                    .filter(|key| !keys.contains(&key.as_str()))
                    .collect();
                assert!(
                    undeclared.is_empty(),
                    "undeclared mutation keys {undeclared:?}"
                );
                for key in keys {
                    match scope.remove(*key) {
                        Some(value) => stored.insert((*key).to_owned(), value),
                        None => stored.remove(*key),
                    };
                }
            }
            Read::Available(())
        })
    }

    fn variable_subset<'a>(
        &'a self,
        session_id: Uuid,
        keys: &'a [&'a str],
    ) -> BoxFut<'a, Read<Map<String, Value>>> {
        Box::pin(async move {
            self.ask(session_id);
            self.record(ReadCall::Subset { keys: owned(keys) });
            if let Some(outcome) = refused(&self.subset) {
                return outcome;
            }
            let stored = self.stored.lock().expect("fixture stored variables");
            Read::Available(
                keys.iter()
                    .filter_map(|key| Some(((*key).to_owned(), stored.get(*key)?.clone())))
                    .collect(),
            )
        })
    }

    fn task<'a>(&'a self, task_id: &'a str) -> BoxFut<'a, Read<TaskRow>> {
        Box::pin(async move {
            self.record(ReadCall::Task { id: task_id.into() });
            self.tasks.get(task_id).cloned().unwrap_or(Read::Missing)
        })
    }

    fn checkout_root<'a>(&'a self, raw: &'a str) -> BoxFut<'a, Read<String>> {
        Box::pin(async move {
            self.record(ReadCall::CheckoutRoot { raw: raw.into() });
            self.roots
                .get(raw)
                .cloned()
                .unwrap_or_else(|| Read::Available(raw.into()))
        })
    }

    fn task_by_ref<'a>(
        &'a self,
        project_id: Option<&'a str>,
        task_ref: &'a str,
    ) -> BoxFut<'a, Read<TaskRow>> {
        Box::pin(async move {
            self.record(ReadCall::TaskByRef {
                project_id: project_id.map(Into::into),
                task_ref: task_ref.into(),
            });
            self.task_refs
                .get(task_ref)
                .cloned()
                .unwrap_or(Read::Missing)
        })
    }

    fn claimed_tasks_of<'a>(&'a self, session_id: Uuid) -> BoxFut<'a, Read<Vec<TaskRow>>> {
        Box::pin(async move {
            self.ask(session_id);
            self.record(ReadCall::ClaimedTasks);
            self.claimed_tasks.clone()
        })
    }

    fn session_task_links<'a>(&'a self, session_id: Uuid) -> BoxFut<'a, Read<Vec<TaskLink>>> {
        Box::pin(async move {
            self.ask(session_id);
            self.record(ReadCall::TaskLinks);
            self.task_links.clone()
        })
    }

    fn is_ancestor<'a>(&'a self, ancestor: Uuid, descendant: Uuid) -> BoxFut<'a, Read<bool>> {
        Box::pin(async move {
            self.ask(ancestor);
            self.ask(descendant);
            self.record(ReadCall::IsAncestor {
                ancestor,
                descendant,
            });
            self.ancestry
                .get(&(ancestor, descendant))
                .cloned()
                .unwrap_or(Read::Available(false))
        })
    }

    fn claim_task<'a>(
        &'a self,
        task_id: &'a str,
        session_id: Uuid,
        expected_owner: Uuid,
    ) -> BoxFut<'a, Read<ClaimRepair>> {
        Box::pin(async move {
            self.ask(session_id);
            self.record(ReadCall::ClaimTask {
                id: task_id.into(),
                expected_owner,
            });
            self.claim.clone()
        })
    }

    fn link_task<'a>(
        &'a self,
        session_id: Uuid,
        task_id: &'a str,
        action: &'a str,
    ) -> BoxFut<'a, Read<()>> {
        Box::pin(async move {
            self.ask(session_id);
            self.record(ReadCall::LinkTask {
                id: task_id.into(),
                action: action.into(),
            });
            self.link.clone()
        })
    }
}

/// Green binds the native six observers over this read seam.
pub fn observers(reads: Arc<dyn ObserverReads>) -> Arc<dyn Observers> {
    Arc::new(gobby_workflows::engine::observers::NativeObservers::new(
        reads,
    ))
}

pub fn event(kind: HookEventType, source: SessionSource, data: Value) -> HookEvent {
    let mut event = hook(kind);
    event.source = source;
    event.data = data.as_object().cloned().expect("fixture object");
    event
}

/// The verified driver session id the fixed-id helper hands every observer.
pub const FIXTURE_SESSION: Uuid = Uuid::from_u128(502);

/// Run one observer kind against a scripted read set, with the fixture session id.
pub async fn observe(
    reads: ScriptedReads,
    kind: ObservationKind,
    event: &HookEvent,
    variables: &Map<String, Value>,
) -> (ObserverResult, Vec<ReadCall>) {
    let (result, calls, _) = observe_as(reads, kind, event, variables, Some(FIXTURE_SESSION)).await;
    (result, calls)
}

/// Run one observer kind with an explicit verified session id; also returns the ids asked.
pub async fn observe_as(
    reads: ScriptedReads,
    kind: ObservationKind,
    event: &HookEvent,
    variables: &Map<String, Value>,
    session_id: Option<Uuid>,
) -> (ObserverResult, Vec<ReadCall>, Vec<Uuid>) {
    let reads = Arc::new(reads);
    let result = observers(reads.clone())
        .observe(kind, event, variables, session_id)
        .await;
    (result, reads.calls(), reads.asked_ids())
}

pub fn changed(entries: Value) -> ObserverResult {
    ObserverResult::Changed(entries.as_object().cloned().expect("fixture object"))
}
