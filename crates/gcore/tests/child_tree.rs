//! The shared child launcher's environment scope and executable lookup. A real child, the
//! harness-free `child_tree_fixture` named by `GOBBY_TEST_CHILD_FIXTURE`, reports the
//! environment it actually received.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;

#[path = "child_tree/adapter.rs"]
mod adapter;
#[cfg(unix)]
#[path = "child_tree/descriptors.rs"]
mod descriptors;
#[cfg(all(feature = "fake-child", any(target_os = "macos", target_os = "linux")))]
#[path = "child_tree/fake_child.rs"]
mod fake_child;
#[cfg(target_os = "macos")]
#[path = "child_tree/lookup.rs"]
mod lookup;
#[cfg(unix)]
#[path = "child_tree/one_shot.rs"]
mod one_shot;
#[cfg(unix)]
#[path = "child_tree/owned.rs"]
mod owned;
#[cfg(windows)]
#[path = "child_tree/windows_teardown.rs"]
mod windows_teardown;

use adapter::{
    BASE_ENV_ALLOW, EnvPolicy, KeyCase, LookupMode, ProviderEnvironment, compose_env,
    compose_env_with, is_drive_relative, resolve_executable,
};

/// The daemon-only variables no child may receive: the agent API token
/// (`src/gobby/utils/local_token.py:120`), the hub URL and a synthetic sentinel.
const DAEMON_ONLY: [&str; 3] = [
    "GOBBY_AGENT_API_TOKEN",
    "DATABASE_URL",
    "GOBBY_S13_DAEMON_SENTINEL",
];

fn fixture() -> PathBuf {
    PathBuf::from(std::env::var_os("GOBBY_TEST_CHILD_FIXTURE").expect(
        "GOBBY_TEST_CHILD_FIXTURE names the child_tree_fixture test binary; cargo nextest sets \
         it through the gcore-child-fixtures setup script in .config/nextest.toml",
    ))
}

fn env(pairs: &[(&str, &str)]) -> ProviderEnvironment {
    pairs
        .iter()
        .map(|(key, value)| (OsString::from(key), OsString::from(value)))
        .collect()
}

/// An approved snapshot holding every base key, an ordinary key, and the daemon-only keys.
fn snapshot() -> ProviderEnvironment {
    let mut snapshot: ProviderEnvironment = BASE_ENV_ALLOW
        .iter()
        .map(|key| (OsString::from(key), OsString::from(format!("base-{key}"))))
        .collect();
    snapshot.insert("GOBBY_S13_ORDINARY".into(), "ordinary".into());
    for key in DAEMON_ONLY {
        snapshot.insert(key.into(), "daemon-only-value".into());
    }
    snapshot
}

/// Starts the fixture with exactly `env` and returns what it received.
fn child_env(env: &ProviderEnvironment) -> BTreeMap<OsString, OsString> {
    let output = Command::new(fixture())
        .arg("--print-env")
        .env_clear()
        .envs(env)
        .output()
        .expect("start the child fixture");
    assert!(output.status.success(), "child fixture failed");
    let mut fields = output.stdout.split(|byte| *byte == 0);
    let mut received = BTreeMap::new();
    while let (Some(key), Some(value)) = (fields.next(), fields.next()) {
        if key.is_empty() {
            break;
        }
        // SAFETY: the fixture wrote these bytes from `OsStr::as_encoded_bytes` on this host.
        let (key, value) = unsafe {
            (
                OsStr::from_encoded_bytes_unchecked(key).to_owned(),
                OsStr::from_encoded_bytes_unchecked(value).to_owned(),
            )
        };
        received.insert(key, value);
    }
    received
}

fn assert_no_daemon_only(received: &BTreeMap<OsString, OsString>) {
    for key in DAEMON_ONLY {
        assert!(
            !received.keys().any(|name| name.eq_ignore_ascii_case(key)),
            "{key} reached the child"
        );
    }
    assert!(
        !received.values().any(|value| value == "daemon-only-value"),
        "a daemon-only value reached the child under another name"
    );
}

#[test]
fn clear_and_inherit_do_not_forward_daemon_secrets() {
    let snapshot = snapshot();

    let cleared = compose_env(
        &snapshot,
        &EnvPolicy::Clear {
            allow: &["HOME", "PATH", "GOBBY_S13_ORDINARY"],
            overlay: env(&[("GOBBY_S13_OVERLAY", "overlay")]),
        },
    );
    let received = child_env(&cleared);
    assert_no_daemon_only(&received);
    assert_eq!(
        received.get(OsStr::new("HOME")),
        snapshot.get(OsStr::new("HOME"))
    );
    assert_eq!(
        received.get(OsStr::new("PATH")),
        snapshot.get(OsStr::new("PATH"))
    );
    assert_eq!(
        received
            .get(OsStr::new("GOBBY_S13_ORDINARY"))
            .map(OsString::as_os_str),
        Some(OsStr::new("ordinary"))
    );
    assert_eq!(
        received
            .get(OsStr::new("GOBBY_S13_OVERLAY"))
            .map(OsString::as_os_str),
        Some(OsStr::new("overlay"))
    );
    assert!(
        !received.contains_key(OsStr::new("USER")),
        "an unlisted key was copied"
    );

    // The overlay tries to bring an excluded inherited key back; the removal runs last.
    let inherited = compose_env(
        &snapshot,
        &EnvPolicy::Inherit {
            remove: &DAEMON_ONLY,
            overlay: env(&[
                ("DATABASE_URL", "reintroduced"),
                ("GOBBY_S13_OVERLAY", "overlay"),
            ]),
        },
    );
    let received = child_env(&inherited);
    assert_no_daemon_only(&received);
    assert!(
        !received.values().any(|value| value == "reintroduced"),
        "the overlay reintroduced a removed key"
    );
    assert_eq!(
        received
            .get(OsStr::new("GOBBY_S13_ORDINARY"))
            .map(OsString::as_os_str),
        Some(OsStr::new("ordinary"))
    );
    assert_eq!(
        received
            .get(OsStr::new("GOBBY_S13_OVERLAY"))
            .map(OsString::as_os_str),
        Some(OsStr::new("overlay"))
    );
}

#[test]
fn voice_env_omits_daemon_only_variables() {
    let snapshot = snapshot();
    let composed = compose_env(
        &snapshot,
        &EnvPolicy::Clear {
            allow: BASE_ENV_ALLOW,
            overlay: ProviderEnvironment::new(),
        },
    );
    let expected: ProviderEnvironment = BASE_ENV_ALLOW
        .iter()
        .map(|key| (OsString::from(key), OsString::from(format!("base-{key}"))))
        .collect();
    assert_eq!(composed, expected);

    let received = child_env(&composed);
    assert_no_daemon_only(&received);
    assert!(!received.contains_key(OsStr::new("GOBBY_S13_ORDINARY")));
    for (key, value) in &expected {
        assert_eq!(
            received.get(key),
            Some(value),
            "{key:?} did not reach the child"
        );
    }
}

#[test]
fn base_env_allow_is_the_per_os_sdk_list() {
    let expected: &[&str] = if cfg!(windows) {
        &[
            "APPDATA",
            "HOMEDRIVE",
            "HOMEPATH",
            "LOCALAPPDATA",
            "PATH",
            "PATHEXT",
            "PROCESSOR_ARCHITECTURE",
            "SYSTEMDRIVE",
            "SYSTEMROOT",
            "TEMP",
            "USERNAME",
            "USERPROFILE",
        ]
    } else {
        &["HOME", "LOGNAME", "PATH", "SHELL", "TERM", "USER"]
    };
    assert_eq!(BASE_ENV_ALLOW, expected);
}

#[test]
fn windows_env_keys_match_without_case() {
    assert_eq!(
        KeyCase::HOST,
        if cfg!(windows) {
            KeyCase::Insensitive
        } else {
            KeyCase::Exact
        }
    );
    let snapshot = env(&[
        ("Path", "snapshot-path"),
        ("home", "snapshot-home"),
        ("Gobby_Agent_Api_Token", "daemon-only-value"),
        ("Other", "other"),
    ]);

    // Selection keeps the snapshot's own spelling.
    let cleared = compose_env_with(
        &snapshot,
        &EnvPolicy::Clear {
            allow: &["PATH", "HOME"],
            overlay: ProviderEnvironment::new(),
        },
        KeyCase::Insensitive,
    );
    assert_eq!(
        cleared,
        env(&[("Path", "snapshot-path"), ("home", "snapshot-home")])
    );

    // Removal and overlay match without case; one variable never appears twice.
    let inherited = compose_env_with(
        &snapshot,
        &EnvPolicy::Inherit {
            remove: &["GOBBY_AGENT_API_TOKEN"],
            overlay: env(&[("PATH", "overlay-path")]),
        },
        KeyCase::Insensitive,
    );
    let paths: Vec<_> = inherited
        .iter()
        .filter(|(key, _)| key.eq_ignore_ascii_case("path"))
        .collect();
    assert_eq!(paths.len(), 1, "PATH appears {} times", paths.len());
    assert_eq!(paths[0].1, "overlay-path");
    assert!(
        !inherited
            .keys()
            .any(|key| key.eq_ignore_ascii_case("GOBBY_AGENT_API_TOKEN"))
    );
    assert_eq!(
        inherited.get(OsStr::new("Other")).map(OsString::as_os_str),
        Some(OsStr::new("other"))
    );

    // A removal wins over an overlay spelled differently.
    let removed = compose_env_with(
        &snapshot,
        &EnvPolicy::Inherit {
            remove: &["database_url"],
            overlay: env(&[("DATABASE_URL", "reintroduced")]),
        },
        KeyCase::Insensitive,
    );
    assert!(
        !removed
            .keys()
            .any(|key| key.eq_ignore_ascii_case("DATABASE_URL"))
    );

    // The exact rule keeps differently cased keys apart.
    let exact = compose_env_with(
        &snapshot,
        &EnvPolicy::Clear {
            allow: &["PATH", "HOME"],
            overlay: ProviderEnvironment::new(),
        },
        KeyCase::Exact,
    );
    assert!(exact.is_empty());

    // On Windows a real child receives one PATH and no token, whatever the spelling.
    #[cfg(windows)]
    {
        let host = compose_env(
            &snapshot,
            &EnvPolicy::Inherit {
                remove: &["GOBBY_AGENT_API_TOKEN"],
                overlay: env(&[("PATH", "overlay-path")]),
            },
        );
        let received = child_env(&host);
        let paths: Vec<_> = received
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case("path"))
            .collect();
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0].1, "overlay-path");
        assert!(
            !received
                .keys()
                .any(|key| key.eq_ignore_ascii_case("GOBBY_AGENT_API_TOKEN"))
        );
    }
}

/// A relative spelling of `target` from this process's working directory, the base
/// `std::path::absolute` resolves a relative `PATH` entry against.
fn relative_to_cwd(target: &Path) -> PathBuf {
    let cwd = std::env::current_dir().expect("working directory");
    let mut relative = PathBuf::new();
    for _ in cwd.components().skip(1) {
        relative.push("..");
    }
    relative.push(
        target
            .strip_prefix(target.ancestors().last().expect("root"))
            .expect("under root"),
    );
    relative
}

fn plant_executable(directory: &Path, name: &str) -> PathBuf {
    let file = directory.join(if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_owned()
    });
    std::fs::write(&file, b"#!/bin/sh\nexit 0\n").expect("plant executable");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755))
            .expect("mark executable");
    }
    file
}

#[test]
fn voice_lookup_refuses_relative_path_entry() {
    let root = tempfile::tempdir().expect("tempdir");
    let decoy_dir = root.path().join("decoy");
    let trusted_dir = root.path().join("trusted");
    let cwd = root.path().join("cwd");
    for directory in [&decoy_dir, &trusted_dir, &cwd] {
        std::fs::create_dir(directory).expect("create directory");
    }
    let decoy = plant_executable(&decoy_dir, "ffmpeg");
    let trusted = plant_executable(&trusted_dir, "ffmpeg");
    let in_cwd = plant_executable(&cwd, "ffmpeg");

    let relative = relative_to_cwd(&decoy_dir);
    assert!(relative.is_relative());
    let path =
        std::env::join_paths([PathBuf::new(), relative, trusted_dir.clone()]).expect("join PATH");
    let program = OsStr::new("ffmpeg");

    // Strict lookup skips the empty and the relative entry and takes the later absolute one.
    assert_eq!(
        resolve_executable(program, &cwd, Some(&path), LookupMode::AbsolutePathOnly),
        Some(trusted.clone().into_os_string())
    );
    // The compatible chooser takes the relative entry the strict rule refuses.
    let compatible = resolve_executable(program, &cwd, Some(&path), LookupMode::Compatible)
        .expect("compatible always answers");
    assert_eq!(
        std::fs::canonicalize(&compatible).expect("compatible choice exists"),
        std::fs::canonicalize(&decoy).expect("decoy exists")
    );

    // Only relative and empty entries: strict finds nothing; it never falls back to the name.
    let only_relative =
        std::env::join_paths([PathBuf::new(), relative_to_cwd(&decoy_dir)]).expect("join PATH");
    assert_eq!(
        resolve_executable(
            program,
            &cwd,
            Some(&only_relative),
            LookupMode::AbsolutePathOnly
        ),
        None
    );
    assert_eq!(
        resolve_executable(program, &cwd, None, LookupMode::AbsolutePathOnly),
        None
    );

    // A name with a directory resolves from cwd under the compatible rule only.
    let dotted = Path::new(".").join(in_cwd.file_name().expect("file name"));
    assert_eq!(
        resolve_executable(
            dotted.as_os_str(),
            &cwd,
            Some(&path),
            LookupMode::Compatible
        ),
        Some(in_cwd.clone().into_os_string())
    );
    assert_eq!(
        resolve_executable(
            dotted.as_os_str(),
            &cwd,
            Some(&path),
            LookupMode::AbsolutePathOnly
        ),
        None
    );

    // An absolute program is taken only when it is an executable file.
    assert_eq!(
        resolve_executable(
            trusted.as_os_str(),
            &cwd,
            None,
            LookupMode::AbsolutePathOnly
        ),
        Some(trusted.clone().into_os_string())
    );
    assert_eq!(
        resolve_executable(
            trusted_dir.join("missing").as_os_str(),
            &cwd,
            None,
            LookupMode::AbsolutePathOnly
        ),
        None
    );

    // The Windows drive-relative rule, checked as a pure rule on every host.
    for entry in ["C:", "c:bin", r"\bin", "/bin"] {
        assert!(
            is_drive_relative(OsStr::new(entry)),
            "{entry} is drive-relative"
        );
    }
    for entry in [r"C:\bin", "C:/bin", r"\\server\share", "bin", ""] {
        assert!(
            !is_drive_relative(OsStr::new(entry)),
            "{entry} is not drive-relative"
        );
    }

    // On Windows a drive-relative entry is skipped for real.
    #[cfg(windows)]
    {
        let drive = cwd.to_str().expect("utf-8 path")[..2].to_owned();
        let drive_relative = format!(
            "{drive}{}",
            decoy_dir.to_str().expect("utf-8 path")[3..].to_owned()
        );
        let path = std::env::join_paths([PathBuf::from(drive_relative), trusted_dir.clone()])
            .expect("join PATH");
        assert_eq!(
            resolve_executable(program, &cwd, Some(&path), LookupMode::AbsolutePathOnly),
            Some(trusted.into_os_string())
        );
    }
}
