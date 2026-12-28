//! Rows for the compaction lane; its lane pair adds them.
//!
//! Help routing (C5d 9568). Operator rule-16 exemption Q5: the help check may keep the `/gobby`
//! and `$gobby` literals and identify the router by its installed folder; nothing else here names
//! a bundled skill. The router body below is synthetic. Ruling (B): an expansion routes only when
//! its folder and name are the router's and its body equals the installed router body, which is
//! stricter than Python only when Droid's installed copy is stale.
//!
//! Every row is a sync `#[test]` that builds its own runtime, as seam.rs does: `Hub::new` and the
//! admin reads use a blocking Postgres client, which may not run inside a Tokio runtime.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::Utc;
use gobby_agents::attention::AttentionStore;
use gobby_agents::messaging::wake::LiveWakeDispatcher;
use gobby_core::family::{ConfigEpoch, FramePublisher, PublishRefused, config_channel};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::front_door::hook_execution::lanes::{LaneHandles, LaneOverrides, Lanes};
use gobby_daemon::hook_handlers::composer::provider_recovery::RecoveryJobs;
use gobby_daemon::lifecycle::stop::control::StopControl;
use gobby_daemon::lifecycle::worker_ops::WorkerOps;
use gobby_daemon::mcp::registry_hook::NativeToolsSlot;
use gobby_daemon::websocket::broker::BroadcastBroker;
use gobby_ingress::adapters::help_routing::{HelpRouting, SkillExpansion};
use gobby_ingress::sessions::coordinator::SessionCoordinator;
use gobby_sessions::StatusWorker;
use gobby_sessions::activity_pulse::ActivityPulse;
use gobby_skills::registry::Registry;
use serde_json::{Value, json};

use crate::hook_execution::{HUB, Hub, uuid};

/// Both hooks through the composed door (#27259).
pub(super) mod door;

/// The router's installed folder (exemption Q5).
const ROUTER_FOLDER: &str = "gobby";
const ROUTER_BODY: &str = "# Synthetic router\n\nRoutes help requests.\n<!-- synthetic-end -->";
const DESCRIPTION: &str = "Synthetic router. (personal)";

/// Frames the lane's owners publish, each with its audience filter, so the attention row can
/// read them.
#[derive(Default)]
struct Frames(Mutex<Vec<(Value, String)>>);

impl FramePublisher for Frames {
    fn publish_frames(&self, filter: &Value, frames: Vec<String>) -> Result<(), PublishRefused> {
        self.0
            .lock()
            .expect("frames lock")
            .extend(frames.into_iter().map(|frame| (filter.clone(), frame)));
        Ok(())
    }
}

fn handles(hub: &Hub, frames: Arc<Frames>) -> Result<LaneHandles> {
    let (_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let attention = Arc::new(AttentionStore::with_frame_publisher(
        Arc::clone(&hub.pool),
        || (Utc::now(), Instant::now()),
        Arc::clone(&frames) as Arc<dyn FramePublisher>,
    ));
    Ok(LaneHandles {
        comms_mirror_read: None,
        attached_speech: None,
        pool: Arc::clone(&hub.pool),
        home: hub.home.clone(),
        user_home: hub.home.clone(),
        hub: uuid(HUB)?,
        config,
        publisher: frames,
        worker_ops: Arc::new(WorkerOps::new(tokio::sync::watch::channel(None).1)),
        activity: Arc::new(ActivityPulse::default()),
        transcripts: Arc::new(hub.transcripts.clone()),
        tools: Arc::new(NativeToolsSlot::default()),
        status: Arc::new(StatusWorker(Arc::new(|_, _| {}))),
        wake: Arc::new(LiveWakeDispatcher::default()),
        recovery: Arc::new(RecoveryJobs::new()),
        stop: StopControl::new().0,
        drain: None,
        coordinator: Arc::new(SessionCoordinator::default()),
        hold_open_interactions: None,
        broker: BroadcastBroker::default(),
        attention,
    })
}

fn run<T>(future: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(future)
}

/// Installs the synthetic router as the bundled sync does.
async fn install_router(hub: &Hub) -> Result<()> {
    let pool = Pool::build(
        hub.database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-compaction-lane-test".to_owned(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?;
    let document = format!(
        "---\nname: {ROUTER_FOLDER}\ndescription: {DESCRIPTION}\nmetadata:\n  gobby: {{}}\n---\n\n{ROUTER_BODY}\n"
    );
    let key = format!("skills/{ROUTER_FOLDER}/SKILL.md");
    Registry::new(pool, |_| {})
        .reconcile_bundled_skills([(key.as_str(), document.as_bytes())], None)
        .await?;
    Ok(())
}

/// The lane's routing for one delivery, read after any install (A21).
async fn routing(hub: &Hub) -> Result<Arc<dyn HelpRouting + Send + Sync>> {
    let lanes = Lanes::build(handles(hub, Arc::default())?, None);
    Ok(lanes.help_routing().await)
}

struct Expansion<'a> {
    file_path: String,
    name: &'a str,
    body: &'a str,
    trailing: &'a str,
}

impl<'a> Expansion<'a> {
    fn router(trailing: &'a str) -> Self {
        Self {
            file_path: format!("/home/user/.agents/skills/{ROUTER_FOLDER}/SKILL.md"),
            name: ROUTER_FOLDER,
            body: ROUTER_BODY,
            trailing,
        }
    }

    fn rewrite(&self, routing: &dyn HelpRouting) -> Option<String> {
        routing.rewrite_skill_expansion(&SkillExpansion {
            file_path: &self.file_path,
            name: self.name,
            description: DESCRIPTION,
            body: self.body,
            trailing: self.trailing,
        })
    }
}

/// 9568. RED: the Unbound help gives no prefix.
#[test]
fn a_bare_or_explicit_help_prompt_has_its_route_prefix() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let routing = run(routing(&hub))?;
    for (prompt, prefix) in [
        ("/gobby", "/gobby"),
        ("$gobby", "$gobby"),
        ("/gobby help", "/gobby"),
        ("  $GOBBY   Help  ", "$gobby"),
    ] {
        assert_eq!(
            routing.help_prefix(prompt).as_deref(),
            Some(prefix),
            "{prompt:?}"
        );
    }
    Ok(())
}

/// 9568 control: passes on RED.
#[test]
fn a_work_or_other_prompt_has_no_route_prefix() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let routing = run(routing(&hub))?;
    for prompt in [
        "/gobby tasks",
        "/gobby help me build",
        "please /gobby",
        "/gobbyish",
        "summarize the diff",
        "",
    ] {
        assert_eq!(routing.help_prefix(prompt), None, "{prompt:?}");
    }
    Ok(())
}

/// 9568. RED: the Unbound help keeps the expansion.
#[test]
fn the_installed_router_expansion_routes_to_help() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let routing = run(async {
        install_router(&hub).await?;
        routing(&hub).await
    })?;
    assert_eq!(
        Expansion::router("").rewrite(&*routing).as_deref(),
        Some("/gobby")
    );
    assert_eq!(
        Expansion::router("\n\nhelp\n")
            .rewrite(&*routing)
            .as_deref(),
        Some("/gobby help")
    );
    Ok(())
}

/// 9568 control: passes on RED.
#[test]
fn work_after_the_router_expansion_keeps_the_prompt() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let routing = run(async {
        install_router(&hub).await?;
        routing(&hub).await
    })?;
    for trailing in [
        "\n\ntasks",
        "\n\nhelp me build",
        // Python's trailing `(help)?` is case-sensitive, unlike the prompt prefix.
        "\n\nHELP",
        "\n\nskill synthetic-other",
        "\n\ntasks references",
    ] {
        assert_eq!(
            Expansion::router(trailing).rewrite(&*routing),
            None,
            "{trailing:?}"
        );
    }
    Ok(())
}

/// 9568 control (ruling B): passes on RED.
#[test]
fn another_or_edited_expansion_keeps_the_prompt() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let routing = run(async {
        install_router(&hub).await?;
        routing(&hub).await
    })?;
    let mut other_folder = Expansion::router("");
    other_folder.file_path = "/home/user/.agents/skills/synthetic-other/SKILL.md".to_owned();
    let mut other_name = Expansion::router("");
    other_name.name = "synthetic-other";
    let mut edited_body = Expansion::router("");
    edited_body.body = "# Synthetic router\n\nAn edited copy.\n<!-- synthetic-end -->";
    for (label, expansion) in [
        ("folder", other_folder),
        ("name", other_name),
        ("body", edited_body),
    ] {
        assert_eq!(expansion.rewrite(&*routing), None, "{label}");
    }
    Ok(())
}

/// 9568 control: passes on RED.
#[test]
fn without_an_installed_router_every_expansion_keeps_the_prompt() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let routing = run(routing(&hub))?;
    assert_eq!(Expansion::router("").rewrite(&*routing), None);
    assert_eq!(Expansion::router("\n\nhelp\n").rewrite(&*routing), None);
    Ok(())
}

/// The compaction part's owners (A17), driven through the dormant handlers at lane level. The
/// production part is under test: overrides replace only the turn composer and the worker
/// handoff, which belong to other lanes. On the S-b1 base every owner is `None` and the transcript
/// reader is Unbound.
mod compaction_ports {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use chrono::DateTime;
    use gobby_agents::turn::{ResumedTool, TurnEvidence, TurnTransition};
    use gobby_core::hook_ledger::EpochScope;
    use gobby_core::postgres::connect_readwrite_without_grant;
    use gobby_core::route_family::BoxFut;
    use gobby_daemon::front_door::hook_execution::lanes::{TurnComposer, WorkerHandoff};
    use gobby_daemon::hook_handlers::compaction::{post_compact, pre_compact};
    use gobby_daemon::hook_handlers::composer::provider_recovery::WakeBinding;
    use gobby_ingress::pipeline::compaction::CompactionOwnership;
    use gobby_ingress::sessions::lookup::{
        BindingOrigin, BindingRow, BoundSession, bind_lookup_row,
    };
    use gobby_sessions::hook_rows::HookMutationScope;
    use gobby_terminals::composer_ledger::BlockReason;
    use gobby_workflows::event::{
        HookDecision, HookEvent, HookEventType, SessionSource, TurnDisposition, WaitKind,
        WaitResolution,
    };
    use serde_json::Map;
    use time::OffsetDateTime;

    use super::*;
    use crate::hook_execution::{NODE, NODE_PROJECT, PROJECT};

    const CLAUDE: &str = "5a000000-0000-4000-8000-000000000001";
    const CODEX: &str = "5a000000-0000-4000-8000-000000000002";
    const DROID: &str = "5a000000-0000-4000-8000-000000000003";
    const GROK: &str = "5a000000-0000-4000-8000-000000000004";
    const COLLIDING: &str = "5a000000-0000-4000-8000-000000000005";
    const FOREIGN_PROJECT: &str = "5a000000-0000-4000-8000-0000000000f0";
    const STAMP: &str = "compact_notification_started_at";
    /// Long before the delivery, as a replayed hook's is.
    const RAISED_AT: OffsetDateTime = OffsetDateTime::UNIX_EPOCH;

    /// Counts every call to a cross-lane double.
    #[derive(Default)]
    pub(super) struct Calls {
        pub(super) submits: AtomicUsize,
        pub(super) submitted_at: std::sync::Mutex<Vec<DateTime<Utc>>>,
        pub(super) boundaries: AtomicUsize,
        pub(super) watches: AtomicUsize,
    }

    fn done<'a, T: Send + 'a>(value: T) -> BoxFut<'a, anyhow::Result<T>> {
        Box::pin(async move { Ok(value) })
    }

    // UNVERIFIED: that CompactionTerminal::record_submit reaches TurnComposer as one call; the
    // double counts any composer call so the row pins one submit, whichever method L4b uses.
    impl TurnComposer for Calls {
        fn submitted<'a>(
            &'a self,
            _: WakeBinding<'a>,
            at: DateTime<Utc>,
        ) -> BoxFut<'a, anyhow::Result<()>> {
            self.submits.fetch_add(1, Ordering::Relaxed);
            self.submitted_at.lock().expect("submit times").push(at);
            done(())
        }
        fn queued_submitted<'a>(
            &'a self,
            _: WakeBinding<'a>,
            _: DateTime<Utc>,
        ) -> BoxFut<'a, anyhow::Result<()>> {
            self.submits.fetch_add(1, Ordering::Relaxed);
            done(())
        }
        fn clear_submit<'a>(
            &'a self,
            _: WakeBinding<'a>,
            _: DateTime<Utc>,
        ) -> BoxFut<'a, anyhow::Result<()>> {
            done(())
        }
        fn open_wait<'a>(&'a self, _: WakeBinding<'a>) -> BoxFut<'a, anyhow::Result<()>> {
            done(())
        }
        fn close_wait<'a>(
            &'a self,
            _: WakeBinding<'a>,
            _: WaitResolution,
        ) -> BoxFut<'a, anyhow::Result<()>> {
            done(())
        }
        fn hold<'a>(
            &'a self,
            _: WakeBinding<'a>,
            _: BlockReason,
        ) -> BoxFut<'a, anyhow::Result<()>> {
            done(())
        }
        fn begin<'a>(
            &'a self,
            _: WakeBinding<'a>,
            _: TurnEvidence,
        ) -> BoxFut<'a, anyhow::Result<Option<TurnTransition>>> {
            done(None)
        }
        fn resume<'a>(
            &'a self,
            _: WakeBinding<'a>,
            _: TurnEvidence,
            _: Option<ResumedTool>,
        ) -> BoxFut<'a, anyhow::Result<()>> {
            done(())
        }
        fn end<'a>(
            &'a self,
            _: WakeBinding<'a>,
            _: TurnDisposition,
            _: TurnEvidence,
        ) -> BoxFut<'a, anyhow::Result<()>> {
            done(())
        }
        fn enter<'a>(
            &'a self,
            _: WakeBinding<'a>,
            _: WaitKind,
            _: &'a str,
            _: TurnEvidence,
        ) -> BoxFut<'a, anyhow::Result<()>> {
            done(())
        }
        fn resolve<'a>(
            &'a self,
            _: WakeBinding<'a>,
            _: &'a str,
            _: WaitResolution,
            _: TurnEvidence,
        ) -> BoxFut<'a, anyhow::Result<()>> {
            done(())
        }
        fn generation<'a>(&'a self, _: WakeBinding<'a>) -> BoxFut<'a, anyhow::Result<Option<i64>>> {
            done(None)
        }
    }

    impl WorkerHandoff for Calls {
        fn after_tool<'a>(&'a self, _: WakeBinding<'a>, _: &'a HookEvent) -> BoxFut<'a, ()> {
            Box::pin(async {})
        }
        fn stop<'a>(&'a self, _: WakeBinding<'a>) -> BoxFut<'a, ()> {
            Box::pin(async {})
        }
        fn compact_boundary<'a>(&'a self, _: WakeBinding<'a>) -> BoxFut<'a, ()> {
            self.boundaries.fetch_add(1, Ordering::Relaxed);
            Box::pin(async {})
        }
        fn codex_compact_watch<'a>(&'a self, _: WakeBinding<'a>) -> BoxFut<'a, ()> {
            self.watches.fetch_add(1, Ordering::Relaxed);
            Box::pin(async {})
        }
    }

    /// Replaces only the other lanes' ports; the compaction part stays production.
    pub(super) struct Doubles(pub(super) Arc<Calls>);

    impl LaneOverrides for Doubles {
        fn turns(&self) -> Option<Arc<dyn TurnComposer>> {
            Some(Arc::clone(&self.0) as Arc<dyn TurnComposer>)
        }
        fn worker_handoff(&self) -> Option<Arc<dyn WorkerHandoff>> {
            Some(Arc::clone(&self.0) as Arc<dyn WorkerHandoff>)
        }
    }

    struct Lane {
        hub: Hub,
        lanes: Lanes,
        calls: Arc<Calls>,
        frames: Arc<Frames>,
    }

    impl Lane {
        fn new() -> Result<Self> {
            let hub = Hub::new(Some(HUB))?;
            for (id, source) in [
                (CLAUDE, "claude"),
                (CODEX, "codex"),
                (DROID, "droid"),
                (GROK, "grok"),
            ] {
                hub.session(id, &external(id), HUB, source, PROJECT)?;
            }
            let calls = Arc::new(Calls::default());
            let frames = Arc::new(Frames::default());
            let lanes = Lanes::build(
                handles(&hub, Arc::clone(&frames))?,
                Some(Arc::new(Doubles(Arc::clone(&calls)))),
            );
            Ok(Self {
                hub,
                lanes,
                calls,
                frames,
            })
        }

        /// Runs `kind` for session `id` through the lane's ports, in `project`'s scope.
        fn deliver(
            &self,
            id: &str,
            source: SessionSource,
            kind: HookEventType,
            trigger: &str,
            project: &str,
        ) -> Result<HookDecision> {
            let mut event = event(id, source, kind, trigger);
            // The pipeline holds every main Claude PostCompact, so the handler sees only its
            // settled replay.
            if source == SessionSource::Claude && kind == HookEventType::PostCompact {
                event
                    .metadata
                    .insert("_compaction_settled".into(), json!(true));
            }
            let bound = bind(&mut event, id, source)?;
            let scope = HookMutationScope {
                machine_id: uuid(HUB)?,
                project_id: uuid(project)?,
            };
            let delivery = self
                .lanes
                .compaction()
                .delivery(Some(&bound), scope, false, Utc::now());
            let ports = delivery.ports();
            let response = run(async {
                Ok(match kind {
                    HookEventType::PreCompact => pre_compact(&mut event, &ports).await,
                    _ => post_compact(&mut event, &ports).await,
                }?)
            })?;
            Ok(response.decision)
        }

        fn status(&self, id: &str) -> Result<Option<String>> {
            let mut admin = connect_readwrite_without_grant(self.hub.database.url())?;
            let row = admin.query_one(
                "SELECT status FROM sessions WHERE id = $1::text::uuid",
                &[&id],
            )?;
            Ok(row.get(0))
        }

        fn variables(&self, id: &str) -> Result<Value> {
            let mut admin = connect_readwrite_without_grant(self.hub.database.url())?;
            let row = admin.query_opt(
                "SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid",
                &[&id],
            )?;
            Ok(match row {
                Some(row) => serde_json::from_str(&row.get::<_, String>(0))?,
                None => json!({}),
            })
        }

        fn context_usage(&self, id: &str) -> Result<(Option<String>, Option<i32>)> {
            let mut admin = connect_readwrite_without_grant(self.hub.database.url())?;
            let row = admin.query_one(
                "SELECT context_usage_confidence, context_used_tokens FROM sessions
                  WHERE id = $1::text::uuid",
                &[&id],
            )?;
            Ok((row.get(0), row.get(1)))
        }
    }

    fn external(id: &str) -> String {
        format!("synthetic-external-{}", &id[id.len() - 4..])
    }

    fn event(id: &str, source: SessionSource, kind: HookEventType, trigger: &str) -> HookEvent {
        let mut data = Map::new();
        data.insert("trigger".into(), json!(trigger));
        HookEvent {
            event_type: kind,
            session_id: external(id),
            source,
            timestamp: RAISED_AT,
            data,
            machine_id: Some(HUB.to_owned()),
            cwd: None,
            user_id: None,
            project_id: None,
            task_id: None,
            workflow_id: None,
            metadata: Default::default(),
            lifecycle: Default::default(),
        }
    }

    fn bind(event: &mut HookEvent, id: &str, source: SessionSource) -> Result<BoundSession> {
        bind_lookup_row(
            event,
            EpochScope::Local,
            HUB,
            Some(BindingRow {
                id: id.to_owned(),
                machine_id: Some(HUB.to_owned()),
                project_id: PROJECT.to_owned(),
                source: source.as_str().to_owned(),
                external_id: external(id),
                session_type: "terminal".to_owned(),
                terminal_context: None,
            }),
            BindingOrigin::Ordinary,
        )
        .context("the seeded row binds")
    }

    /// A26 (L3a's pin through pre_compact). RED: no sessions owner, so the status is unchanged.
    #[test]
    fn manual_pre_compact_sets_awaiting_handoff() -> Result<()> {
        let lane = Lane::new()?;
        lane.deliver(
            CLAUDE,
            SessionSource::Claude,
            HookEventType::PreCompact,
            "manual",
            PROJECT,
        )?;
        assert_eq!(lane.status(CLAUDE)?.as_deref(), Some("awaiting_handoff"));
        Ok(())
    }

    /// PreCompact submit. RED: no terminal owner, so 0 composer submits.
    #[test]
    fn manual_pre_compact_records_one_composer_submit() -> Result<()> {
        let lane = Lane::new()?;
        lane.deliver(
            CLAUDE,
            SessionSource::Claude,
            HookEventType::PreCompact,
            "manual",
            PROJECT,
        )?;
        assert_eq!(lane.calls.submits.load(Ordering::Relaxed), 1);
        assert_eq!(
            *lane.calls.submitted_at.lock().expect("submit times"),
            [DateTime::<Utc>::UNIX_EPOCH],
            "the record carries the time of the hook, not of its delivery"
        );
        Ok(())
    }

    /// A27. RED: no terminal owner, so 0 Codex compact watches.
    #[test]
    fn codex_manual_pre_compact_requests_one_compact_watch() -> Result<()> {
        let lane = Lane::new()?;
        lane.deliver(
            CODEX,
            SessionSource::Codex,
            HookEventType::PreCompact,
            "manual",
            PROJECT,
        )?;
        assert_eq!(lane.calls.watches.load(Ordering::Relaxed), 1);
        Ok(())
    }

    /// PreCompact attention (ttl 60 s). RED: no attention owner, so no frame names the session.
    // The store publishes through its frame publisher:
    // the frame carries the entry id `session:<id>` and the text `compacting`, and its audience
    // filter is the event itself.
    #[test]
    fn pre_compact_publishes_compacting_attention() -> Result<()> {
        let lane = Lane::new()?;
        lane.deliver(
            CLAUDE,
            SessionSource::Claude,
            HookEventType::PreCompact,
            "auto",
            PROJECT,
        )?;
        let frames = lane.frames.0.lock().expect("frames lock").clone();
        let (filter, frame) = frames
            .iter()
            .find(|(_, frame)| {
                frame.contains(&format!("session:{CLAUDE}")) && frame.contains("compacting")
            })
            .with_context(|| format!("no compacting frame: {frames:?}"))?;
        assert_eq!(filter, &serde_json::from_str::<Value>(frame)?);
        assert_eq!(filter["type"], "agent_event");
        assert_eq!(filter["event"], "attention_metadata_changed");
        assert_eq!(filter["entry_id"], format!("session:{CLAUDE}"));
        Ok(())
    }

    /// C5d 9509 (summary scheduler). RED: the part has no summaries owner. A structural pin: the
    /// scheduled job calls a model, which no lane-level row may do.
    #[test]
    fn the_part_binds_a_summary_scheduler() -> Result<()> {
        let lane = Lane::new()?;
        let delivery = lane.lanes.compaction().delivery(
            None,
            HookMutationScope {
                machine_id: uuid(HUB)?,
                project_id: uuid(PROJECT)?,
            },
            false,
            Utc::now(),
        );
        assert!(delivery.ports().summaries.is_some());
        Ok(())
    }

    /// M10. RED: no sessions owner, so the usage fields keep their reported values.
    #[test]
    fn post_compact_resets_context_usage_to_window_only() -> Result<()> {
        let lane = Lane::new()?;
        let mut admin = connect_readwrite_without_grant(lane.hub.database.url())?;
        admin.execute(
            "UPDATE sessions SET context_used_tokens = 5000, context_usage_confidence = 'reported',
                    context_window = 200000 WHERE id = $1::text::uuid",
            &[&CLAUDE],
        )?;
        lane.deliver(
            CLAUDE,
            SessionSource::Claude,
            HookEventType::PostCompact,
            "auto",
            PROJECT,
        )?;
        assert_eq!(
            lane.context_usage(CLAUDE)?,
            (Some("unknown".to_owned()), None)
        );
        Ok(())
    }

    /// M8. RED: no terminal owner, so 0 boundary notifications.
    #[test]
    fn post_compact_notifies_the_boundary_once() -> Result<()> {
        let lane = Lane::new()?;
        lane.deliver(
            CLAUDE,
            SessionSource::Claude,
            HookEventType::PostCompact,
            "auto",
            PROJECT,
        )?;
        assert_eq!(lane.calls.boundaries.load(Ordering::Relaxed), 1);
        Ok(())
    }

    /// M9 for Codex, Droid and Grok. RED: no sessions owner, so the stamp is absent.
    #[test]
    fn post_compact_stamps_compact_notification_for_every_other_provider() -> Result<()> {
        let lane = Lane::new()?;
        for (id, source) in [
            (CODEX, SessionSource::Codex),
            (DROID, SessionSource::Droid),
            (GROK, SessionSource::Grok),
        ] {
            lane.deliver(id, source, HookEventType::PostCompact, "auto", PROJECT)?;
            assert!(
                lane.variables(id)?.get(STAMP).is_some(),
                "{}",
                source.as_str()
            );
        }
        Ok(())
    }

    /// M9 ruling (b): the verified-Claude PostCompact is stamped by the pipeline only, so the
    /// handler writes no stamp. A subagent PostCompact never reaches the handler. Control: passes
    /// on RED; GREEN must keep it.
    #[test]
    fn verified_claude_post_compact_is_not_stamped_by_the_handler() -> Result<()> {
        let lane = Lane::new()?;
        lane.deliver(
            CLAUDE,
            SessionSource::Claude,
            HookEventType::PostCompact,
            "auto",
            PROJECT,
        )?;
        assert_eq!(lane.variables(CLAUDE)?.get(STAMP), None);
        Ok(())
    }

    /// M11. RED: no sessions owner, so the compact marker stays and the agent context is not
    /// marked for rehydration.
    #[test]
    fn grok_post_compact_refreshes_the_compacted_context() -> Result<()> {
        let lane = Lane::new()?;
        lane.hub
            .variables(GROK, &json!({"handoff_source": "compact"}))?;
        lane.deliver(
            GROK,
            SessionSource::Grok,
            HookEventType::PostCompact,
            "auto",
            PROJECT,
        )?;
        let variables = lane.variables(GROK)?;
        assert_eq!(variables.get("handoff_source"), None);
        assert_eq!(variables["_agent_context_rehydrate_pending"], json!(true));
        Ok(())
    }

    /// M11 (row 11). RED: no sessions owner, so `task_context` is not restored.
    #[test]
    fn grok_post_compact_restores_claimed_task_context() -> Result<()> {
        let lane = Lane::new()?;
        let mut admin = connect_readwrite_without_grant(lane.hub.database.url())?;
        admin.execute(
            "INSERT INTO tasks (id, project_id, title, seq_num, claimed_by_session_id)
             VALUES (gen_random_uuid(), $1::text::uuid, 'Synthetic claimed task', 1,
                     $2::text::uuid)",
            &[&PROJECT, &GROK],
        )?;
        lane.deliver(
            GROK,
            SessionSource::Grok,
            HookEventType::PostCompact,
            "auto",
            PROJECT,
        )?;
        let variables = lane.variables(GROK)?;
        let context = variables
            .get("task_context")
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(context.contains("Synthetic claimed task"), "{variables}");
        Ok(())
    }

    /// Delivers a Grok PostCompact over the stored `cache`, with one live claim, and answers the
    /// claim's id and the variables left behind.
    fn compact_over_cache(cache: impl Fn(&str) -> Value) -> Result<(String, Value)> {
        compact_over_cache_while(cache, "")
    }

    /// [`compact_over_cache`] while another connection holds what `lock` locks.
    fn compact_over_cache_while(
        cache: impl Fn(&str) -> Value,
        lock: &str,
    ) -> Result<(String, Value)> {
        let lane = Lane::new()?;
        let mut admin = connect_readwrite_without_grant(lane.hub.database.url())?;
        let live: String = admin
            .query_one(
                "INSERT INTO tasks (id, project_id, title, seq_num, claimed_by_session_id)
                 VALUES (gen_random_uuid(), $1::text::uuid, 'Synthetic live claim', 7,
                         $2::text::uuid)
                 RETURNING id::text",
                &[&PROJECT, &GROK],
            )?
            .get(0);
        admin.execute(
            "INSERT INTO session_variables (session_id, variables)
             VALUES ($1::text::uuid, $2::text::jsonb)
             ON CONFLICT (session_id) DO UPDATE SET variables = EXCLUDED.variables",
            &[&GROK, &cache(&live).to_string()],
        )?;
        // Held until `admin` drops, after the delivery has answered.
        admin.batch_execute(lock)?;
        lane.deliver(
            GROK,
            SessionSource::Grok,
            HookEventType::PostCompact,
            "auto",
            PROJECT,
        )?;
        let variables = lane.variables(GROK)?;
        let context = variables["task_context"].as_str().unwrap_or_default();
        assert!(
            context.contains("#7 [ready] Synthetic live claim"),
            "{variables}"
        );
        Ok((live, variables))
    }

    /// Python's claim reconciliation: a cached claim the session no longer owns is pruned.
    #[test]
    fn grok_post_compact_prunes_a_stale_cached_claim() -> Result<()> {
        const STALE: &str = "00000000-0000-4000-8000-00000000dead";
        let (live, variables) = compact_over_cache(
            |live| json!({"task_claimed": true, "claimed_tasks": {live: "#7", STALE: "#8"}}),
        )?;
        assert_eq!(variables["claimed_tasks"], json!({live: "#7"}));
        assert_eq!(variables["task_claimed"], true);
        Ok(())
    }

    /// Python's database fallback: an empty cache is filled from the live claims.
    #[test]
    fn grok_post_compact_fills_an_empty_claim_cache() -> Result<()> {
        let (live, variables) =
            compact_over_cache(|_| json!({"task_claimed": false, "claimed_tasks": {}}))?;
        assert_eq!(variables["claimed_tasks"], json!({live: "#7"}));
        assert_eq!(variables["task_claimed"], true);
        Ok(())
    }

    /// An equal cache is not written: a claim merge that writes always sets `active_task_id`.
    #[test]
    fn grok_post_compact_leaves_an_equal_claim_cache_unwritten() -> Result<()> {
        let (live, variables) = compact_over_cache(
            |live| json!({"task_claimed": true, "claimed_tasks": {live: "#7"}}),
        )?;
        assert_eq!(variables["claimed_tasks"], json!({live: "#7"}));
        assert_eq!(variables.get("active_task_id"), None, "{variables}");
        Ok(())
    }

    /// Another writer holds the claimed task's row throughout, so the repair cannot finish. The
    /// compaction still answers with its task context, and the cache stays as it was.
    #[test]
    fn grok_post_compact_keeps_its_context_when_the_cache_repair_cannot_finish() -> Result<()> {
        let (_, variables) = compact_over_cache_while(
            |_| json!({"task_claimed": false, "claimed_tasks": {}}),
            "BEGIN; SELECT 1 FROM tasks WHERE seq_num = 7 FOR UPDATE",
        )?;
        assert_eq!(variables["claimed_tasks"], json!({}));
        assert_eq!(variables["task_claimed"], false);
        Ok(())
    }

    /// No published frame names session `id`.
    fn no_frame_names(lane: &Lane, id: &str) {
        let frames = lane.frames.0.lock().expect("frames lock").clone();
        assert!(
            !frames.iter().any(|(_, frame)| frame.contains(id)),
            "{frames:?}"
        );
    }

    /// Security control: a PostCompact admitted for another project writes nothing. Passes on RED.
    #[test]
    fn foreign_scope_post_compact_writes_nothing() -> Result<()> {
        let lane = Lane::new()?;
        let mut admin = connect_readwrite_without_grant(lane.hub.database.url())?;
        admin.execute(
            "UPDATE sessions SET context_used_tokens = 5000, context_usage_confidence = 'reported',
                    context_window = 200000 WHERE id = $1::text::uuid",
            &[&CODEX],
        )?;
        lane.deliver(
            CODEX,
            SessionSource::Codex,
            HookEventType::PostCompact,
            "auto",
            FOREIGN_PROJECT,
        )?;
        assert_eq!(lane.variables(CODEX)?.get(STAMP), None);
        assert_eq!(lane.calls.boundaries.load(Ordering::Relaxed), 0);
        assert_eq!(
            lane.context_usage(CODEX)?,
            (Some("reported".to_owned()), Some(5000))
        );
        no_frame_names(&lane, CODEX);
        Ok(())
    }

    /// Security control: a manual or auto PreCompact admitted for another project changes no
    /// status, submits nothing, requests no watch and publishes no frame. Passes on RED.
    #[test]
    fn foreign_scope_pre_compact_writes_nothing() -> Result<()> {
        for trigger in ["manual", "auto"] {
            let lane = Lane::new()?;
            let before = lane.status(CODEX)?;
            lane.deliver(
                CODEX,
                SessionSource::Codex,
                HookEventType::PreCompact,
                trigger,
                FOREIGN_PROJECT,
            )?;
            assert_eq!(lane.status(CODEX)?, before, "{trigger}");
            assert_eq!(lane.calls.submits.load(Ordering::Relaxed), 0, "{trigger}");
            assert_eq!(lane.calls.watches.load(Ordering::Relaxed), 0, "{trigger}");
            no_frame_names(&lane, CODEX);
        }
        Ok(())
    }

    /// Best-effort control: a failed watch or summary still allows the hook. Passes on RED.
    #[test]
    fn pre_compact_always_allows() -> Result<()> {
        let lane = Lane::new()?;
        let decision = lane.deliver(
            CODEX,
            SessionSource::Codex,
            HookEventType::PreCompact,
            "manual",
            PROJECT,
        )?;
        assert_eq!(decision, HookDecision::Allow);
        Ok(())
    }

    /// H1: an auto PreCompact is held until the transcript records its compact boundary, then
    /// replayed with the next hook. RED: the base transcript reader is Unbound, so nothing is held.
    // UNVERIFIED: the Claude transcript root under LaneHandles.user_home
    // (`.claude/projects/<folder>/<external>.jsonl`), and that a PreCompact, then a BeforeAgent
    // after the boundary, is the shortest held-then-replayed sequence.
    #[test]
    fn auto_pre_compact_effects_wait_for_the_transcript_boundary() -> Result<()> {
        auto_pre_compact_settles_at_its_boundary(|_| Ok(()))
    }

    /// RED: the reader finds the newer terminal row of another machine and refuses it, so the held
    /// PreCompact never replays.
    #[test]
    fn auto_pre_compact_waits_behind_a_newer_row_of_another_machine() -> Result<()> {
        auto_pre_compact_settles_at_its_boundary(|lane| {
            add_newer_collision(lane, NODE, NODE_PROJECT, "terminal")
        })
    }

    /// RED: the reader finds the newer web chat row, which has no transcript, so the held PreCompact
    /// never replays.
    #[test]
    fn auto_pre_compact_waits_behind_a_newer_web_chat_row() -> Result<()> {
        auto_pre_compact_settles_at_its_boundary(|lane| {
            add_newer_collision(lane, HUB, PROJECT, "web_chat")
        })
    }

    /// Adds a row that shares the Claude session's external id and was updated after it.
    fn add_newer_collision(
        lane: &Lane,
        machine: &str,
        project: &str,
        session_type: &str,
    ) -> Result<()> {
        let mut admin = connect_readwrite_without_grant(lane.hub.database.url())?;
        admin.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, session_type,
                                   updated_at)
             VALUES ($1::text::uuid, $2, $3::text::uuid, 'claude', $4::text::uuid, $5,
                     now() + interval '1 minute')",
            &[
                &COLLIDING,
                &external(CLAUDE),
                &machine,
                &project,
                &session_type,
            ],
        )?;
        Ok(())
    }

    fn auto_pre_compact_settles_at_its_boundary(
        arrange: impl FnOnce(&Lane) -> Result<()>,
    ) -> Result<()> {
        let lane = Lane::new()?;
        arrange(&lane)?;
        let folder = lane.hub.home.join(".claude/projects/synthetic-project");
        std::fs::create_dir_all(&folder)?;
        let transcript = folder.join(format!("{}.jsonl", external(CLAUDE)));
        std::fs::write(&transcript, "")?;
        lane.hub.transcript(CLAUDE, &transcript)?;
        let owner = CompactionOwnership::default();
        let reader = lane.lanes.compaction().transcript();
        assert_eq!(reader.verified_parent_session(), None);
        let route = |kind| {
            let mut delivery = event(CLAUDE, SessionSource::Claude, kind, "auto");
            delivery
                .data
                .insert("transcript_path".into(), json!(transcript));
            delivery
        };
        let mut pre = route(HookEventType::PreCompact);
        let held = run(async {
            Ok(owner
                .route(
                    &mut pre,
                    EpochScope::Local,
                    OffsetDateTime::now_utc(),
                    &*reader,
                )
                .await)
        })?;
        assert!(
            matches!(&held, Ok(route) if route.held),
            "the PreCompact waits for its boundary: {held:?}"
        );
        std::fs::write(
            &transcript,
            "{\"subtype\":\"compact_boundary\",\"uuid\":\"synthetic-boundary\",\"timestamp\":\"2026-12-18T00:00:00Z\"}\n",
        )?;
        let mut settling = route(HookEventType::BeforeAgent);
        let replayed = run(async {
            Ok(owner
                .route(
                    &mut settling,
                    EpochScope::Local,
                    OffsetDateTime::now_utc(),
                    &*reader,
                )
                .await?)
        })?;
        assert!(!replayed.held);
        assert!(
            replayed
                .replays
                .iter()
                .any(|event| event.event_type == HookEventType::PreCompact),
            "the held PreCompact replays"
        );
        assert_eq!(reader.verified_parent_session(), Some(uuid(CLAUDE)?));
        Ok(())
    }
}

/// Summary scheduling (#26913, RED 5165): the agent host schedules through the compaction lane's
/// summaries, which refuse while the session services are unbound, as they are in this binary.
mod summaries {
    use gobby_daemon::hook_handlers::composer::provider_recovery::WakeBinding;
    use gobby_ingress::seams::HandlerError;
    use gobby_sessions::hook_rows::HookMutationScope;

    use super::*;
    use crate::hook_execution::{EXTERNAL, PROJECT, SESSION};

    #[test]
    fn the_agent_host_schedules_through_the_compaction_lane() -> Result<()> {
        let hub = Hub::new(Some(HUB))?;
        let lanes = Lanes::build(handles(&hub, Arc::new(Frames::default()))?, None);
        let binding = WakeBinding {
            session: uuid(SESSION)?,
            scope: HookMutationScope {
                machine_id: uuid(HUB)?,
                project_id: uuid(PROJECT)?,
            },
            source: "claude",
            external_id: EXTERNAL,
        };
        let answer = run(async { Ok(lanes.agent_host().dispatch_summary(binding).await) })?;
        assert_eq!(
            answer,
            Err(HandlerError::SeamUnavailable {
                message: "The session services are not bound".to_owned(),
            })
        );
        Ok(())
    }
}
