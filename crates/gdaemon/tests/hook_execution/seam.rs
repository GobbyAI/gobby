//! The dormant lanes seam: the lanes module's exported surface, the one production site of the
//! daemon-wide hook owners, the hook door's install order and empty steps, serve's gateway call,
//! and every lane's Unbound part answering as the door does today.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use gobby_agents::attention::AttentionStore;
use gobby_agents::messaging::wake::LiveWakeDispatcher;
use gobby_agents::turn::{TransitionReason, TurnEvidence};
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::Pool;
use gobby_daemon::front_door::hook_execution::lanes::{HoldInput, LaneHandles, Lanes, SweepMode};
use gobby_daemon::hook_handlers::composer::provider_recovery::{RecoveryJobs, WakeBinding};
use gobby_daemon::lifecycle::stop::control::StopControl;
use gobby_daemon::lifecycle::worker_ops::WorkerOps;
use gobby_daemon::mcp::registry_hook::NativeToolsSlot;
use gobby_daemon::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};
use gobby_ingress::pipeline::DispatchError;
use gobby_ingress::pipeline::compaction::BoundaryQuery;
use gobby_ingress::seams::HandlerError;
use gobby_ingress::sessions::coordinator::SessionCoordinator;
use gobby_ingress::sessions::preparation::PreparationEffect;
use gobby_sessions::StatusWorker;
use gobby_sessions::activity_pulse::ActivityPulse;
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_sessions::transcript_service::TranscriptHost;
use gobby_terminals::composer_ledger::BlockReason;
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{
    HookEvent, HookEventType, HookResponse, SessionSource, TurnDisposition, WaitKind,
    WaitResolution,
};
use serde_json::{Map, json};
use uuid::Uuid;

use super::{EXTERNAL, HUB, Hub, PROJECT, Parts, Recorder, SESSION, allow, uuid};

#[path = "seam/agent_matches.rs"]
mod agent_matches;
#[path = "seam/rule_driver.rs"]
mod rule_driver;

/// The serve.rs line budget the seam family shares.
const SERVE_CAP: usize = 996;

fn source(relative: &str) -> Result<String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))
}

/// The text of `name`'s body in `text`, from its signature to the closing brace at column 0.
fn body<'a>(text: &'a str, signature: &str) -> Result<&'a str> {
    let start = text
        .find(signature)
        .with_context(|| format!("no `{signature}`"))?;
    let end = text[start..]
        .find("\n}\n")
        .with_context(|| format!("`{signature}` has no closing brace"))?;
    Ok(&text[start..start + end + 2])
}

/// `text` without whitespace, and without the trailing comma rustfmt adds to a wrapped list or
/// struct literal.
fn squeezed(text: &str) -> String {
    text.split_whitespace()
        .collect::<String>()
        .replace(",)", ")")
        .replace(",}", "}")
}

/// A squeezed parameter list with each parameter name dropped, keeping only the types.
fn unnamed(params: &str) -> String {
    params
        .split(',')
        .map(|piece| match piece.split_once(':') {
            Some((name, kind)) if name.chars().all(|c| c.is_alphanumeric() || c == '_') => kind,
            _ => piece,
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// The top-level `#[cfg(test)]` attribute.
const TEST_ATTRIBUTE: &str = "#[cfg(test)]\n";

/// The first `#[cfg(test)]` attribute at column 0 in `text`.
fn top_level_test_attribute(text: &str) -> Option<usize> {
    text.match_indices(TEST_ATTRIBUTE)
        .map(|(at, _)| at)
        .find(|&at| at == 0 || text.as_bytes()[at - 1] == b'\n')
}

/// `text` without its top-level inline `#[cfg(test)]` modules, whatever their names: each is cut
/// from its attribute to its closing brace at column 0, and the code after it is kept.
fn without_test_modules(text: &str) -> String {
    let mut kept = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = top_level_test_attribute(rest) {
        kept.push_str(&rest[..at]);
        let module = &rest[at..];
        let header = module.lines().nth(1).unwrap_or_default();
        let inline = header.split_whitespace().any(|word| word == "mod") && header.ends_with('{');
        let cut = if inline {
            module.find("\n}\n").map_or(module.len(), |end| end + 3)
        } else {
            TEST_ATTRIBUTE.len()
        };
        rest = &module[cut..];
    }
    kept.push_str(rest);
    kept
}

/// The paths of the file modules that `file`'s top-level `#[cfg(test)] mod name;` declarations
/// pull in: a `#[path]` target, or `name.rs`, `name/mod.rs` and the `name/` directory beside it.
fn test_module_paths(file: &Path, text: &str) -> Vec<PathBuf> {
    let Some(dir) = file.parent() else {
        return Vec::new();
    };
    let stem = file.file_stem().and_then(|stem| stem.to_str());
    let base = match stem {
        Some("lib" | "main" | "mod") | None => dir.to_path_buf(),
        Some(stem) => dir.join(stem),
    };
    let mut paths = Vec::new();
    let mut rest = text;
    while let Some(at) = top_level_test_attribute(rest) {
        rest = &rest[at + TEST_ATTRIBUTE.len()..];
        let mut target = None;
        for line in rest.lines() {
            if let Some(path) = line
                .strip_prefix("#[path = \"")
                .and_then(|path| path.strip_suffix("\"]"))
            {
                target = Some(dir.join(path));
            } else if line.starts_with("#[") {
                continue;
            } else {
                let declared = line.rsplit("mod ").next().filter(|_| line.contains("mod "));
                if let Some(name) = declared.and_then(|name| name.strip_suffix(';')) {
                    match target.take() {
                        Some(path) => paths.push(path),
                        None => paths.extend([
                            base.join(format!("{name}.rs")),
                            base.join(name).join("mod.rs"),
                            base.join(name),
                        ]),
                    }
                }
                break;
            }
        }
    }
    paths
}

/// Every `.rs` file under `dir`, except `tests/` directories, `tests.rs` and `*_tests.rs`.
fn source_files(dir: &Path, found: &mut Vec<(PathBuf, String)>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned();
        if path.is_dir() {
            if name != "tests" {
                source_files(&path, found)?;
            }
            continue;
        }
        if !name.ends_with(".rs") || name == "tests.rs" || name.ends_with("_tests.rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path)?;
        found.push((path, text));
    }
    Ok(())
}

/// The production source under `src/`: test files, every file module a `#[cfg(test)] mod`
/// declaration pulls in (with its child modules), and every inline test module are left out.
fn production_sources(dir: &Path, found: &mut Vec<(PathBuf, String)>) -> Result<()> {
    let mut files = Vec::new();
    source_files(dir, &mut files)?;
    let test_modules: Vec<PathBuf> = files
        .iter()
        .flat_map(|(path, text)| test_module_paths(path, text))
        .collect();
    found.extend(
        files
            .into_iter()
            .filter(|(path, _)| !test_modules.iter().any(|test| path.starts_with(test)))
            .map(|(path, text)| (path, without_test_modules(&text))),
    );
    Ok(())
}

#[test]
fn the_lanes_module_exports_only_the_declared_surface() -> Result<()> {
    let lanes = source("src/front_door/hook_execution/lanes.rs")?;
    let mut exported: Vec<String> = lanes
        .lines()
        .filter_map(|line| {
            let item = line.strip_prefix("pub ")?;
            let mut words = item.split(|c: char| !c.is_alphanumeric() && c != '_');
            let kind = words.next()?;
            let name = match kind {
                "use" => item.rsplit("::").next()?.trim_end_matches(';'),
                _ => words.find(|word| !word.is_empty())?,
            };
            Some(format!("{kind} {name}"))
        })
        .collect();
    exported.sort();
    let mut expected = [
        "struct AttributionBundle",
        "trait BackgroundWaits",
        "trait CompactionDelivery",
        "trait CompactionPart",
        "use BoundCallError",
        "use DeliveryOwners",
        "use DoorRuleDriver",
        "trait HelpRoutingSource",
        "struct HoldAdmission",
        "struct HoldInput",
        "trait HoldOpen",
        "trait HookBroadcast",
        "trait Interactions",
        "struct LaneHandles",
        "trait LaneOverrides",
        "use LaneShellLedger",
        "use {PromptEffects, effects}",
        "use installed_catalog",
        "use LaneToolServices",
        "struct Lanes",
        "use {DoorLifecycle, ObservationLane}",
        "trait PendingReceiptSweep",
        "struct PromptPorts",
        "trait RuleBypass",
        "trait ServerNameSuggestions",
        "trait SummaryScheduler",
        "enum SweepMode",
        "trait ToolAttribution",
        "trait TurnComposer",
        "struct WebhookPorts",
        "trait WorkerHandoff",
        "use WorktreeLane",
    ]
    .map(str::to_owned)
    .to_vec();
    expected.sort();
    assert_eq!(exported, expected);

    let mut accessors: Vec<&str> = body(&lanes, "impl Lanes {")?
        .lines()
        .filter_map(|line| {
            line.strip_prefix("    pub fn ")
                .or_else(|| line.strip_prefix("    pub async fn "))
        })
        .filter_map(|line| line.split(['(', '<']).next())
        .collect();
    accessors.sort_unstable();
    let mut declared = [
        "agent_host",
        "agent_instructions",
        "agent_prompts",
        "background_waits",
        "broadcast",
        "build",
        "compaction",
        "end_services",
        "handles",
        "help_routing",
        "hold_open",
        "observation",
        "processor",
        "receipt_inbox",
        "receipt_sweep",
        "registered_tools",
        "remaining_preparation",
        "rule_bypass",
        "server_names",
        "session_start",
        "skill_hints",
        "startup_claim_commit",
        "stop_runtime",
        "tool_attribution",
        "turns",
        "turns_arc",
        "webhooks",
        "worker_handoff",
        "worktree",
    ];
    declared.sort_unstable();
    assert_eq!(accessors, declared);

    // Per-delivery inputs are taken per call: the attribution scope and the help routing read.
    let flat = squeezed(&lanes);
    for signature in [
        "pubfntool_attribution(&self,scope:HookMutationScope)->AttributionBundle<'_>",
        "pubfnhelp_routing(&self)->BoxFut<'_,Arc<dynHelpRouting+Send+Sync>>",
        "fnsweep<'a>(&'a self,scope:&'aEpochScope,mode:SweepMode)",
        "pubhold_open_interactions:Option<Arc<dynInteractions>>",
        "pubbroker:BroadcastBroker",
        "pubattention:Arc<AttentionStore>",
        "pubtraitToolAttribution:SkillMetadataSource+Sync{",
        "fnnormalize<'a>(&'aself,scope:EpochScope,event:&'amutHookEvent)",
    ] {
        let signature = signature.replace(' ', "");
        assert!(flat.contains(&signature), "lanes.rs declares `{signature}`");
    }
    // Attribution schedules its handoffs through the one worker handoff built first.
    let build = squeezed(body(&lanes, "impl Lanes {")?);
    let first = build
        .find("letworker_handoff=")
        .context("build makes the worker handoff first")?;
    let services = build
        .find("tool_attribution::services(&handles,Arc::clone(&worker_handoff))")
        .context("attribution takes the worker handoff")?;
    assert!(first < services);
    // So does the compaction part, with the one turn composer the lanes expose.
    for step in [
        "letturns=",
        "compaction::part(&handles,Arc::clone(&turns),Arc::clone(&worker_handoff))",
    ] {
        assert!(build.contains(step), "build runs `{step}`");
    }

    let mut lane_files: Vec<&str> = lanes
        .lines()
        .filter_map(|line| line.strip_prefix("mod ")?.strip_suffix(';'))
        .collect();
    lane_files.sort_unstable();
    assert_eq!(
        lane_files,
        [
            "agent",
            "compaction",
            "composition",
            "continuation",
            "hold_open",
            "inline_mcp",
            "observation",
            "preparation",
            "project_reads",
            "prompt",
            "queued_calls",
            "rule_driver",
            "session_end",
            "session_start",
            "session_start_response",
            "stop",
            "test_speech",
            "tool",
            "tool_attribution",
            "turns",
            "webhooks",
            "worker_handoff",
            "worktree",
        ]
    );

    let execution = source("src/front_door/hook_execution.rs")?;
    assert!(execution.lines().any(|line| line == "pub mod lanes;"));
    let owners = source("src/hook_edit_owners.rs")?;
    assert!(
        owners
            .lines()
            .any(|line| line.starts_with("pub type IndexNotification<'a> ="))
    );
    Ok(())
}

#[test]
fn one_production_site_builds_the_daemon_wide_hook_owners() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut sources = Vec::new();
    production_sources(&root, &mut sources)?;
    for (owner, constructors) in [
        ("LiveWakeDispatcher", ["::default()"].as_slice()),
        ("RecoveryJobs", ["::new()"].as_slice()),
        ("SessionCoordinator", ["::default()"].as_slice()),
        (
            "AttentionStore",
            ["::new(", "::with_frame_publisher("].as_slice(),
        ),
        ("NativeAttentionHost", ["::new("].as_slice()),
    ] {
        let calls: Vec<String> = constructors
            .iter()
            .map(|constructor| format!("{owner}{constructor}"))
            .collect();
        let sites: Vec<(String, usize)> = sources
            .iter()
            .filter_map(|(path, text)| {
                let count: usize = calls.iter().map(|call| text.matches(call).count()).sum();
                let relative = path.strip_prefix(&root).ok()?.display().to_string();
                (count > 0).then_some((relative, count))
            })
            .collect();
        assert_eq!(
            sites,
            [("serve/hook_door.rs".to_owned(), 1)],
            "{owner} has one production construction site"
        );
    }
    // LaneOverrides is a test seam: nothing under src/ implements it, and the door's one
    // Lanes::build passes None for it.
    let mut builds = Vec::new();
    for (path, text) in &sources {
        let relative = path.strip_prefix(&root)?.display().to_string();
        assert!(
            !text.contains("LaneOverrides for "),
            "{relative} implements LaneOverrides"
        );
        for (at, _) in text.match_indices("Lanes::build(") {
            // The call ends at its own closing parenthesis: it may sit inside a larger expression.
            let call = &text[at..];
            let mut depth = 0_usize;
            let end = call
                .char_indices()
                .find(|&(_, c)| {
                    match c {
                        '(' => depth += 1,
                        ')' => depth -= 1,
                        _ => return false,
                    }
                    depth == 0
                })
                .map_or(call.len(), |(index, _)| index + 1);
            builds.push((relative.clone(), squeezed(&call[..end])));
        }
    }
    assert!(
        builds.len() <= 1,
        "Lanes::build has one production site: {builds:?}"
    );
    for (relative, call) in &builds {
        assert!(
            call.ends_with(",None)"),
            "{relative} passes overrides: {call}"
        );
    }
    Ok(())
}

/// Only the lanes and the door that dispatches them name `Lanes`. The door reads one inserted set
/// from its context, and no production code inserts one.
#[test]
fn only_the_door_and_its_lanes_name_the_built_lanes() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut sources = Vec::new();
    production_sources(&root, &mut sources)?;
    let mut named = Vec::new();
    for (path, text) in &sources {
        let relative = path.strip_prefix(&root)?.display().to_string();
        let squeezed = squeezed(text);
        assert!(
            !squeezed.contains("insert(Lanes"),
            "{relative} inserts lanes"
        );
        let mut words = text.split(|c: char| !c.is_alphanumeric() && c != '_');
        // The node agent family has a type of its own by this name.
        if words.any(|word| word == "Lanes") && !relative.starts_with("nodes/agents/") {
            let reads = squeezed.matches("extension::<Lanes>()").count();
            named.push((relative, reads));
        }
    }
    named.sort();
    let hook = "front_door/hook_execution";
    let expected = [
        (".rs", 1),
        ("/answer.rs", 0),
        ("/lanes.rs", 0),
        ("/lanes/composition.rs", 0),
        ("/lanes/composition/chain.rs", 0),
        ("/lanes/composition/native.rs", 0),
        ("/lanes/composition/native/session_end/durable.rs", 0),
        ("/lanes/prompt/effects.rs", 0),
        ("/lanes/rule_driver.rs", 0),
        ("/lanes/tool_attribution/delivery.rs", 0),
    ]
    .map(|(file, reads)| (format!("{hook}{file}"), reads));
    assert_eq!(named, expected);
    Ok(())
}

#[test]
fn the_hook_door_installs_the_lane_handles_in_order() -> Result<()> {
    let door = source("src/serve/hook_door.rs")?;
    let install = squeezed(body(&door, "pub(super) async fn install(")?);
    assert_eq!(
        install,
        concat!(
            "pub(super)asyncfninstall(ctx:&FamilyContext,parts:&mutContextParts,native_chat:bool)",
            "->std::io::Result<()>{",
            "install_with_processor(ctx,parts,NATIVE_PROCESSOR_CUT,NATIVE_CUT,native_chat).await}"
        )
    );
    let install = squeezed(body(&door, "async fn install_with_processor(")?);
    let mut last = 0;
    for step in [
        "inputs(ctx,parts)",
        "lane_handles(ctx,parts,&inputs)",
        "hook_extensions_with_backend(inputs,&mutparts.extensions,backend).await",
        "bind_drain_consumers(ctx,parts,door,",
        "lifecycle_feeds(ctx,parts,door)",
        "crate::chat_hosts::runtime::publish(ctx,parts)?",
        "lethold_open_interactions=interactions(ctx,parts).await;",
        "parts.extensions.insert(LaneHandles{drain:lane_drain,hold_open_interactions,..handles})",
        "publish_waits(&mutserved,parts,hub,waits)",
        "publish_door(served,parts,native).await",
    ] {
        let at = install
            .find(step)
            .with_context(|| format!("install has no `{step}`"))?;
        ensure!(at >= last, "install runs `{step}` out of order");
        last = at;
    }

    let publish = squeezed(body(&door, "async fn publish_door(")?);
    let processor = publish
        .find("install_processor(&mutserved,parts).await")
        .context("the processor is installed before publication")?;
    let handoff = publish
        .find("HookDoorHandoff(Mutex::new(Some(served)))")
        .context("the served door is published")?;
    assert!(
        processor < handoff,
        "processor installation precedes handoff"
    );

    let consumers = squeezed(body(&door, "fn bind_drain_consumers(")?);
    let recovery = consumers
        .find("recovery_steps(ctx,parts,&door)")
        .context("the lane and shutdown receive the recovery drain")?;
    let publish = consumers
        .find("publish_lane(")
        .context("the lane receives the shared drain")?;
    assert!(recovery < publish, "recovery precedes lane publication");

    let handles = body(&door, "fn lane_handles(")?;
    for io in [".await", "fs::", "env::", "read_", "spawn"] {
        assert!(!handles.contains(io), "the lane handles do no `{io}`");
    }

    let shutdown = body(&door, "pub(super) async fn shutdown(")?;
    let drained = shutdown
        .find("door.shutdown_audit(bound).await")
        .context("shutdown drains the audit")?;
    let stopped = shutdown
        .find("stop_recovery(drain).await")
        .context("shutdown stops recovery")?;
    assert!(drained < stopped, "recovery stops after the audit drains");

    let flat = squeezed(&door);
    for signature in [
        "fnrecovery_steps(_ctx:&FamilyContext,_parts:&mutContextParts,door:&HookDoor)->Option<Arc<HubInboxDrain>>{door.shared_drain()}",
        "fnlifecycle_feeds(ctx:&FamilyContext,parts:&mutContextParts,door:&HookDoor){",
        "asyncfninteractions(ctx:&FamilyContext,parts:&mutContextParts)->Option<Arc<dynInteractions>>{interactions_with(ctx,parts,pending_interaction_cut(ctx)).await}",
        "asyncfnstop_recovery(drain:Option<Arc<HubInboxDrain>>)",
        "pub(super)fnbind(ctx:&FamilyContext)->Option<ServedDoor>",
        "pub(super)asyncfnshutdown(served:Option<ServedDoor>)",
    ] {
        assert!(
            flat.contains(signature),
            "hook_door.rs declares `{signature}`"
        );
    }
    let gateway = flat
        .split("pubfngateway(")
        .nth(1)
        .context("hook_door.rs declares gateway")?;
    let gateway = &gateway[..gateway.find('{').context("gateway has a body")?];
    assert_eq!(
        unnamed(gateway),
        "&BTreeMap<String,RouteBackend>,Option<Arc<dynPreDispatch>>,&mutExtensions)\
         ->Option<Arc<dynPreDispatch>>"
    );
    Ok(())
}

/// The lanes' attention store publishes through the daemon's one frame publisher.
#[test]
fn the_lanes_attention_store_publishes_through_the_daemon() -> Result<()> {
    let door = source("src/serve/hook_door.rs")?;
    let handles = squeezed(body(&door, "fn lane_handles(")?);
    assert!(handles.contains(
        "attention:Arc::new(AttentionStore::with_frame_publisher(Arc::clone(&inputs.pool),\
         ||(Utc::now(),Instant::now()),Arc::clone(&parts.publisher)"
    ));
    Ok(())
}

/// A served door that never reaches shutdown still drains its audit and stops recovery, when a
/// runtime is there to run it.
#[test]
fn a_dropped_served_door_still_shuts_down() -> Result<()> {
    let door = source("src/serve/hook_door.rs")?;
    let dropped = squeezed(body(&door, "impl Drop for ServedDoor {")?);
    for step in ["Handle::try_current()", ".spawn(shutdown(Some("] {
        assert!(dropped.contains(step), "the drop runs `{step}`");
    }
    assert!(!dropped.contains("block_on"), "a drop never blocks");
    Ok(())
}

/// Guard: the door's rule pass and the lanes resolve a hook's project through one function.
#[test]
fn one_function_resolves_a_hooks_project() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/front_door");
    let mut sources = Vec::new();
    production_sources(&root, &mut sources)?;
    let sites: Vec<String> = sources
        .iter()
        .filter(|(_, text)| text.contains("resolve_hook_project("))
        .filter_map(|(path, _)| Some(path.strip_prefix(&root).ok()?.display().to_string()))
        .collect();
    assert_eq!(sites, ["hook_execution/lanes/project_reads.rs"]);
    let replay = source("src/front_door/hook_execution/replay.rs")?;
    assert!(body(&replay, "async fn pass(")?.contains("resolve_project("));
    Ok(())
}

/// Guard: only the front door's kernel observation makes a verified peer.
#[test]
fn one_production_site_verifies_a_socket_peer() -> Result<()> {
    let call = ["VerifiedSocketPeer", "::new("].concat();
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut sites = Vec::new();
    for member in ["gdaemon/src", "gingress/src"] {
        let root = crates.join(member);
        let mut sources = Vec::new();
        production_sources(&root, &mut sources)?;
        for (path, text) in &sources {
            let relative = path.strip_prefix(&root)?.display().to_string();
            sites.extend(text.matches(&call).map(|_| format!("{member}/{relative}")));
        }
    }
    assert_eq!(sites, ["gdaemon/src/front_door/peer_identity.rs"]);
    Ok(())
}

#[test]
fn the_hook_door_warns_for_each_missing_serve_handle() -> Result<()> {
    let door = source("src/serve/hook_door.rs")?;
    let reads: [(&str, &str, &[&str]); 2] = [
        (
            "fn inputs(",
            "DOOR_UNBOUND",
            &["serve_pool()", "TranscriptHost", "NativeToolsSlot"],
        ),
        (
            "fn lane_handles(",
            "LANES_UNBOUND",
            &[
                "WorkerOps",
                "ActivityPulse",
                "TranscriptHost",
                "NativeToolsSlot",
                "StatusWorker",
                "BroadcastBroker",
                "AdminLifecyclePorts",
            ],
        ),
    ];
    for (step, unbound, handles) in reads {
        let text = squeezed(body(&door, step)?);
        for handle in handles {
            let read = match handle.strip_suffix("()") {
                Some(method) => format!(
                    "present(ctx.{handle},{unbound},\"{}\")",
                    method.replace('_', "")
                ),
                None => format!("present(ctx.extension::<{handle}>(),{unbound},\"{handle}\")"),
            };
            assert!(
                text.contains(&read),
                "{step} reads `{handle}` through `{read}`"
            );
        }
        // Every handle is read before any is refused, so each missing one is warned.
        assert!(
            !text.contains("serve_pool()?"),
            "{step} refuses before warning"
        );
        assert!(!text.contains(">()?"), "{step} refuses before warning");
    }
    let present = squeezed(body(&door, "fn present<T>(")?);
    assert!(
        present.contains("ifvalue.is_none(){tracing::warn!(target:TARGET,handle,\"{unbound}\");}")
    );
    Ok(())
}

#[test]
fn serve_publishes_its_broadcast_broker_to_the_hook_door() -> Result<()> {
    let flat = squeezed(&[source("src/serve.rs")?, source("src/serve/start.rs")?].concat());
    assert_eq!(
        flat.matches("extensions.insert(broker.clone());").count(),
        1
    );
    Ok(())
}

#[test]
fn serve_routes_its_gateway_policy_through_the_hook_door() -> Result<()> {
    let serve = source("src/serve.rs")?;
    let lines = serve.lines().count();
    assert!(lines <= SERVE_CAP, "serve.rs has {lines} lines");
    let flat = squeezed(&[serve, source("src/serve/start.rs")?].concat());
    assert!(flat.contains(
        "letpolicy=hook_door::gateway(&bootstrap.front_door.routes,mcp::serve_policy(policy_worker()),&mutextensions);"
    ));
    assert_eq!(flat.matches("mcp::serve_policy(").count(), 1);
    Ok(())
}

pub(super) fn handles(hub: &Hub) -> Result<LaneHandles> {
    let hub_id = uuid(HUB)?;
    Ok(lane_handles(&hub.pool, &hub.transcripts, &hub.home, hub_id))
}

/// The handles serve inserts beside the hook door, over one hub.
pub(crate) fn lane_handles(
    pool: &Arc<Pool>,
    transcripts: &TranscriptHost,
    home: &Path,
    hub: Uuid,
) -> LaneHandles {
    let (_publisher, config) = config_channel(ConfigEpoch::unpublished());
    LaneHandles {
        comms_mirror_read: None,
        attached_speech: None,
        pool: Arc::clone(pool),
        home: home.to_path_buf(),
        user_home: home.to_path_buf(),
        hub,
        config,
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
        worker_ops: Arc::new(WorkerOps::new(tokio::sync::watch::channel(None).1)),
        activity: Arc::new(ActivityPulse::default()),
        transcripts: Arc::new(transcripts.clone()),
        tools: Arc::new(NativeToolsSlot::default()),
        status: Arc::new(StatusWorker(Arc::new(|_, _| {}))),
        wake: Arc::new(LiveWakeDispatcher::default()),
        recovery: Arc::new(RecoveryJobs::new()),
        drain: None,
        coordinator: Arc::new(SessionCoordinator::default()),
        hold_open_interactions: None,
        broker: BroadcastBroker::default(),
        stop: StopControl::new().0,
        attention: Arc::new(AttentionStore::new(
            Arc::clone(pool),
            || (chrono::Utc::now(), Instant::now()),
            |_frame| Box::pin(async {}),
        )),
    }
}

fn event() -> HookEvent {
    HookEvent {
        event_type: HookEventType::BeforeAgent,
        session_id: EXTERNAL.to_owned(),
        source: SessionSource::Claude,
        timestamp: time::OffsetDateTime::UNIX_EPOCH,
        data: Map::new(),
        machine_id: Some(HUB.to_owned()),
        cwd: None,
        user_id: None,
        project_id: Some(PROJECT.to_owned()),
        task_id: None,
        workflow_id: None,
        metadata: Map::new(),
        lifecycle: Default::default(),
    }
}

fn evidence() -> TurnEvidence {
    TurnEvidence {
        source: "claude".to_owned(),
        generation: None,
        provider_turn_key: None,
        request_id: None,
        cursor: None,
        event_time: chrono::DateTime::<chrono::Utc>::UNIX_EPOCH,
    }
}

#[test]
fn production_lanes_answer_unbound_as_the_door_does_today() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let parts = Parts::with(&Recorder::new(allow));
    let lanes = Lanes::build(handles(&hub)?, parts.lanes);
    let binding = WakeBinding {
        session: uuid(SESSION)?,
        scope: HookMutationScope {
            machine_id: uuid(HUB)?,
            project_id: uuid(PROJECT)?,
        },
        source: "claude",
        external_id: EXTERNAL,
    };
    let mut event = event();
    let exported = HookResponse::default();
    let payload = json!({});
    let result = Map::new();
    let translate = |_: HookResponse| Map::new();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        assert!(!lanes.rule_bypass().bypass(&event, None).await);
        let held = lanes
            .hold_open()
            .hold(HoldInput {
                scope: &EpochScope::Local,
                session: None,
                hook_type: "PreToolUse",
                source: "claude",
                payload: &payload,
                result: &result,
                authority: None,
                write_timeout: std::time::Duration::from_secs(26),
                translate: &translate,
            })
            .await?;
        assert_eq!(held, None);
        lanes
            .broadcast()
            .broadcast(&EpochScope::Local, None, &event, &exported)
            .await;
        for mode in [SweepMode::Live, SweepMode::Replay] {
            lanes
                .receipt_sweep()
                .sweep(&EpochScope::Local, mode)
                .await?;
        }
        lanes.background_waits().clear(binding).await?;

        // A hook that carries no report asks nothing (_agent.py:98-100); a malformed report is
        // dropped and the hook still answers (_agent.py:101-103).
        let unbound = |message: &str| {
            Err(HandlerError::SeamUnavailable {
                message: message.to_owned(),
            })
        };
        let agent_host = lanes.agent_host();
        assert_eq!(
            agent_host.dispatch_summary(binding).await,
            unbound("The session services are not bound")
        );
        assert_eq!(agent_host.report_attention(binding, &event).await, Ok(()));
        for (report, answer) in [
            (json!(null), Ok(())),
            (json!({"synthetic": "report"}), Ok(())),
        ] {
            event.data.insert("attention_metadata".to_owned(), report);
            assert_eq!(agent_host.report_attention(binding, &event).await, answer);
        }
        event.data.remove("attention_metadata");

        let turns = lanes.turns();
        let at = chrono::DateTime::<chrono::Utc>::UNIX_EPOCH;
        turns.submitted(binding, at).await?;
        turns.queued_submitted(binding, at).await?;
        turns.clear_submit(binding, at).await?;
        turns.open_wait(binding).await?;
        turns.close_wait(binding, WaitResolution::Resumed).await?;
        turns.hold(binding, BlockReason::ProviderLimit).await?;
        let begun = turns.begin(binding, evidence()).await?;
        assert!(
            begun.is_some_and(
                |turn| !turn.applied && turn.reason == Some(TransitionReason::SessionNotFound)
            ),
            "the turn lane reports a missing session unapplied"
        );
        turns.resume(binding, evidence(), None).await?;
        turns
            .end(binding, TurnDisposition::Completed, evidence())
            .await?;
        turns
            .enter(binding, WaitKind::Approval, "wait-1", evidence())
            .await?;
        turns
            .resolve(binding, "wait-1", WaitResolution::Resumed, evidence())
            .await?;
        assert_eq!(turns.generation(binding).await?, None);

        let handoff = lanes.worker_handoff();
        handoff.after_tool(binding, &event).await;
        handoff.stop(binding).await;
        handoff.compact_boundary(binding).await;
        handoff.codex_compact_watch(binding).await;

        let attribution = lanes.tool_attribution(binding.scope);
        assert_eq!(
            attribution.services.resolve_project(Some("/srv")).await?,
            None
        );
        attribution
            .services
            .normalize(EpochScope::Local, &mut event)
            .await?;
        attribution
            .services
            .schedule_handoff(binding, &event)
            .await?;
        assert!(attribution.skills.installed(None, true).await?.is_empty());
        assert!(
            attribution
                .skills
                .exclusions(uuid(SESSION)?, None)
                .await?
                .is_empty()
        );

        assert!(
            lanes
                .webhooks()
                .blocking(&event, std::time::Instant::now())
                .await?
                .is_none()
        );
        lanes.webhooks().dispatch(&event, &exported).await?;

        assert_eq!(
            lanes
                .help_routing()
                .await
                .help_prefix("/gobby help")
                .as_deref(),
            Some("/gobby")
        );

        let preparation = lanes.remaining_preparation();
        assert!(
            preparation
                .effect(
                    &mut event,
                    EpochScope::Local,
                    None,
                    PreparationEffect::EnrichTaskContext
                )
                .await?
                .is_none()
        );
        preparation.reconcile(&mut event).await?;
        assert_eq!(
            preparation.tool_classes(&event).await?,
            ToolClassPolicy::default()
        );

        let mut response = HookResponse::default();
        let observers = lanes.observation().observers();
        observers.enrich(&event, &mut response, &[]).await?;
        observers.broadcast(&event, &response).await?;
        // Bound: without a platform session the response carries the event's identity only.
        let mut expected = HookResponse::default();
        for (key, value) in [
            ("external_id", EXTERNAL),
            ("machine_id", HUB),
            ("project_id", PROJECT),
        ] {
            expected.metadata.insert(key.into(), json!(value));
        }
        assert_eq!(format!("{response:?}"), format!("{expected:?}"));

        // Bound: the session is not stored in the admitted scope, so the turn read refuses; the
        // door admits the ended run, so the lane admits none.
        let end = lanes.end_services();
        assert!(matches!(
            end.attested_turns(binding).await,
            Err(HandlerError::SeamUnavailable { message })
                if message == "the session-end lane could not read the turn generation"
        ));
        assert!(matches!(end.admit_run(binding).await, Ok(None)));
        assert!(matches!(end.workflow_cleanup_available(), Ok(true)));

        let compaction = lanes.compaction();
        let now = chrono::DateTime::<chrono::Utc>::UNIX_EPOCH;
        let delivery = compaction.delivery(None, binding.scope, false, now);
        let ports = delivery.ports();
        assert!(ports.bound.is_none());
        assert!(ports.attention.is_some());
        assert!(ports.sessions.is_none());
        assert!(ports.terminal.is_none());
        assert!(ports.summaries.is_some());
        assert!(matches!(
            compaction
                .transcript()
                .scan(&event, BoundaryQuery::Newest)
                .await,
            Ok(None)
        ));
        anyhow::Ok(())
    })?;
    assert!(lanes.stop_runtime().is_some());
    assert_eq!(
        lanes.receipt_inbox(),
        Some(hub.home.join("hooks").join("inbox").as_path())
    );
    assert!(matches!(
        lanes.server_names().suggested_names(SESSION),
        Err(DispatchError::SeamUnavailable)
    ));
    assert!(matches!(
        lanes.server_names().stage_suggested_names(SESSION, &[]),
        Err(DispatchError::SeamUnavailable)
    ));
    assert!(
        lanes
            .processor()
            .is_some_and(|processor| !processor.is_running()),
        "the end lane fills the processor slot dormant"
    );
    Ok(())
}
