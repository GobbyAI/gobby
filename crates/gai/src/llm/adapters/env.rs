//! The protective preparation every real CLI launch goes through: the per-provider protective
//! arguments around the ordinary ones, the working directory, and the child environment.
//!
//! Python: `src/gobby/llm/_text_generation_adapters.py` (child env :190-193, Grok :317-344, AGY
//! :411-414, Codex :446-493, `_droid_isolated_env` :534-555), `src/gobby/llm/textgen_cwd.py:39-51`,
//! and for Claude `claude_sdk.py:86-101` and `claude_runtime.py:22, :179-182` rendered by the pinned
//! SDK 0.2.144 (`subprocess_cli.py:565-783, :809-848`).

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};

use gobby_core::child::{ChildSpec, EnvPolicy, ProviderEnvironment};

use crate::llm::generation::GenerationError;

const AGENT_TOKEN: &str = "GOBBY_AGENT_API_TOKEN";
const SDK_VERSION: &str = "0.2.144";
const REMOVE_TOKEN: &[&str] = &[AGENT_TOKEN];
// The Python daemon drops the agent token from its own environment at startup (runner.py:677-683),
// so no Python child receives it; this removal keeps that outcome for the Claude child too.
const REMOVE_CLAUDE: &[&str] = &["CLAUDECODE", AGENT_TOKEN];

/// The child for `provider`, from its ordinary arguments. Claude runs in the fixed textgen
/// directory under the home directory in place of `cwd`. Any provider or argument shape this
/// policy does not know is refused, so no unprotected launch is possible.
#[allow(
    dead_code,
    reason = "the CLI runner's real preparation calls this once it is wired"
)]
pub(crate) fn prepare(
    provider: &str,
    program: &Path,
    cwd: &Path,
    args: Vec<OsString>,
) -> Result<ChildSpec<'static>, GenerationError> {
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| failed("no home directory for the CLI child"))?;
    let cwd = if provider == "claude" {
        let textgen = home.join(".gobby").join("tmp").join("textgen");
        fs::create_dir_all(&textgen)
            .map_err(|_| failed("could not create the Claude textgen directory"))?;
        textgen
    } else {
        cwd.to_path_buf()
    };
    let args = protective_args(provider, &cwd, &home, args)?;
    let (remove, overlay) = policy(provider, &cwd)?;
    Ok(ChildSpec::new(program.as_os_str(), cwd).args(args).env(
        std::env::vars_os().collect(),
        EnvPolicy::Inherit { remove, overlay },
    ))
}

fn failed(message: &str) -> GenerationError {
    GenerationError::Failed(message.into())
}

fn os(values: &[&str]) -> Vec<OsString> {
    values.iter().map(OsString::from).collect()
}

fn starts_with(args: &[OsString], prefix: &[&str]) -> bool {
    args.len() >= prefix.len() && args.iter().zip(prefix).all(|(arg, want)| arg == want)
}

/// The ordinary arguments with each provider's protective ones placed where Python puts them.
fn protective_args(
    provider: &str,
    cwd: &Path,
    home: &Path,
    mut args: Vec<OsString>,
) -> Result<Vec<OsString>, GenerationError> {
    let shape = || failed("unexpected ordinary CLI arguments");
    match provider {
        "codex" => {
            if !starts_with(&args, &["exec"]) {
                return Err(shape());
            }
            let after_exec = os(&[
                "--ephemeral",
                "--ignore-user-config",
                "--skip-git-repo-check",
                "--ignore-rules",
                "--sandbox",
                "read-only",
            ]);
            args.splice(1..1, after_exec);
            args.splice(0..0, os(&["--ask-for-approval", "never"]));
        }
        "grok" => {
            if !starts_with(&args, &["--output-format", "plain"]) {
                return Err(shape());
            }
            let mut protective = os(&[
                "--permission-mode",
                "plan",
                "--max-turns",
                "1",
                "--no-memory",
                "--no-subagents",
                "--disable-web-search",
                "--deny",
                "*",
                "--disallowed-tools",
                "*",
                "--leader-socket",
            ]);
            protective.push(cwd.join("leader.sock").into_os_string());
            args.splice(2..2, protective);
        }
        "agy" => {
            args.insert(0, OsString::from("--sandbox"));
        }
        "droid" => {}
        "claude" => {
            // Ordinary: --output-format stream-json [--system-prompt S] [--model M]
            // --input-format stream-json. Positions count from the end, because the system
            // prompt is request text that could equal an option name.
            let len = args.len();
            if !starts_with(&args, &["--output-format", "stream-json"])
                || len < 4
                || args[len - 2] != "--input-format"
                || args[len - 1] != "stream-json"
            {
                return Err(shape());
            }
            let model_at = if len >= 6 && args[len - 4] == "--model" {
                len - 4
            } else {
                len - 2
            };
            let mut settings = os(&["--permission-mode", "default", "--settings"]);
            settings.push(home.join(".gobby/settings/headless.json").into_os_string());
            settings.push(OsString::from("--setting-sources="));
            args.splice(len - 2..len - 2, settings);
            args.splice(model_at..model_at, os(&["--tools", "", "--max-turns", "8"]));
            args.insert(2, OsString::from("--verbose"));
        }
        _ => return Err(failed("no protective policy for this CLI provider")),
    }
    Ok(args)
}

/// The keys removed from the inherited environment and the overlay set over it.
fn policy(
    provider: &str,
    cwd: &Path,
) -> Result<(&'static [&'static str], ProviderEnvironment), GenerationError> {
    let pair = |key: &str, value: &OsStr| (OsString::from(key), value.to_os_string());
    let hooks_off = pair("GOBBY_HOOKS_DISABLED", OsStr::new("1"));
    match provider {
        "codex" | "grok" | "agy" => Ok((REMOVE_TOKEN, ProviderEnvironment::from([hooks_off]))),
        "droid" => {
            let home = cwd.join("home");
            let xdg = [
                ("XDG_CONFIG_HOME", home.join(".config")),
                ("XDG_DATA_HOME", home.join(".local/share")),
                ("XDG_STATE_HOME", home.join(".local/state")),
                ("XDG_CACHE_HOME", home.join(".cache")),
            ];
            let mut overlay =
                ProviderEnvironment::from([hooks_off, pair("HOME", home.as_os_str())]);
            for (key, dir) in xdg {
                fs::create_dir_all(&dir)
                    .map_err(|_| failed("could not create the Droid isolated home"))?;
                overlay.insert(key.into(), dir.into_os_string());
            }
            Ok((REMOVE_TOKEN, overlay))
        }
        "claude" => Ok((
            REMOVE_CLAUDE,
            ProviderEnvironment::from([
                pair("CLAUDE_CODE_ENTRYPOINT", OsStr::new("sdk-py")),
                pair("CLAUDE_CODE_DISABLE_AUTO_MEMORY", OsStr::new("1")),
                pair("CLAUDE_AGENT_SDK_VERSION", OsStr::new(SDK_VERSION)),
                pair("PWD", cwd.as_os_str()),
            ]),
        )),
        _ => Err(failed("no protective policy for this CLI provider")),
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::Path;

    use gobby_core::child::{EnvPolicy, ProviderEnvironment, compose_env};

    use super::{os, policy, protective_args};

    fn protected(provider: &str, ordinary: &[&str]) -> Option<Vec<OsString>> {
        protective_args(provider, Path::new("/w"), Path::new("/h"), os(ordinary)).ok()
    }

    #[test]
    fn protective_arguments_surround_the_ordinary_ones() {
        let cases: [(&str, &[&str], &[&str]); 5] = [
            (
                "codex",
                &[
                    "exec",
                    "--output-last-message",
                    "/w/last-message.txt",
                    "--model",
                    "m",
                    "-",
                ],
                &[
                    "--ask-for-approval",
                    "never",
                    "exec",
                    "--ephemeral",
                    "--ignore-user-config",
                    "--skip-git-repo-check",
                    "--ignore-rules",
                    "--sandbox",
                    "read-only",
                    "--output-last-message",
                    "/w/last-message.txt",
                    "--model",
                    "m",
                    "-",
                ],
            ),
            (
                "grok",
                &["--output-format", "plain", "--model", "m", "--single", "p"],
                &[
                    "--output-format",
                    "plain",
                    "--permission-mode",
                    "plan",
                    "--max-turns",
                    "1",
                    "--no-memory",
                    "--no-subagents",
                    "--disable-web-search",
                    "--deny",
                    "*",
                    "--disallowed-tools",
                    "*",
                    "--leader-socket",
                    "/w/leader.sock",
                    "--model",
                    "m",
                    "--single",
                    "p",
                ],
            ),
            (
                "agy",
                &["--print-timeout", "1200s", "--print", "p"],
                &["--sandbox", "--print-timeout", "1200s", "--print", "p"],
            ),
            (
                "droid",
                &["exec", "--output-format", "text", "p"],
                &["exec", "--output-format", "text", "p"],
            ),
            (
                "claude",
                &[
                    "--output-format",
                    "stream-json",
                    "--system-prompt",
                    "s",
                    "--model",
                    "m",
                    "--input-format",
                    "stream-json",
                ],
                &[
                    "--output-format",
                    "stream-json",
                    "--verbose",
                    "--system-prompt",
                    "s",
                    "--tools",
                    "",
                    "--max-turns",
                    "8",
                    "--model",
                    "m",
                    "--permission-mode",
                    "default",
                    "--settings",
                    "/h/.gobby/settings/headless.json",
                    "--setting-sources=",
                    "--input-format",
                    "stream-json",
                ],
            ),
        ];
        for (provider, ordinary, expected) in cases {
            assert!(
                protected(provider, ordinary) == Some(os(expected)),
                "{provider} arguments"
            );
        }
        let no_model = protected(
            "claude",
            &[
                "--output-format",
                "stream-json",
                "--input-format",
                "stream-json",
            ],
        );
        let expected = os(&[
            "--output-format",
            "stream-json",
            "--verbose",
            "--tools",
            "",
            "--max-turns",
            "8",
            "--permission-mode",
            "default",
            "--settings",
            "/h/.gobby/settings/headless.json",
            "--setting-sources=",
            "--input-format",
            "stream-json",
        ]);
        assert!(
            no_model == Some(expected),
            "claude arguments without a model"
        );
    }

    #[test]
    fn unknown_providers_and_shapes_are_refused() {
        assert!(protected("other", &["p"]).is_none());
        assert!(protected("codex", &["-"]).is_none());
        assert!(protected("grok", &["--single", "p"]).is_none());
        assert!(protected("claude", &["--output-format", "stream-json"]).is_none());
        assert!(policy("other", Path::new("/w")).is_err());
    }

    #[test]
    fn environments_match_python() {
        let snapshot = ProviderEnvironment::from([
            ("GOBBY_AGENT_API_TOKEN".into(), "synthetic".into()),
            ("CLAUDECODE".into(), "1".into()),
            ("KEEP".into(), "kept".into()),
        ]);
        let compose = |provider: &str, cwd: &Path| {
            let (remove, overlay) = policy(provider, cwd).expect("known provider");
            compose_env(&snapshot, &EnvPolicy::Inherit { remove, overlay })
        };
        let plain = ProviderEnvironment::from([
            ("CLAUDECODE".into(), "1".into()),
            ("KEEP".into(), "kept".into()),
            ("GOBBY_HOOKS_DISABLED".into(), "1".into()),
        ]);
        for provider in ["codex", "grok", "agy"] {
            assert!(
                compose(provider, Path::new("/w")) == plain,
                "{provider} environment"
            );
        }
        let claude = ProviderEnvironment::from([
            ("KEEP".into(), "kept".into()),
            ("CLAUDE_CODE_ENTRYPOINT".into(), "sdk-py".into()),
            ("CLAUDE_CODE_DISABLE_AUTO_MEMORY".into(), "1".into()),
            ("CLAUDE_AGENT_SDK_VERSION".into(), "0.2.144".into()),
            ("PWD".into(), "/h/.gobby/tmp/textgen".into()),
        ]);
        assert!(
            compose("claude", Path::new("/h/.gobby/tmp/textgen")) == claude,
            "claude environment"
        );

        let dir = tempfile::tempdir().expect("temporary droid cwd");
        let home = dir.path().join("home");
        let mut droid = plain.clone();
        droid.insert("HOME".into(), home.clone().into_os_string());
        for (key, sub) in [
            ("XDG_CONFIG_HOME", ".config"),
            ("XDG_DATA_HOME", ".local/share"),
            ("XDG_STATE_HOME", ".local/state"),
            ("XDG_CACHE_HOME", ".cache"),
        ] {
            droid.insert(key.into(), home.join(sub).into_os_string());
        }
        assert!(compose("droid", dir.path()) == droid, "droid environment");
        for sub in [".config", ".local/share", ".local/state", ".cache"] {
            assert!(home.join(sub).is_dir(), "droid {sub} directory exists");
        }
    }
}
