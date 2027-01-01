//! The trusted command rewrite a `proxy_hook` rule effect defers (proxy_hooks.py:246-438). It
//! stays dormant: activation binds it into the rule pass.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use gobby_core::child::{
    BASE_ENV_ALLOW, Capture, ChildSpec, EnvPolicy, LeaderExit, ProviderEnvironment, RunOutcome,
    RunSpec, run_blocking,
};
use gobby_core::route_family::BoxFut;
use gobby_ingress::adapters::capabilities::provider_capabilities;
use gobby_ingress::integrations::rtk::{
    PROBE_OUTPUT_LIMIT, ProbeOutput, ProbeRunner, RtkProbeCache, resolve_rtk,
};
use gobby_runtime::classifier::classify_validation_command;
use gobby_runtime::classifier::shlex::{join, parse_shell_command};
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::engine::lifecycle::{ProxyContext, ProxyHooks, ProxyResult};
use gobby_workflows::engine::pass::DeferredProxyHook;
use gobby_workflows::event::{HookDecision, HookResponse, SessionSource};
use regex::Regex;
use serde_json::{Map, Value};
use unicode_properties::{GeneralCategoryGroup, UnicodeGeneralCategory};

use crate::lifecycle::pid_file::platform::open_regular_read;

#[cfg(test)]
#[path = "proxy_hooks_tests.rs"]
mod tests;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
const DENIAL_BYTES: usize = 4096;
/// The most a `.git` file is read: a `gitdir:` line is far shorter.
const GIT_FILE_BYTES: u64 = 4096;
const DEFAULT_DENIAL: &str = "RTK pipeline denied command.";

static ANSI_ESCAPE: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"\x1b(?:[@-Z\\-_]|\[[0-?]*[ -/]*[@-~])"));
// The leading shell context RTK must carry through a rewrite: the `NAME=value` words before
// the command (each value bare or quoted) or a leading `cd` segment up to its separator.
// Python's `$` also matches before a final newline, hence `\n?\z`.
static SHELL_CONTEXT_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    pattern(concat!(
        r#"^\s*(?:(?:[A-Za-z_][A-Za-z0-9_]*=(?:'[^']*'|"[^"]*"|[^\s;&|'"])*[ \t]*)+"#,
        r"|cd(?:[ \t][^;&|]*|\n?\z))",
    ))
});
// The shell separators that bound the segments whose leading executable a rewrite must keep.
static SHELL_SEGMENT_SPLIT: LazyLock<Regex> = LazyLock::new(|| pattern(r"&&|\|\||[;|&()\n]"));
// The launchers that resolve the wrapped executable from the project. The trailing group
// stands for Python's lookahead; only group 1 is read.
static PACKAGE_MANAGER_LAUNCHER: LazyLock<Regex> = LazyLock::new(|| {
    pattern(concat!(
        r"^\s*(npx|bunx|pnpm(?:[ \t]+(?:exec|dlx))?|npm[ \t]+exec|yarn(?:[ \t]+dlx)?",
        r"|bun[ \t]+x)(?:[ \t]|\n?\z)",
    ))
});
static RTK_DIAGNOSTIC_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)^\s*(?:\[rtk\s*:|rtk(?:\s+error)?\s*:)"));
static RTK_UNSUPPORTED_JQ_REWRITE: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?:^|\s)rtk\s+(?:\S*/)?jq(?:\s|\z)"));
static RTK_GIT_REWRITE: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?:^|[\s;&|(])rtk\s+(?:\S*/)?git(?:\s|\z)"));

fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("constant proxy hook pattern compiles")
}

/// The proxy hooks that resolve RTK from `env` and the managed install under `home`.
pub fn native_proxy_hooks(home: PathBuf, env: HashMap<OsString, OsString>) -> Arc<dyn ProxyHooks> {
    Arc::new(NativeProxyHooks {
        home,
        env: Arc::new(env),
        probes: Arc::new(RtkProbeCache::default()),
        unavailable_warned: AtomicBool::new(false),
    })
}

struct NativeProxyHooks {
    home: PathBuf,
    /// The approved environment snapshot: RTK's candidates, and the base its children take.
    env: Arc<HashMap<OsString, OsString>>,
    probes: Arc<RtkProbeCache>,
    /// One warning per unavailability episode; debug until RTK resolves again.
    unavailable_warned: AtomicBool,
}

/// One RTK invocation's verdict.
enum Verdict {
    Keep,
    Rewrite(String),
    Deny(String),
}

impl ProxyHooks for NativeProxyHooks {
    fn run<'a>(
        &'a self,
        hooks: &'a [DeferredProxyHook],
        data: &'a Map<String, Value>,
        context: ProxyContext<'a>,
    ) -> BoxFut<'a, Result<ProxyResult, DriverError>> {
        Box::pin(async move {
            let source = context.source.as_str();
            let Some(capabilities) = provider_capabilities(source) else {
                tracing::info!("proxy_hook: provider {source} has no adapter capabilities");
                return Ok(ProxyResult::Unchanged);
            };
            if !capabilities.supports_permission_neutral_rewrite {
                tracing::debug!(
                    "proxy_hook: provider {source} cannot rewrite input without changing permission"
                );
                return Ok(ProxyResult::Unchanged);
            }
            let Some(Value::Object(tool_input)) = data.get("tool_input") else {
                return Ok(ProxyResult::Unchanged);
            };
            let Some(Value::String(original)) = tool_input.get("command") else {
                return Ok(ProxyResult::Unchanged);
            };
            // Each handler sees the command the one before it left.
            let mut command = original.clone();
            let mut changed = false;
            for hook in hooks {
                let handler = hook.effect.handler.as_deref();
                if handler != Some("rtk") {
                    tracing::warn!(
                        "proxy_hook[{}]: unknown trusted handler {handler:?}",
                        hook.rule_name
                    );
                    continue;
                }
                match self.rtk(hook, &command, context).await {
                    Verdict::Keep => {}
                    Verdict::Rewrite(transformed) => {
                        command = transformed;
                        changed = true;
                    }
                    Verdict::Deny(reason) => {
                        return Ok(ProxyResult::Block(Box::new(HookResponse {
                            decision: HookDecision::Block,
                            reason: Some(reason),
                            ..HookResponse::default()
                        })));
                    }
                }
            }
            if !changed {
                return Ok(ProxyResult::Unchanged);
            }
            let mut rewritten = tool_input.clone();
            rewritten.insert("command".to_owned(), Value::String(command));
            Ok(ProxyResult::Changed(rewritten))
        })
    }
}

impl NativeProxyHooks {
    async fn rtk(
        &self,
        hook: &DeferredProxyHook,
        command: &str,
        context: ProxyContext<'_>,
    ) -> Verdict {
        let rule = hook.rule_name.as_str();
        if context.node_origin {
            // RTK probes and spawns on the hub; a node-origin command passes through.
            return Verdict::Keep;
        }
        if pytest_collection_command(command) {
            return Verdict::Keep;
        }
        if Instant::now() >= context.deadline {
            // The delivery has expired: nothing reads a rewrite, so no child starts.
            return Verdict::Keep;
        }
        let timeout = hook
            .effect
            .timeout_seconds
            .filter(|seconds| *seconds > 0.0)
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
            .unwrap_or(DEFAULT_TIMEOUT);
        let probe_timeout =
            (timeout / 4).clamp(Duration::from_millis(50), Duration::from_millis(500));
        let base: ProviderEnvironment = self
            .env
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();

        // The probe is synchronous: it runs on the blocking pool.
        let runner = ChildProbeRunner {
            cwd: self.home.clone(),
            base: base.clone(),
            cutoff: context.deadline,
        };
        let (probes, env, home) = (
            Arc::clone(&self.probes),
            Arc::clone(&self.env),
            self.home.clone(),
        );
        let probe = tokio::task::spawn_blocking(move || {
            resolve_rtk(&probes, &runner, &env, &home, probe_timeout)
        })
        .await
        .ok()
        .flatten();
        let Some(probe) = probe else {
            if self.unavailable_warned.swap(true, Ordering::Relaxed) {
                tracing::debug!("proxy_hook[{rule}]: compatible RTK executable unavailable");
            } else {
                tracing::warn!("proxy_hook[{rule}]: compatible RTK executable unavailable");
            }
            return Verdict::Keep;
        };
        self.unavailable_warned.store(false, Ordering::Relaxed);

        // `rewrite` is the contract stock RTK host hooks use, and `--` keeps a command that
        // starts with a hyphen from being read as a flag. The command is one argv word, and no
        // shell runs it. Past the delivery's deadline the rewrite has no reader.
        let cwd = context
            .cwd
            .filter(|cwd| !cwd.is_empty())
            .map_or_else(|| self.home.clone(), PathBuf::from);
        let deadline = Instant::now()
            .checked_add(timeout)
            .map_or(context.deadline, |end| end.min(context.deadline));
        let spec = RunSpec {
            child: ChildSpec::new(probe.path, cwd)
                .args(["rewrite", "--", command])
                .env(base, child_env()),
            stdin: None,
            stdout: Capture::Head(MAX_OUTPUT_BYTES + 1),
            stderr: Capture::Head(MAX_OUTPUT_BYTES + 1),
            leader_exit: LeaderExit::AwaitEof,
        };
        // The shared launcher runs it on the blocking pool, bounded by `deadline`.
        let outcome = match tokio::task::spawn_blocking(move || run_blocking(spec, deadline)).await
        {
            Ok(outcome) => outcome,
            Err(_) => {
                tracing::warn!("proxy_hook[{rule}]: the RTK run did not finish");
                return Verdict::Keep;
            }
        };
        let (code, capture) = match outcome {
            RunOutcome::Exited { code, capture, .. } if capture.io.is_none() => (code, capture),
            RunOutcome::TimedOut { .. } => {
                tracing::warn!("proxy_hook[{rule}]: RTK timed out");
                return Verdict::Keep;
            }
            RunOutcome::SpawnFailed(error) => {
                tracing::warn!("proxy_hook[{rule}]: RTK spawn failed: {error}");
                return Verdict::Keep;
            }
            _ => {
                tracing::warn!("proxy_hook[{rule}]: RTK ended without a readable exit");
                return Verdict::Keep;
            }
        };
        let oversized = |total: u64| total > MAX_OUTPUT_BYTES as u64;
        if code != 2 && (oversized(capture.stdout_total) || oversized(capture.stderr_total)) {
            tracing::warn!("proxy_hook[{rule}]: RTK output exceeded limit");
            return Verdict::Keep;
        }
        if code == 2 && !capture.stdout.is_empty() {
            // RTK pipeline denials carry a message; an empty exit 2 leaves the original
            // command to the host's own permission rules.
            return Verdict::Deny(denial_reason(&capture.stdout));
        }
        // Logs carry the category, exit status and byte counts. Command text and RTK output
        // can hold credentials or terminal control sequences, so neither is logged.
        if code != 0 && code != 3 {
            tracing::debug!(
                "proxy_hook[{rule}]: RTK exited {code} with {} stdout and {} stderr bytes",
                capture.stdout_total,
                capture.stderr_total
            );
            return Verdict::Keep;
        }
        if !capture.stderr.is_empty() {
            tracing::debug!(
                "proxy_hook[{rule}]: RTK wrote {} bytes to stderr",
                capture.stderr_total
            );
            return Verdict::Keep;
        }
        let Ok(transformed) = String::from_utf8(capture.stdout) else {
            tracing::warn!("proxy_hook[{rule}]: RTK output is not UTF-8");
            return Verdict::Keep;
        };
        let transformed = transformed.strip_suffix('\n').unwrap_or(&transformed);
        let transformed = transformed.strip_suffix('\r').unwrap_or(transformed);
        if transformed == command {
            return Verdict::Keep;
        }
        if !is_plausible_rewrite(transformed) {
            tracing::debug!(
                "proxy_hook[{rule}]: RTK output rejected ({} bytes)",
                transformed.len()
            );
            return Verdict::Keep;
        }
        if detaches_shell_context(command, transformed) {
            tracing::debug!("proxy_hook[{rule}]: RTK detached the shell context");
            return Verdict::Keep;
        }
        if drops_package_manager_launcher(command, transformed) {
            tracing::debug!("proxy_hook[{rule}]: RTK dropped a package-manager launcher");
            return Verdict::Keep;
        }
        // The worktree check reads the filesystem, so it runs on the blocking pool. An answer
        // that arrives after the delivery's deadline has no reader.
        let source = context.source;
        let cwd = context.cwd.filter(|cwd| !cwd.is_empty()).map(PathBuf::from);
        let rewrite = transformed.to_owned();
        let refused = tokio::task::spawn_blocking(move || {
            is_refused_worktree_git_rewrite(source, cwd.as_deref(), &rewrite)
        })
        .await;
        if Instant::now() >= context.deadline {
            tracing::debug!("proxy_hook[{rule}]: the delivery expired during the rewrite");
            return Verdict::Keep;
        }
        if refused.unwrap_or(true) {
            tracing::debug!("proxy_hook[{rule}]: keeping bare git in a linked worktree");
            return Verdict::Keep;
        }
        tracing::debug!(
            "proxy_hook[{rule}]: RTK transformed command for {}",
            context.source.as_str()
        );
        Verdict::Rewrite(transformed.to_owned())
    }
}

/// The variables an RTK child takes from the snapshot: the base list and nothing else.
fn child_env() -> EnvPolicy<'static> {
    EnvPolicy::Clear {
        allow: BASE_ENV_ALLOW,
        overlay: ProviderEnvironment::new(),
    }
}

/// Runs the RTK probe through the shared child launcher on the calling thread.
pub(crate) struct ChildProbeRunner {
    cwd: PathBuf,
    base: ProviderEnvironment,
    /// The delivery's deadline. No probe child outlives it, and none starts after it.
    cutoff: Instant,
}

impl ChildProbeRunner {
    pub(crate) fn new(cwd: PathBuf, base: ProviderEnvironment, cutoff: Instant) -> Self {
        Self { cwd, base, cutoff }
    }
}

impl ProbeRunner for ChildProbeRunner {
    fn run(&self, argv: &[OsString], timeout: Duration) -> Option<ProbeOutput> {
        let (program, args) = argv.split_first()?;
        let now = Instant::now();
        if now >= self.cutoff {
            return None;
        }
        let deadline = now
            .checked_add(timeout)
            .map_or(self.cutoff, |end| end.min(self.cutoff));
        let spec = RunSpec {
            child: ChildSpec::new(program.clone(), self.cwd.clone())
                .args(args.iter().cloned())
                .env(self.base.clone(), child_env()),
            stdin: None,
            stdout: Capture::Head(PROBE_OUTPUT_LIMIT + 1),
            stderr: Capture::Head(PROBE_OUTPUT_LIMIT + 1),
            leader_exit: LeaderExit::AwaitEof,
        };
        match run_blocking(spec, deadline) {
            RunOutcome::Exited { code, capture, .. } if capture.io.is_none() => Some(ProbeOutput {
                status: code,
                stdout: capture.stdout,
                stderr: capture.stderr,
            }),
            _ => None,
        }
    }
}

/// RTK's denial message: its first 4 KiB without ANSI escapes or unprintable characters.
fn denial_reason(stdout: &[u8]) -> String {
    let head = String::from_utf8_lossy(&stdout[..stdout.len().min(DENIAL_BYTES)]);
    let message = ANSI_ESCAPE.replace_all(&head, "");
    let reason: String = message
        .chars()
        .filter(|c| printable(*c) || matches!(c, '\n' | '\t'))
        .collect();
    match reason.trim() {
        "" => DEFAULT_DENIAL.to_owned(),
        reason => reason.to_owned(),
    }
}

/// Python's `str.isprintable()` for one character: the space, or a character outside the
/// Other and Separator general categories.
fn printable(c: char) -> bool {
    c == ' '
        || !matches!(
            c.general_category_group(),
            GeneralCategoryGroup::Other | GeneralCategoryGroup::Separator
        )
}

/// Whether `command` runs a pytest collection, whose summary RTK erases (proxy_hooks.py:70-85).
fn pytest_collection_command(command: &str) -> bool {
    const COLLECTION_FLAGS: [&str; 2] = ["--collect-only", "--co"];
    let collection_flag = |word: &&String| COLLECTION_FLAGS.contains(&word.as_str());
    parse_shell_command(command).segments.iter().any(|segment| {
        let options = segment
            .iter()
            .position(|word| word == "--")
            .map_or(&segment[..], |end| &segment[..end]);
        if !options.iter().any(|word| collection_flag(&word)) {
            return false;
        }
        // The launcher grammar, without the execution-suppression flags.
        let runnable = join(segment.iter().filter(|word| !collection_flag(word)));
        classify_validation_command(&runnable, None).is_some_and(|found| {
            let runner = &found.normalized_argv;
            let pytest = runner
                .first()
                .and_then(|first| Path::new(first).file_name())
                .is_some_and(|name| name == "pytest");
            let module = runner
                .get(1..3)
                .is_some_and(|words| words == ["-m", "pytest"]);
            found.matcher_id == "python-tests" && (pytest || module)
        })
    })
}

/// The leading assignments or `cd` segment a rewrite must keep.
fn shell_context(command: &str) -> &str {
    SHELL_CONTEXT_PREFIX
        .find(command)
        .map_or("", |found| found.as_str().trim())
}

/// Whether the rewrite moved the launcher ahead of the leading assignments or `cd`
/// (proxy_hooks.py:94-101).
fn detaches_shell_context(command: &str, transformed: &str) -> bool {
    shell_context(transformed) != shell_context(command)
}

/// Whether the rewrite dropped a segment's package-manager launcher (proxy_hooks.py:104-123).
fn drops_package_manager_launcher(command: &str, transformed: &str) -> bool {
    let rewritten: Vec<&str> = SHELL_SEGMENT_SPLIT.split(transformed).collect();
    SHELL_SEGMENT_SPLIT
        .split(command)
        .enumerate()
        .any(|(index, segment)| {
            let remainder = SHELL_CONTEXT_PREFIX
                .find(segment)
                .map_or(segment, |context| &segment[context.end()..]);
            let Some(launcher) = PACKAGE_MANAGER_LAUNCHER
                .captures(remainder)
                .and_then(|found| found.get(1))
            else {
                return false;
            };
            let kept = pattern(&format!(
                r"(?:^|[ \t]){}(?:[ \t]|\n?\z)",
                regex::escape(launcher.as_str())
            ));
            !kept.is_match(rewritten.get(index).copied().unwrap_or(""))
        })
}

/// Whether the rewrite can be a safe shell command and is no RTK diagnostic
/// (proxy_hooks.py:126-135). RTK can emit `rtk jq`, but it has no jq subcommand.
fn is_plausible_rewrite(transformed: &str) -> bool {
    !transformed.is_empty()
        && !RTK_DIAGNOSTIC_PREFIX.is_match(transformed)
        && !RTK_UNSUPPORTED_JQ_REWRITE.is_match(transformed)
        && !transformed
            .chars()
            .any(|c| u32::from(c) < 32 && !matches!(c, '\t' | '\n' | '\r'))
}

/// Whether Claude Code's linked-worktree containment would refuse an `rtk git` rewrite
/// (proxy_hooks.py:138-150): it cannot see through the RTK launcher. A checkout that cannot be
/// classified counts as refused, so the original command stays.
fn is_refused_worktree_git_rewrite(
    source: SessionSource,
    cwd: Option<&Path>,
    transformed: &str,
) -> bool {
    source == SessionSource::Claude
        && RTK_GIT_REWRITE.is_match(transformed)
        && cwd.is_some_and(|cwd| in_linked_worktree(cwd) != Some(false))
}

/// Whether `path` lies in a linked Git worktree (`linked_worktree_root`, dev.py:94-120): the
/// nearest `.git` entry is a file whose `gitdir:` names `<main>/.git/worktrees/<name>`.
/// `None` when that entry cannot be classified: a link, a special file, an unreadable or
/// oversized file, or a lookup error.
fn in_linked_worktree(path: &Path) -> Option<bool> {
    for candidate in path.ancestors() {
        let entry = candidate.join(".git");
        let kind = match fs::symlink_metadata(&entry) {
            Ok(metadata) => metadata.file_type(),
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        if kind.is_dir() {
            return Some(false);
        }
        if !kind.is_file() {
            return None;
        }
        let content = read_git_file(&entry)?;
        let Some(git_dir) = content.trim().strip_prefix("gitdir:") else {
            return Some(false);
        };
        let mut git_dir = PathBuf::from(git_dir.trim());
        if !git_dir.is_absolute() {
            let joined = candidate.join(&git_dir);
            git_dir = joined.canonicalize().unwrap_or(joined);
        }
        let worktrees = git_dir.parent();
        return Some(
            worktrees
                .and_then(Path::file_name)
                .is_some_and(|name| name == "worktrees")
                && worktrees
                    .and_then(Path::parent)
                    .and_then(Path::file_name)
                    .is_some_and(|name| name == ".git"),
        );
    }
    Some(false)
}

/// Reads a `.git` file without following a link, and only while it stays a regular file of
/// at most `GIT_FILE_BYTES`.
fn read_git_file(entry: &Path) -> Option<String> {
    let file = open_regular_read(entry).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut content = String::new();
    file.take(GIT_FILE_BYTES + 1)
        .read_to_string(&mut content)
        .ok()?;
    (u64::try_from(content.len()).ok()? <= GIT_FILE_BYTES).then_some(content)
}
