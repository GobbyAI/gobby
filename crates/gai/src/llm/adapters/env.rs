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

use gobby_core::child::{ChildSpec, EnvPolicy, KeyCase, ProviderEnvironment, compose_env_with};

use super::codex::KEY_VARIABLE;
use crate::llm::generation::GenerationError;

const AGENT_TOKEN: &str = "GOBBY_AGENT_API_TOKEN";
/// Credentials of the daemon that no provider CLI and no gcode tool call inherits.
pub(crate) const INHERITED_CREDENTIALS: &[&str] = &[
    KEY_VARIABLE,
    AGENT_TOKEN,
    "DATABASE_URL",
    "GCODE_DATABASE_URL",
    "GOBBY_POSTGRES_DSN",
    "GOBBY_DATABASE_URL",
];
const SDK_VERSION: &str = "0.2.144";
const REMOVE_TOKEN: &[&str] = &[AGENT_TOKEN];
// The Python daemon drops the agent token from its own environment at startup (runner.py:677-683),
// so no Python child receives it; this removal keeps that outcome for the Claude child too.
const REMOVE_CLAUDE: &[&str] = &["CLAUDECODE", AGENT_TOKEN];

/// The child for `provider`, from its ordinary arguments. Claude runs in the fixed textgen
/// directory under the home directory in place of `cwd`. Any provider or argument shape this
/// policy does not know is refused, so no unprotected launch is possible. `extra` joins the
/// provider's overlay for this launch only.
pub(crate) fn prepare(
    provider: &str,
    program: &Path,
    cwd: &Path,
    args: Vec<OsString>,
    extra: ProviderEnvironment,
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
    let (remove, mut overlay) = policy(provider, &cwd)?;
    overlay.extend(extra);
    // No credential the daemon inherited reaches a child; an endpoint child gets its own only
    // through `extra`. They leave the snapshot because the remove set applies after the overlay.
    // Python passes the endpoint key and the database addresses through (child env :190-193);
    // operator ruling "7. Strip" for the key, docs/port/record.md (#27345) for the addresses.
    let snapshot = strip_credentials(std::env::vars_os().collect(), KeyCase::HOST);
    if provider == "droid" {
        seed_droid_factory(&snapshot, &cwd.join("home"))
            .map_err(|_| failed("could not seed the Droid isolated home"))?;
    }
    Ok(ChildSpec::new(program.as_os_str(), cwd)
        .args(args)
        .env(snapshot, EnvPolicy::Inherit { remove, overlay }))
}

/// The inherited environment without the daemon's credentials, with keys compared under `case`.
fn strip_credentials(snapshot: ProviderEnvironment, case: KeyCase) -> ProviderEnvironment {
    let policy = EnvPolicy::Inherit {
        remove: INHERITED_CREDENTIALS,
        overlay: ProviderEnvironment::new(),
    };
    compose_env_with(&snapshot, &policy, case)
}

/// Copies only the auth and config support of the real Factory home into the Droid isolated
/// home (Python `_seed_droid_factory_state`, `_text_generation_adapters.py:558-620`).
fn seed_droid_factory(snapshot: &ProviderEnvironment, home: &Path) -> std::io::Result<()> {
    const EXCLUDED: [&str; 7] = [
        "sessions",
        "logs",
        "temp",
        "telemetry",
        "background-processes.json",
        "background-tasks.json",
        "history.json",
    ];
    const TOP_LEVEL_DIRS: [&str; 3] = ["certs", "droids", "hooks"];
    const FILE_KEYWORDS: [&str; 9] = [
        "auth",
        "cert",
        "config",
        "credential",
        "hint",
        "host",
        "mcp",
        "setting",
        "token",
    ];

    // Python `_should_seed_droid_factory_path`.
    fn admits(relative: &Path) -> bool {
        let owned: Vec<String> = relative
            .iter()
            .map(|part| part.to_string_lossy().into_owned())
            .collect();
        let parts: Vec<&str> = owned.iter().map(String::as_str).collect();
        if parts.iter().any(|part| EXCLUDED.contains(part)) {
            return false;
        }
        match parts.as_slice() {
            [] | ["cache", "search", ..] => false,
            [top, ..] if TOP_LEVEL_DIRS.contains(top) => true,
            ["cache", second, ..] => *second == "certs",
            ["plugins", rest @ ..] => matches!(
                rest,
                ["installed_plugins.json"] | ["known_marketplaces.json"] | ["marketplaces", ..]
            ),
            [name] => {
                let normalized = name.to_lowercase().replace('-', "_");
                FILE_KEYWORDS
                    .iter()
                    .any(|keyword| normalized.contains(keyword))
            }
            _ => false,
        }
    }

    if snapshot
        .get(OsStr::new("FACTORY_API_KEY"))
        .is_some_and(|key| !key.is_empty())
    {
        return Ok(());
    }
    let Some(real_home) = snapshot
        .get(OsStr::new("HOME"))
        .filter(|home| !home.is_empty())
    else {
        return Ok(());
    };
    let source = Path::new(real_home).join(".factory");
    if !source.is_dir() {
        return Ok(());
    }
    let target = home.join(".factory");
    let mut pending = vec![PathBuf::new()];
    while let Some(relative_dir) = pending.pop() {
        // As in Python's walk, a directory that cannot be listed is skipped.
        let Ok(entries) = fs::read_dir(source.join(&relative_dir)) else {
            continue;
        };
        for entry in entries.flatten() {
            let relative = relative_dir.join(entry.file_name());
            // The file type is read without following links, so a symlink is never copied or
            // walked.
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if admits(&relative) {
                    fs::create_dir_all(target.join(&relative))?;
                    pending.push(relative);
                } else if relative == Path::new("cache") || relative == Path::new("plugins") {
                    // Unadmitted containers are walked because admitted paths sit below them.
                    pending.push(relative);
                }
            } else if kind.is_file() && admits(&relative) {
                let destination = target.join(&relative);
                if let Some(parent) = destination.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::copy(entry.path(), &destination)?;
            }
        }
    }
    Ok(())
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
            // An endpoint's `-c` overrides come before `exec` (Python
            // `_text_generation_adapters.py:482`).
            let exec = args
                .chunks(2)
                .take_while(|pair| pair.len() == 2 && pair[0] == "-c")
                .count()
                * 2;
            if args.get(exec).is_none_or(|arg| arg != "exec") {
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
            args.splice(exec + 1..exec + 1, after_exec);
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
                hooks_off,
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

    use gobby_core::child::{EnvPolicy, KeyCase, ProviderEnvironment, compose_env};

    use super::{KEY_VARIABLE, os, policy, protective_args, strip_credentials};

    /// The endpoint credential leaves the inherited environment under the host's key rule: only
    /// its exact name where keys are byte-exact, and any ASCII spelling where they are not.
    #[test]
    fn endpoint_key_strip_follows_the_key_rule() {
        let spelled = OsString::from("Gobby_Codex_Endpoint_Api_Key");
        let kept = OsString::from("SYNTHETIC_KEPT");
        let snapshot = ProviderEnvironment::from([
            (
                OsString::from(KEY_VARIABLE),
                OsString::from("synthetic-exact"),
            ),
            (spelled.clone(), OsString::from("synthetic-spelled")),
            (kept.clone(), OsString::from("synthetic-kept")),
        ]);
        let exact = strip_credentials(snapshot.clone(), KeyCase::Exact);
        assert!(
            exact.keys().eq([&spelled, &kept]),
            "byte-exact keys remove only the exact name"
        );
        let insensitive = strip_credentials(snapshot, KeyCase::Insensitive);
        assert!(
            insensitive.keys().eq([&kept]),
            "case-insensitive keys remove every spelling of the name"
        );
    }

    /// No provider CLI learns a database address that the daemon inherited.
    #[test]
    fn no_provider_inherits_a_database_address() {
        let names = [
            "DATABASE_URL",
            "GCODE_DATABASE_URL",
            "GOBBY_POSTGRES_DSN",
            "GOBBY_DATABASE_URL",
        ];
        let mut inherited: ProviderEnvironment = names
            .iter()
            .map(|name| (OsString::from(name), OsString::from("fixture-only")))
            .collect();
        inherited.insert("SYNTHETIC_KEPT".into(), "kept".into());
        let directory = tempfile::tempdir().expect("temporary cwd");
        for provider in ["codex", "grok", "agy", "droid", "claude"] {
            let snapshot = strip_credentials(inherited.clone(), KeyCase::HOST);
            let (remove, overlay) = policy(provider, directory.path()).expect("known provider");
            let child = compose_env(&snapshot, &EnvPolicy::Inherit { remove, overlay });
            let left: Vec<_> = names
                .iter()
                .filter(|name| child.contains_key(&OsString::from(name)))
                .collect();
            assert!(left.is_empty(), "{provider} inherits {left:?}");
            assert!(child.contains_key(&OsString::from("SYNTHETIC_KEPT")));
        }
        let spelled = ProviderEnvironment::from([("Database_Url".into(), "fixture-only".into())]);
        assert!(strip_credentials(spelled, KeyCase::Insensitive).is_empty());
    }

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
    fn environments_match_python_with_native_claude_hook_guard() {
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
            ("GOBBY_HOOKS_DISABLED".into(), "1".into()),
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

    /// Every path under `root`, relative and sorted; directories end in `/`.
    #[cfg(unix)]
    fn tree(root: &Path) -> Vec<String> {
        fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).expect("readable tree") {
                let path = entry.expect("tree entry").path();
                let relative = path.strip_prefix(root).expect("under root");
                let relative = relative.to_str().expect("UTF-8 fixture path").to_owned();
                if path.is_dir() && !path.is_symlink() {
                    out.push(format!("{relative}/"));
                    walk(root, &path, out);
                } else {
                    out.push(relative);
                }
            }
        }
        let mut out = Vec::new();
        walk(root, root, &mut out);
        out.sort();
        out
    }

    fn snapshot(home: Option<&Path>, api_key: bool) -> ProviderEnvironment {
        let mut snapshot = ProviderEnvironment::new();
        if let Some(home) = home {
            snapshot.insert("HOME".into(), home.as_os_str().to_owned());
        }
        if api_key {
            snapshot.insert("FACTORY_API_KEY".into(), "synthetic-factory-key".into());
        }
        snapshot
    }

    // Python: _seed_droid_factory_state and _should_seed_droid_factory_path
    // (src/gobby/ai/_text_generation_adapters.py:75-99, 558-620).
    #[cfg(unix)]
    #[test]
    fn droid_seed_copies_only_admitted_factory_state() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let real = tempfile::tempdir().expect("synthetic real home");
        let factory = real.path().join(".factory");
        let files = [
            "auth.json",
            "config.json",
            "settings.json",
            "mcp.json",
            "Host-Config.json",
            "random.txt",
            "history.json",
            "extra/config.json",
            "sessions/s.json",
            "logs/l.log",
            "droids/a.md",
            "droids/sessions/s.json",
            "hooks/h.sh",
            "certs/c.pem",
            "cache/certs/x.pem",
            "cache/search/y.json",
            "cache/other/z.json",
            "plugins/installed_plugins.json",
            "plugins/known_marketplaces.json",
            "plugins/other.json",
            "plugins/marketplaces/m/n.json",
        ];
        for file in files {
            let path = factory.join(file);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("fixture dir");
            std::fs::write(&path, format!("synthetic {file}")).expect("fixture file");
        }
        std::fs::create_dir_all(factory.join("droids/empty")).expect("empty admitted dir");
        std::fs::set_permissions(
            factory.join("auth.json"),
            std::fs::Permissions::from_mode(0o600),
        )
        .expect("owner-only fixture");
        symlink(factory.join("auth.json"), factory.join("token-link")).expect("file symlink");

        let target = tempfile::tempdir().expect("isolated home");
        super::seed_droid_factory(&snapshot(Some(real.path()), false), target.path())
            .expect("seed succeeds");
        let seeded = target.path().join(".factory");
        let expected = [
            "Host-Config.json",
            "auth.json",
            "cache/",
            "cache/certs/",
            "cache/certs/x.pem",
            "certs/",
            "certs/c.pem",
            "config.json",
            "droids/",
            "droids/a.md",
            "droids/empty/",
            "hooks/",
            "hooks/h.sh",
            "mcp.json",
            "plugins/",
            "plugins/installed_plugins.json",
            "plugins/known_marketplaces.json",
            "plugins/marketplaces/",
            "plugins/marketplaces/m/",
            "plugins/marketplaces/m/n.json",
            "settings.json",
        ];
        assert!(
            seeded.is_dir() && tree(&seeded) == expected,
            "seeded Factory tree"
        );
        for file in expected.iter().filter(|path| !path.ends_with('/')) {
            assert!(
                std::fs::read(seeded.join(file)).ok()
                    == Some(format!("synthetic {file}").into_bytes()),
                "{file} content"
            );
        }
        let mode = std::fs::metadata(seeded.join("auth.json"))
            .map(|meta| meta.permissions().mode() & 0o777)
            .ok();
        assert!(mode == Some(0o600), "owner-only mode kept");
    }

    #[test]
    fn droid_seed_skips_with_api_key_or_without_real_state() {
        let real = tempfile::tempdir().expect("synthetic real home");
        std::fs::create_dir_all(real.path().join(".factory")).expect("factory dir");
        std::fs::write(real.path().join(".factory/auth.json"), "synthetic").expect("auth");
        let bare = tempfile::tempdir().expect("home without Factory state");
        for (case, env) in [
            ("api key", snapshot(Some(real.path()), true)),
            ("no home", snapshot(None, false)),
            ("no factory", snapshot(Some(bare.path()), false)),
        ] {
            let target = tempfile::tempdir().expect("isolated home");
            super::seed_droid_factory(&env, target.path()).expect("seed succeeds");
            assert!(
                !target.path().join(".factory").exists(),
                "{case}: nothing seeded"
            );
        }
    }
}
