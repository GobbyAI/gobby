use super::{ports::*, *};
use crate::{
    front_door::{
        hook_execution::lanes::composer_without_worker,
        hook_runtime::git_operation_ownership::{
            GitOperationOwnership, GitOperationScope, HubGitOperationHost,
        },
    },
    hook_cli_claim_store::HookCliClaimStore,
    hook_edit_owners::HookEditOwner,
    hook_fact_reads::HookFactReads,
    hook_handlers::{
        agent::AgentPorts,
        compaction::{CompactionPorts, CompactionSessions},
        composer::{
            DormantHookHandlers,
            agent_ports::{NativeAgent, NativeAgentHost},
            compaction_ports::NativeCompactionSessions,
            end_ports::NativeEnd,
            observation_ports::NativeObservation,
            provider_recovery::{RecoveryJobs, WakeBinding},
            start_authority::NativeStartAuthority,
            stop_ports::{NativeStop, StopBinding, StopRuntime},
            tool_ports::NativeTools,
            worker_compact::{
                CatalogModels, CompactContinuation, PostCompactTerminal, StartRuntime,
            },
            worktree_ports::NativeWorktrees,
        },
        session_end::SessionEndBinding,
        session_start::{
            NativeSessionStart,
            admission::native::NativeStartAdmission,
            materialize::native::{NativeStartInputs, NativeStartRows},
            response::{native::NativeSessionStartResponse, startup_claim::ClaimOwner},
            terminal_owner::{
                TerminalOwner,
                native::{NativeTerminalStore, tests::RecordingTurns},
            },
        },
        shell_receipts::ShellReceiptOwner,
        tool::BeforeToolAdmission,
        worktree::{
            native::{LocalScope, Owner},
            setup::{IndexPin, ProviderHookSetup},
        },
    },
    hook_process_liveness::SystemLiveness,
};
use gobby_core::{
    comms_mirror_read::{CommsMirrorRead, Read, TranscriptDelivery, Unbound},
    hook_ledger::Ledger,
    process_identity::process_birth_identity,
};
use gobby_ingress::sessions::{
    cli_claim::{ClaimDecision, Claimant, StartupPin, decide_cli_claim},
    coordinator::StartupKey,
    lookup::{BindingOrigin, BindingRow, bind_lookup_row},
    verified_identity::VerifiedSession,
};
use gobby_sessions::{
    hook_rows::{HookMutationScope, HookRegistration, RegistrationParent},
    model::SessionRow,
    mutate::StatusSink,
    processor::Processor,
};

// The recorded replay has no transcript mirror targets.
struct ReplayMirrorRead;

impl CommsMirrorRead for ReplayMirrorRead {
    fn has_transcript_mirror_attachment<'a>(&'a self, _session_id: &'a str) -> Read<'a, bool> {
        Box::pin(async { Ok(false) })
    }

    fn transcript_delivery<'a>(
        &'a self,
        session_id: &'a str,
        message_id: &'a str,
    ) -> Read<'a, Option<TranscriptDelivery>> {
        Unbound.transcript_delivery(session_id, message_id)
    }
}

pub(in super::super) struct ReplayNative<'a> {
    pub composition: &'a HookDispatchComposition<'a>,
    pub pool: &'a Arc<Pool>,
    pub checkout: &'a Path,
    pub processor: &'a Arc<Processor>,
    pub deadline: Instant,
    pub scope: EpochScope,
    pub caller: &'a HookCallerScope,
    pub receipt_id: &'a str,
    pub fault: Option<&'a ReplayFault>,
}

impl ReplayNative<'_> {
    async fn handle(&self, event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
        let HookCallerScope::Project {
            caller_project: project,
            admitted_project: Some(admitted),
        } = *self.caller
        else {
            return Err(unavailable());
        };
        if project != admitted || self.scope != EpochScope::Local {
            return Err(unavailable());
        }
        let machine = self.composition.hub_machine;
        let scope = HookMutationScope {
            machine_id: machine,
            project_id: project,
        };
        let pool = self.pool;
        let rows = self.composition.rows;
        let source = event.source;
        let external = event.session_id.clone();
        // First-prompt promotion occurs before the inner handler. Resolve against the
        // owned row here so both previously bound and newly materialized sessions work.
        let row = rows
            .find_by_external_id(HookExternalSession {
                external_id: &external,
                source: source.as_str(),
                project_id: Some(project),
                session_type: None,
            })
            .await
            .map_err(|_| unavailable())?
            .filter(|row| {
                row.machine_id == machine
                    && row.project_id == project
                    && row.source == source.as_str()
                    && row.external_id == external
            });
        let binding = row.as_ref().map(|row| WakeBinding {
            session: row.id,
            scope,
            source: &row.source,
            external_id: &row.external_id,
        });
        let session_id = binding.map(|binding| binding.session);
        let native_child =
            event.metadata.get("_native_subagent_binding") == Some(&Value::Bool(true));
        let mut lookup = event.clone();
        let bound = bind_lookup_row(
            &mut lookup,
            self.scope,
            &machine.to_string(),
            row.as_ref().map(|row| BindingRow {
                id: row.id.to_string(),
                machine_id: Some(machine.to_string()),
                project_id: row.project_id.to_string(),
                source: row.source.clone(),
                external_id: row.external_id.clone(),
                session_type: row.session_type.clone(),
                terminal_context: row.terminal_context.clone(),
            }),
            if native_child {
                BindingOrigin::NativeChild
            } else {
                BindingOrigin::Ordinary
            },
        );

        let host = ReplayHost {
            checkout: self.checkout,
            project,
            fault: self.fault,
        };
        let status: StatusSink = Arc::new(|_| {});
        let continuation = CompactContinuation {
            pool,
            worker: self.composition.worker,
            deadline: self.deadline.into(),
        };
        let runtime = StartRuntime {
            continuation: &continuation,
            models: CatalogModels(pool),
        };
        let folders = TranscriptFolders::new(self.checkout, None);
        let marks = HookStartupRegistration::new(pool, rows);
        let workspace = AgentWorkspaceBinding::new(self.checkout.join("agent-workspaces"));
        let owner_context = Map::from_iter([("cwd".into(), json!(self.checkout))]);
        let authority = NativeStartAuthority::project(machine, project, &owner_context);
        let resume = if event.event_type == HookEventType::SessionStart
            && event.data["source"] == "resume"
        {
            if let Some(row) = &row {
                replay_resume(pool, row, source).await?
            } else {
                None
            }
        } else {
            None
        };
        let admission = NativeStartAdmission {
            scope: self.scope,
            hub_machine: machine,
            resolved_project: Some(project),
            pool,
            rows,
            projects: self.composition.project_reads,
            marks: &marks,
            authority: &authority,
            launch_binding: Some(rows),
        };
        let start_rows = NativeStartRows {
            pool,
            rows,
            transcript_folders: &folders,
        };
        let terminal = TerminalOwner::new(
            NativeTerminalStore::new(
                Arc::clone(pool),
                machine,
                status.clone(),
                Arc::new(RecordingTurns::default()),
            ),
            authority.cli(),
        );
        let ledger = Ledger::new(self.checkout.join("inbox"));
        let response = NativeSessionStartResponse {
            pool,
            profile: &host,
            runtime: &runtime,
            ledger: &ledger,
            epoch_scope: self.scope,
            received_at: OffsetDateTime::UNIX_EPOCH,
            deadline: self.deadline,
            claim_owner: ClaimOwner::New(self.receipt_id),
            active_task: None,
            tdd_skill: None,
            observers: None,
        };
        let jobs = Arc::new(RecoveryJobs::new());
        let terminal_host = Arc::new(ReplayTerminal);
        let stop = NativeStop {
            runtime: Arc::new(StopRuntime {
                pool: Arc::clone(pool),
                status: status.clone(),
                processor: Arc::clone(self.processor),
                terminal: terminal_host.clone(),
                attached_speech: None,
                resume_wake: terminal_host,
            }),
            binding: binding.map(|binding| StopBinding {
                session: binding.session,
                scope,
                source: binding.source.to_owned(),
                external_id: binding.external_id.to_owned(),
            }),
            jobs: Arc::downgrade(&jobs),
            comms_mirror_read: Some(Arc::new(ReplayMirrorRead)),
            suppress_status: false,
            debug_echo: false,
            now: Utc::now(),
        };
        let agent = NativeAgent {
            pool,
            rows,
            status: &status,
            models: &runtime,
            prompts: &host,
            binding,
        };
        let agent_host = NativeAgentHost {
            agent: &agent,
            stop: &stop,
            services: &host,
        };
        let instructions = HubAgentInstructions::new(Arc::clone(pool));
        let observation = NativeObservation {
            pool,
            rows,
            status: &status,
            binding,
            models: &runtime,
            usage: &host,
        };
        let compact_sessions = binding.map(|binding| NativeCompactionSessions {
            pool,
            rows,
            binding,
            tasks: &host,
        });
        let compact_terminal = PostCompactTerminal {
            continuation: &continuation,
            terminal: &host,
        };

        let edits = HookEditOwner::new(Arc::clone(pool), ScriptedCheckout::default, None);
        let receipts = ShellReceiptOwner::new(Arc::clone(pool), &host, scope, machine);
        let fact_reads = HookFactReads::new(
            Arc::clone(pool),
            self.scope,
            project,
            session_id.unwrap_or(Uuid::nil()),
            Some(machine),
            self.deadline,
            ScriptedCheckout::default,
        );
        let git_host = HubGitOperationHost::new(
            Arc::clone(pool),
            &fact_reads,
            GitOperationScope {
                session_id: session_id.unwrap_or(Uuid::nil()),
                machine_id: machine,
            },
            self.deadline,
        );
        let turns = composer_without_worker(Arc::clone(pool), status.clone());
        let tools = NativeTools {
            pool,
            turns: &turns,
            edits: &edits,
            receipts: &receipts,
            git: GitOperationOwnership::new(&git_host),
            services: &host,
            skills: &host,
            catalog: "{}",
            binding,
            epoch: self.scope,
            deadline: self.deadline,
            admission: BeforeToolAdmission {
                session_id,
                project_id: Some(project.to_string()),
                native_pre_tool_use: source == SessionSource::Claude,
                grok_subagent_bound: native_child,
                has_progress_tracker: true,
                has_ownership_store: true,
                // Fixture checkout and provider delivery are both local. The adapter's typed
                // request ID is available here without consulting reported verification keys.
                execution_id: event.lifecycle.request_id.clone(),
                ..BeforeToolAdmission::default()
            },
        };
        let end = NativeEnd {
            pool,
            status: &status,
            processor: self.processor,
            services: &host,
            receipts: Some(&receipts),
            binding: binding.zip(row.as_ref()).map(|(owner, row)| {
                (
                    owner,
                    SessionEndBinding {
                        session_id: row.id,
                        source,
                        session_type: row.session_type.clone(),
                        previous_status: row.status.clone(),
                        native_child,
                        live_cli: false,
                        hub_local: true,
                        spawned: row.agent_run_id.is_some()
                            || row.agent_depth.is_some_and(|depth| depth > 0),
                        has_admitted_run: false,
                    },
                )
            }),
        };
        let hooks = ProviderHookSetup {
            provider: Some(source.as_str().into()),
            installer: Arc::new(ReplayTerminal),
        };
        let index = IndexPin {
            indexing_enabled: false,
            gcode: None,
            env: Default::default(),
            timeout: IndexPin::DEFAULT_TIMEOUT,
        };
        let checkout_root = self.checkout.join("worktrees");
        let worktrees = NativeWorktrees {
            scope: Some(LocalScope {
                owner: Owner {
                    project,
                    machine,
                    session: session_id,
                },
                repository: self.checkout,
                checkout_root: &checkout_root,
            }),
            registry_enabled: true,
            registry: &host,
            hooks: &hooks,
            index: &index,
        };
        let transcript_path = event
            .data
            .get("transcript_path")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let handlers = DormantHookHandlers {
            start: NativeSessionStart {
                admission: &admission,
                rows: &start_rows,
                terminal: Some(&terminal),
                response: &response,
                verified_resume: resume.as_ref(),
            },
            start_inputs: NativeStartInputs {
                registration: HookRegistration {
                    external_id: &external,
                    source: source.as_str(),
                    project_id: Some(project),
                    machine_id: Some(machine),
                    parent: RegistrationParent::Infer,
                    transcript_path: transcript_path.as_deref(),
                    git_branch: None,
                    project_path: self.checkout.to_str(),
                    terminal_context: None,
                    workflow_name: None,
                    agent_depth: 0,
                    sandbox_enabled: None,
                },
                accepted_transcript: None,
                status: &status,
                workspace: &workspace,
                processor: self.processor,
            },
            before_tool: &tools,
            after_tool: &tools,
            stop: &stop,
            observe: &observation,
            end: &end,
            worktree: &worktrees,
            agent: AgentPorts {
                session: row.as_ref(),
                project: Some(project),
                session_effects: &agent,
                host: &agent_host,
                turns: &agent,
                prompts: &host,
                skills: None,
                instructions: Some(&instructions),
                debug_echo_enabled: false,
                shutting_down: false,
            },
            compaction: CompactionPorts {
                bound: bound.as_ref(),
                scope,
                shutting_down: false,
                now: Utc::now(),
                attention: Some(&host),
                sessions: compact_sessions
                    .as_ref()
                    .map(|sessions| sessions as &dyn CompactionSessions),
                terminal: Some(&compact_terminal),
                summaries: Some(&host),
            },
        };
        handlers.handle_event(event).await
    }
}

async fn replay_resume(
    pool: &Pool,
    row: &SessionRow,
    source: SessionSource,
) -> Result<Option<VerifiedSession>, HandlerError> {
    // The isolated recording has no provider process. Bind the fixture row to the
    // live test process and obtain the same claim and stored-row resume proof as the
    // host, which carries no verified session forward when either proof is absent.
    let pid = std::process::id();
    let birth =
        process_birth_identity(pid).ok_or_else(|| resume_unavailable("process birth", &"none"))?;
    let mut terminal = row
        .terminal_context
        .as_ref()
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    terminal.insert("parent_pid".into(), json!(pid));
    terminal.insert("parent_create_time".into(), json!(birth.created_at));
    let updated = pool.get().await.map_err(|error| resume_unavailable("terminal checkout", &error))?.execute(
        "UPDATE sessions SET terminal_context = $2 WHERE id = $1 AND machine_id = $3 AND project_id = $4 AND source = $5 AND external_id = $6",
        &[&row.id, &Value::Object(terminal), &row.machine_id, &row.project_id, &row.source, &row.external_id],
    ).await.map_err(|error| resume_unavailable("terminal update", &error))?;
    if updated != 1 {
        return Err(resume_unavailable("terminal update rows", &updated));
    }
    let machine_id = row.machine_id.to_string();
    let key = StartupKey {
        machine_id: &machine_id,
        source,
        external_id: &row.external_id,
    };
    let store = HookCliClaimStore::new(pool);
    let decision = decide_cli_claim(
        &store,
        &SystemLiveness,
        None,
        Some(Claimant::Cli(StartupPin {
            cli_pid: pid,
            cli_create_time: birth.created_at,
        })),
        key,
        true,
    )
    .await
    .map_err(|error| resume_unavailable("claim decision", &error))?;
    let ClaimDecision::Proven(claim) = decision else {
        return Ok(None);
    };
    VerifiedSession::from_cli_resume(
        pool,
        row.machine_id,
        row.project_id,
        source,
        &row.external_id,
        claim,
        &SystemLiveness,
    )
    .await
    .map_err(|error| resume_unavailable("verified session", &error))
}

fn resume_unavailable(stage: &str, detail: &dyn std::fmt::Debug) -> HandlerError {
    HandlerError::SeamUnavailable {
        message: format!("replay resume {stage}: {detail:?}"),
    }
}

impl HookHandlers for ReplayNative<'_> {
    fn has_handler(&self, _: HookEventType) -> bool {
        true
    }

    fn handle_session_start<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        Box::pin(self.handle(event))
    }

    fn handle_session_end<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        Box::pin(self.handle(event))
    }

    fn handle_event<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        Box::pin(self.handle(event))
    }
}
