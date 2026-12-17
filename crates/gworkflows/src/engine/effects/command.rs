//! The `run_command` effect (workflows/engine/run_command_effects.py:58-412): a bounded
//! hook command through the caller's [`CommandRunner`] port. Every runner, host and deadline
//! outcome fails open: it is audited and the pass goes on.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use gobby_core::json::{Json as PyJson, PYTHON, dumps};
use serde_json::{Map, Value as Json};
use uuid::Uuid;

use crate::definitions::{RuleEffect, RuleTriggerEvent};
use crate::normalize::normalize_tool_fields;
use crate::seams::NodeCheckoutBackend;

use super::super::PassError;
use super::super::compiled::CompiledRule;
use super::super::external_commands::{
    BackgroundCommands, BackgroundKey, CommandRequest, CommandRunnerError, RunCommandAudit,
    RunCommandHost, RunCommandPhase, RunCommandScope, RunCommandStatus, STDERR_LIMIT_BYTES,
    STDOUT_LIMIT_BYTES, ScriptTarget,
};
use super::super::pass::Run;

/// `_RUN_COMMAND_DEFAULT_TIMEOUT_SECONDS`.
const FOREGROUND_DEFAULT: Duration = Duration::from_secs(5);
/// `_RUN_COMMAND_BACKGROUND_DEFAULT_TIMEOUT_SECONDS`.
const BACKGROUND_DEFAULT: Duration = Duration::from_secs(30);
/// `_RUN_COMMAND_INLINE_FLOOR_SECONDS`.
const INLINE_FLOOR: Duration = Duration::from_secs(1);
/// `BLOCKING_EFFECT_BUDGET_SECONDS` (hooks/effect_deadline.py).
const BLOCKING_BUDGET_SECONDS: f64 = 20.0;

impl<B: NodeCheckoutBackend + Send> Run<'_, '_, '_, '_, '_, B> {
    /// Run the effect's command; true when a foreground execution was attempted or a background
    /// launch was accepted.
    pub(super) async fn run_command(
        &mut self,
        rule: &CompiledRule,
        effect: &RuleEffect,
    ) -> Result<bool, PassError> {
        let input = self.input();
        let Some(scope) = input.host.run_commands() else {
            return Ok(false);
        };
        // A command spawns on the hub, so a node-origin event runs nothing.
        if self.node_origin() {
            return Ok(false);
        }
        // The process runs only in the caller-verified checkout.
        let Some(checkout) = input.project_path else {
            return Ok(false);
        };
        // The pass sees the data as the provider runs it; the command sees it normalized again
        // without input rewriting, as `build_run_command_payload` does.
        let mut data = self.data().clone();
        let normalized = normalize_tool_fields(self.reads(), &mut data, false).is_ok();
        let Some(stdin) = normalized
            .then(|| payload(data, checkout, input.event_type))
            .flatten()
        else {
            tracing::warn!(rule = %rule.name, "run_command: event payload could not be encoded");
            return Ok(false);
        };
        let job = Job {
            host: scope.host.clone(),
            rule_name: rule.name.clone(),
            rule_id: rule.id,
            platform_session_id: scope.platform_session_id,
            project_id: input.project_id,
            command: effect.command.clone().unwrap_or_default(),
            cwd: PathBuf::from(checkout),
            stdin,
            skill: effect.skill.clone(),
            script: effect.script.clone(),
        };
        if effect.background {
            return Ok(launch(scope, job, effect.timeout_seconds, input.project_id));
        }

        let cap = Duration::from_secs_f64(
            effect
                .timeout_seconds
                .unwrap_or(FOREGROUND_DEFAULT.as_secs_f64())
                .min(BLOCKING_BUDGET_SECONDS),
        );
        let floor = INLINE_FLOOR.min(cap);
        let host = &scope.host;
        let remaining = || match scope.blocking_deadline {
            None => cap,
            Some(deadline) => deadline.saturating_duration_since(host.now()).min(cap),
        };
        let preparation = floor.max(remaining());
        let started = host.now();
        let Some(prepared) = job.prepare(preparation, false).await else {
            return Ok(false);
        };
        let unused = preparation.saturating_sub(host.now().saturating_duration_since(started));
        let execution = floor.max(remaining().min(unused));
        let Some(context) = job.execute(prepared, execution, false).await else {
            return Ok(false);
        };
        if let Some(context) = context
            && effect.inject_result
        {
            self.context.push((format!("rule:{}", rule.name), context));
        }
        Ok(true)
    }
}

/// `build_run_command_payload` over the normalized event data, as Python `json.dumps` bytes.
/// The payload `cwd` is event data only; the process cwd is the verified checkout.
/// Declared residual: where the shell metadata orders its keys unlike Python (a validated
/// `git apply` places `canonical_code_navigation_segments` earlier), the bytes differ in key
/// order only; the parsed values match.
fn payload(mut payload: Map<String, Json>, checkout: &str, event_type: &str) -> Option<Vec<u8>> {
    let cwd = match payload.get("cwd") {
        Some(Json::String(cwd)) if !cwd.is_empty() => cwd.clone(),
        _ => checkout.to_owned(),
    };
    payload.insert("cwd".to_owned(), Json::String(cwd));
    if !payload.contains_key("hook_event_name") {
        let name = if event_type == RuleTriggerEvent::AfterTool.as_str() {
            "PostToolUse"
        } else {
            "Stop"
        };
        payload.insert("hook_event_name".to_owned(), Json::from(name));
    }
    dumps(&PyJson::from(&Json::Object(payload)), PYTHON)
        .ok()
        .map(String::into_bytes)
}

/// Claim the background key and hand the work to the host; true when the launch was accepted.
fn launch(
    scope: &RunCommandScope,
    job: Job,
    timeout_seconds: Option<f64>,
    project_id: Option<Uuid>,
) -> bool {
    let key = match scope.platform_session_id {
        Some(platform_session_id) => BackgroundKey::Verified {
            platform_session_id,
            rule_id: job.rule_id,
        },
        None => BackgroundKey::Unverified {
            project_id,
            session_id: scope.session_id.clone(),
            rule_id: job.rule_id,
        },
    };
    let Some(claim) = Claim::take(&scope.background, key) else {
        tracing::info!(
            rule = %job.rule_name,
            session_id = %scope.session_id,
            "run_command: suppressed duplicate background run"
        );
        return false;
    };
    let timeout = timeout_seconds
        .map(|seconds| Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX))
        .unwrap_or(BACKGROUND_DEFAULT);
    // The claim lives in the work, so finishing, dropping or refusing it releases the key.
    let work = Box::pin(async move {
        job.run_background(timeout).await;
        drop(claim);
    });
    scope.host.spawn(work).is_ok()
}

/// A live background key; dropping it releases the key.
struct Claim {
    background: Arc<BackgroundCommands>,
    key: BackgroundKey,
}

impl Claim {
    fn take(background: &Arc<BackgroundCommands>, key: BackgroundKey) -> Option<Self> {
        let mut live = background
            .live
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        live.insert(key.clone()).then(|| Self {
            background: background.clone(),
            key,
        })
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.background
            .live
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.key);
    }
}

/// What a prepared command adds to its request: the skill's environment and script.
struct Prepared {
    env: BTreeMap<String, String>,
    script: Option<ScriptTarget>,
}

/// One command run, owned so background work can outlive the pass.
struct Job {
    host: Arc<dyn RunCommandHost>,
    rule_name: String,
    rule_id: Uuid,
    platform_session_id: Option<Uuid>,
    project_id: Option<Uuid>,
    command: Vec<String>,
    cwd: PathBuf,
    stdin: Vec<u8>,
    skill: Option<String>,
    script: Option<String>,
}

impl Job {
    /// The audit row of this run, with no execution facts yet.
    fn audit(
        &self,
        status: RunCommandStatus,
        phase: RunCommandPhase,
        timeout: Duration,
        background: bool,
    ) -> Option<RunCommandAudit> {
        Some(RunCommandAudit {
            platform_session_id: self.platform_session_id?,
            rule_name: self.rule_name.clone(),
            rule_id: self.rule_id,
            status,
            phase,
            skill: self.skill.clone(),
            script: self.script.clone(),
            duration: Duration::ZERO,
            exit_code: None,
            stdout_bytes: 0,
            stderr_bytes: 0,
            timeout,
            overflow_stream: None,
            background,
        })
    }

    /// Writes the audit row, which exists only for a verified platform session.
    async fn record(&self, audit: Option<RunCommandAudit>) {
        if let Some(audit) = audit {
            self.host.audit(audit).await;
        }
    }

    /// `_prepare_run_command`: materialize the skill within `timeout` and confine its script.
    /// A failure is audited and answers `None`.
    async fn prepare(&self, timeout: Duration, background: bool) -> Option<Prepared> {
        let (Some(skill), Some(script)) = (&self.skill, &self.script) else {
            return Some(Prepared {
                env: BTreeMap::new(),
                script: None,
            });
        };
        let started = self.host.now();
        let status = match tokio::time::timeout(
            timeout,
            self.host.materialize(skill, self.project_id),
        )
        .await
        {
            Ok(Ok(materialized)) if contained(&materialized.scripts_dir, script) => {
                return Some(Prepared {
                    env: materialized.environment,
                    script: Some(ScriptTarget {
                        scripts_dir: materialized.scripts_dir,
                        script: script.clone(),
                    }),
                });
            }
            Ok(_) => RunCommandStatus::SkillResolutionError,
            Err(_) => RunCommandStatus::SkillResolutionTimeout,
        };
        tracing::warn!(
            rule = %self.rule_name,
            status = status.as_str(),
            skill = %skill,
            script = %script,
            timeout_seconds = timeout.as_secs_f64(),
            "run_command: skill resolution failed (fail-open)"
        );
        let audit = self
            .audit(
                status,
                RunCommandPhase::SkillResolution,
                timeout,
                background,
            )
            .map(|audit| RunCommandAudit {
                duration: self.host.now().saturating_duration_since(started),
                ..audit
            });
        self.record(audit).await;
        None
    }

    /// `_execute_run_command`: one runner call, audited. `None` when no dispatch was available;
    /// otherwise the command context, if its output carried one.
    async fn execute(
        &self,
        prepared: Prepared,
        timeout: Duration,
        background: bool,
    ) -> Option<Option<String>> {
        let request = CommandRequest {
            argv: self.command.clone(),
            cwd: self.cwd.clone(),
            env: prepared.env,
            stdin: self.stdin.clone(),
            timeout,
            stdout_limit: STDOUT_LIMIT_BYTES,
            stderr_limit: STDERR_LIMIT_BYTES,
            script: prepared.script,
        };
        let started = self.host.now();
        let reply = self.host.runner().run(request).await;
        let duration = self.host.now().saturating_duration_since(started);
        // An unavailable runner dispatched nothing, though the audit vocabulary calls it a
        // spawn error.
        let unavailable = matches!(reply, Err(CommandRunnerError::SeamUnavailable));
        let mut context = None;
        let (status, exit_code, stdout_bytes, stderr_bytes, overflow_stream) = match reply {
            Ok(result) if result.exit_status != Some(0) => (
                RunCommandStatus::NonzeroExit,
                result.exit_status,
                result.stdout_bytes,
                result.stderr_bytes,
                None,
            ),
            Ok(result) => {
                let status = match parse_output(&result.stdout) {
                    Some(found) => {
                        context = found;
                        RunCommandStatus::Success
                    }
                    None => RunCommandStatus::InvalidOutput,
                };
                (
                    status,
                    Some(0),
                    result.stdout_bytes,
                    result.stderr_bytes,
                    None,
                )
            }
            Err(CommandRunnerError::SeamUnavailable) => {
                (RunCommandStatus::SpawnError, None, 0, 0, None)
            }
            Err(CommandRunnerError::Failed {
                stdout_bytes,
                stderr_bytes,
            }) => (
                RunCommandStatus::SpawnError,
                None,
                stdout_bytes,
                stderr_bytes,
                None,
            ),
            Err(CommandRunnerError::TimedOut {
                stdout_bytes,
                stderr_bytes,
            }) => (
                RunCommandStatus::Timeout,
                None,
                stdout_bytes,
                stderr_bytes,
                None,
            ),
            Err(CommandRunnerError::OutputLimit {
                stream,
                stdout_bytes,
                stderr_bytes,
            }) => (
                RunCommandStatus::OutputLimit,
                None,
                stdout_bytes,
                stderr_bytes,
                Some(stream),
            ),
        };
        if status != RunCommandStatus::Success {
            tracing::warn!(
                rule = %self.rule_name,
                status = status.as_str(),
                timeout_seconds = timeout.as_secs_f64(),
                elapsed_seconds = duration.as_secs_f64(),
                "run_command: command failed (fail-open)"
            );
        }
        let audit = self
            .audit(status, RunCommandPhase::Execution, timeout, background)
            .map(|audit| RunCommandAudit {
                duration,
                exit_code,
                stdout_bytes,
                stderr_bytes,
                overflow_stream,
                ..audit
            });
        self.record(audit).await;
        (!unavailable).then_some(context)
    }

    /// `_run_command_then_deliver`: the background run, its budget spent by preparation, and its
    /// context delivered to the verified session only.
    async fn run_background(self, timeout: Duration) {
        let started = self.host.now();
        let Some(prepared) = self.prepare(timeout, true).await else {
            return;
        };
        let spent = self.host.now().saturating_duration_since(started);
        let remaining = timeout.saturating_sub(spent);
        if remaining.is_zero() {
            let audit = self.audit(
                RunCommandStatus::DeadlineExhausted,
                RunCommandPhase::Execution,
                Duration::ZERO,
                true,
            );
            return self.record(audit).await;
        }
        let context = self.execute(prepared, remaining, true).await.flatten();
        if let (Some(context), Some(platform_session_id)) = (context, self.platform_session_id) {
            self.host.deliver(platform_session_id, context).await;
        }
    }
}

/// `resolve_materialized_skill_script`: `script` names a file inside the scripts root after
/// every link resolves.
fn contained(scripts_dir: &Path, script: &str) -> bool {
    let Ok(root) = scripts_dir.canonicalize() else {
        return false;
    };
    if !root.is_dir() {
        return false;
    }
    root.join(script)
        .canonicalize()
        .is_ok_and(|target| target.starts_with(&root) && target.is_file())
}

/// `_parse_command_output`: `None` for invalid output, else the context it carries.
///
/// Declared difference: the output is read as strict JSON. Python's `json.loads` also accepts
/// `NaN`, `Infinity`, `-Infinity`, an out-of-range float, a lone surrogate escape and nesting
/// beyond 128 levels; here such a reply is refused whole as invalid output, its context
/// included.
fn parse_output(stdout: &[u8]) -> Option<Option<String>> {
    if stdout.iter().all(|byte| PYTHON_BYTE_SPACE.contains(byte)) {
        return Some(None);
    }
    let text = std::str::from_utf8(stdout).ok()?;
    let Json::Object(parsed) = serde_json::from_str::<Json>(text).ok()? else {
        return None;
    };
    let context = |object: &Map<String, Json>| match object.get("additionalContext") {
        Some(Json::String(context)) if !context.trim_matches(is_python_space).is_empty() => {
            Some(context.clone())
        }
        _ => None,
    };
    let hook_specific = match parsed.get("hookSpecificOutput") {
        Some(Json::Object(hook_specific)) => context(hook_specific),
        _ => None,
    };
    Some(hook_specific.or_else(|| context(&parsed)))
}

/// `bytes.strip()` whitespace.
const PYTHON_BYTE_SPACE: [u8; 6] = [b' ', b'\t', b'\n', b'\r', 0x0b, 0x0c];

/// `str.strip()` whitespace: Unicode White_Space plus the ASCII separators U+001C..U+001F.
fn is_python_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}
