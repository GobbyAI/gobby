use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tempfile::TempDir;

use super::super::{
    PreparedAgyProbe, ProbeError, SandboxSnapshot, TurnIdentity, issue_agy_hook_proof,
};
use super::{json, listing};
use crate::hosts::launch::{
    AgyExecutableIdentity, AgyLaunchBinding, SandboxPolicy, hook_environment_hash,
    hook_registration_hash, sandbox_policy_hash,
};

const EXECUTABLE: &str = r#"#!/bin/sh
printf '%s\n' child >> agy-children
if [ "$#" -eq 1 ] && [ "$1" = --version ]; then
  /bin/cat version
  if [ -f replace-at-version ]; then
    exec /bin/sh -c '/bin/cp replacement agy && /usr/bin/touch -r stamp agy'
  fi
  exit
fi
printf 'p\n' >> probes
test "$#" -eq 4 && test "$1" = -p && test "$2" = /hooks &&
test "$3" = --output-format && test "$4" = json || exit 2
./ghook startup
trap './ghook exit' EXIT
test "$GOBBY_HOOKS_DISABLED" = 1 || exit 3
test "$HOME" = "$PWD" && test "$GOBBY_PROJECT_ID" = fixture-project || exit 4
printf '%s\n' "$GOBBY_AGY_LAUNCH_NONCE" > probe-nonce
if [ -f slow ]; then
  /bin/sleep 45 &
  sleep_pid=$!
  printf '%s\n' "$$" "$sleep_pid" > probe-pids
  wait "$sleep_pid"
fi
/bin/cat listing.json
if [ -f change-config-at-probe ]; then
  printf '\n' >> srt.json
fi
if [ -f replace-at-probe ]; then
  exec /bin/sh -c '/bin/cp replacement agy && /usr/bin/touch -r stamp agy'
fi
"#;

const WRAPPER: &str = r#"#!/bin/sh
printf '%s\n' child >> children
test "$1" = "$PWD/srt-install/runner.mjs" || exit 2
shift
test "$1" = --settings && test "$2" = "$PWD/srt.json" && test -f "$2" &&
test "$3" = --violations && test "$5" = -- || exit 2
shift 5
exec "$@"
"#;

const RUNTIME_PACKAGE: &str = "srt-install/node_modules/@anthropic-ai/sandbox-runtime/package.json";
const RUNTIME_DIST: &str = "srt-install/node_modules/@anthropic-ai/sandbox-runtime/dist";

struct Fixture {
    _directory: TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let directory = TempDir::new().expect("fake launch directory");
        let root = directory.path().canonicalize().expect("canonical fixture");
        script(&root.join("agy"), EXECUTABLE);
        fs::File::open(root.join("agy"))
            .expect("fixture executable")
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
            .expect("fixture executable timestamp");
        script(&root.join("srt"), WRAPPER);
        fs::create_dir_all(root.join(RUNTIME_DIST)).expect("fixture package directory");
        fs::write(root.join("srt-install/runner.mjs"), "// fixture runner\n")
            .expect("fixture runner");
        fs::create_dir(root.join("srt-install/node_modules/.bin")).expect("runtime bin directory");
        std::os::unix::fs::symlink(
            "../../runner.mjs",
            root.join("srt-install/node_modules/.bin/srt"),
        )
        .expect("internal runtime symlink");
        fs::write(
            root.join(RUNTIME_PACKAGE),
            r#"{"name":"@anthropic-ai/sandbox-runtime","version":"0.0.79"}"#,
        )
        .expect("fixture package manifest");
        script(
            &root.join("ghook"),
            "#!/bin/sh\nprintf '%s\\n' \"$1\" >> hook-attempts\n\
             test \"$GOBBY_HOOKS_DISABLED\" = 1 || printf '%s\\n' \"$1\" >> hook-ingress\n",
        );
        fs::write(root.join("version"), "1.1.21\n").expect("fixture version");
        let config =
            json!({"filesystem": {"allowWrite": [], "denyWrite": [root.join("srt.json")]}});
        fs::write(root.join("srt.json"), config.to_string()).expect("fixture sandbox");
        let managed = format!(
            "{} --cli agy --type PreToolUse",
            root.join("ghook").display()
        );
        let registration = json!({"gobby": {"PreToolUse": [{
            "matcher": "*",
            "hooks": [{"type": "command", "command": managed, "timeout": 45}],
        }]}});
        fs::write(root.join("hooks.json"), registration.to_string()).expect("fixture registration");
        let mut output = listing();
        output["command"]["data"]["hooks"][0]["source"] = json!(root.join("hooks.json"));
        output["command"]["data"]["hooks"][0]["actions"][0]["command"] = json!(managed);
        fs::write(root.join("listing.json"), output.to_string()).expect("fixture listing");
        Self {
            _directory: directory,
            root,
        }
    }

    fn prepared(&self) -> PreparedAgyProbe {
        let executable = self.root.join("agy");
        let srt_config = self.root.join("srt.json");
        let chat_environment = [
            (
                "GOBBY_AGY_LAUNCH_NONCE".into(),
                "f99899b5-f5d4-462a-93b4-4ed94ba8c648".into(),
            ),
            ("GOBBY_PROJECT_ID".into(), "fixture-project".into()),
            ("HOME".into(), self.root.as_os_str().into()),
        ]
        .into();
        PreparedAgyProbe {
            executable_hash: hash(&executable),
            sandbox_argv: vec![
                self.root.join("srt").into_os_string(),
                self.root.join("srt-install/runner.mjs").into_os_string(),
                "--settings".into(),
                srt_config.as_os_str().into(),
                "--violations".into(),
                self.root.join("violations").into_os_string(),
                "--".into(),
                executable.as_os_str().into(),
            ],
            executable,
            cwd: self.root.clone(),
            target: TurnIdentity {
                session_id: "fixture-session".into(),
                project_id: "fixture-project".into(),
                conversation_id: "fixture-conversation".into(),
            },
            chat_environment,
            slash_commands_enabled: true,
            hook_registration: self.root.join("hooks.json"),
            installed_ghook: self.root.join("ghook"),
            srt_config_hash: hash(&srt_config),
            srt_config,
            sandbox: SandboxSnapshot {
                policy_hash: "fixture".into(),
                policy: SandboxPolicy::Enabled(json!({"write": false})),
            },
            timeout: Duration::from_secs(30),
        }
    }

    fn probe_count(&self) -> usize {
        fs::read_to_string(self.root.join("probes"))
            .map(|output| output.lines().count())
            .unwrap_or(0)
    }

    fn replace_when(&self, marker: &str) {
        let modified = fs::metadata(self.root.join("agy"))
            .expect("fixture metadata")
            .modified()
            .expect("fixture timestamp");
        let stamp = fs::File::create(self.root.join("stamp")).expect("fixture timestamp file");
        stamp.set_modified(modified).expect("preserve timestamp");
        script(
            &self.root.join("replacement"),
            &EXECUTABLE.replace("exit 2", "exit 4"),
        );
        fs::write(self.root.join(marker), "").expect("fixture replacement marker");
    }
}

fn script(path: &Path, contents: &str) {
    fs::write(path, contents).expect("fixture executable");
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("fixture permissions");
}

fn hash(path: &Path) -> [u8; 32] {
    Sha256::digest(fs::read(path).expect("fixture bytes")).into()
}

fn binding(prepared: &PreparedAgyProbe) -> AgyLaunchBinding {
    let metadata = fs::metadata(&prepared.executable).expect("fixture executable identity");
    AgyLaunchBinding {
        provider: "agy".into(),
        target: prepared.target.clone(),
        executable: prepared.executable.clone(),
        executable_identity: AgyExecutableIdentity {
            volume: metadata.dev(),
            file: metadata.ino(),
            size: metadata.len(),
            modified: metadata.modified().expect("fixture timestamp"),
        },
        cwd: prepared.cwd.clone(),
        hook_registration: hook_registration_hash(
            &fs::read(&prepared.hook_registration).expect("fixture registration bytes"),
        ),
        hook_environment: hook_environment_hash(&prepared.chat_environment),
        sandbox_policy: sandbox_policy_hash(&prepared.sandbox),
    }
}

fn protected_files(fixture: &Fixture) -> [PathBuf; 7] {
    [
        fixture.root.join("hooks.json"),
        fixture.root.join("ghook"),
        fixture.root.join("srt.json"),
        fixture.root.join("srt"),
        fixture.root.join("srt-install/runner.mjs"),
        fixture.root.join("agy"),
        fixture.root.join(RUNTIME_PACKAGE),
    ]
}

#[tokio::test]
async fn agy_probe_issues_once_for_the_prepared_profile() {
    let fixture = Fixture::new();
    let prepared = fixture.prepared();
    let expected = binding(&prepared);
    let proof = issue_agy_hook_proof(prepared).await.expect("launch proof");
    assert!(proof.matches(&expected));
    assert_eq!(fixture.probe_count(), 1);
    let nonce = fs::read_to_string(fixture.root.join("probe-nonce")).expect("fake probe nonce");
    assert_eq!(nonce.trim(), "f99899b5-f5d4-462a-93b4-4ed94ba8c648");
}

#[tokio::test]
async fn agy_probe_suppresses_fake_startup_and_exit_hooks_only_in_the_child() {
    let fixture = Fixture::new();
    let prepared = fixture.prepared();
    assert!(
        !prepared
            .chat_environment
            .contains_key(OsStr::new("GOBBY_HOOKS_DISABLED"))
    );
    assert!(issue_agy_hook_proof(prepared).await.is_ok());
    let attempts = fs::read_to_string(fixture.root.join("hook-attempts")).expect("hook attempts");
    assert_eq!(attempts.lines().collect::<Vec<_>>(), ["startup", "exit"]);
    assert!(!fixture.root.join("hook-ingress").exists());
}

#[tokio::test]
async fn agy_probe_preflight_refusals_run_zero_probes() {
    let fixture = Fixture::new();
    let mut disabled = fixture.prepared();
    disabled.slash_commands_enabled = false;
    assert_eq!(
        issue_agy_hook_proof(disabled).await.err(),
        Some(ProbeError::SlashCommandsDisabled)
    );
    for value in ["1", "0", ""] {
        let mut disabled = fixture.prepared();
        disabled
            .chat_environment
            .insert("GOBBY_HOOKS_DISABLED".into(), value.into());
        assert_eq!(
            issue_agy_hook_proof(disabled).await.err(),
            Some(ProbeError::DisabledHookEnvironment)
        );
    }
    let mut missing = fixture.prepared();
    missing.hook_registration = fixture.root.join("missing.json");
    assert_eq!(
        issue_agy_hook_proof(missing).await.err(),
        Some(ProbeError::MissingRegistration)
    );
    let mut wrong_config = fixture.prepared();
    wrong_config.srt_config_hash = [0; 32];
    assert_eq!(
        issue_agy_hook_proof(wrong_config).await.err(),
        Some(ProbeError::UnpinnedSandbox)
    );
    assert_eq!(fixture.probe_count(), 0);
    assert!(!fixture.root.join("children").exists());
    assert!(!fixture.root.join("agy-children").exists());
}

#[tokio::test]
async fn agy_probe_refuses_disabled_or_unwrapped_sandbox_before_spawn() {
    let fixture = Fixture::new();
    let mut disabled = fixture.prepared();
    let mut unwrapped = fixture.prepared();
    disabled.sandbox.policy = SandboxPolicy::Disabled;
    disabled.sandbox_argv = vec![disabled.executable.as_os_str().into()];
    unwrapped.sandbox_argv = vec![unwrapped.executable.as_os_str().into()];
    for prepared in [disabled, unwrapped] {
        assert_eq!(
            issue_agy_hook_proof(prepared).await.err(),
            Some(ProbeError::UnpinnedSandbox)
        );
        assert_eq!(fixture.probe_count(), 0);
        assert!(!fixture.root.join("children").exists());
        assert!(!fixture.root.join("agy-children").exists());
    }
}

#[tokio::test]
async fn agy_probe_refuses_to_send_hooks_to_an_unproven_version() {
    let fixture = Fixture::new();
    fs::write(fixture.root.join("version"), "1.1.22\n").expect("fixture version");
    assert_eq!(
        issue_agy_hook_proof(fixture.prepared()).await.err(),
        Some(ProbeError::UnsupportedVersion)
    );
    assert_eq!(fixture.probe_count(), 0);
}

#[tokio::test]
async fn agy_probe_times_out_without_issuing_proof() {
    let fixture = Fixture::new();
    fs::write(fixture.root.join("slow"), "").expect("fixture timeout");
    let mut prepared = fixture.prepared();
    prepared.timeout = Duration::from_secs(5);
    assert_eq!(
        issue_agy_hook_proof(prepared).await.err(),
        Some(ProbeError::TimedOut)
    );
    assert_eq!(fixture.probe_count(), 1);
    let pids = fs::read_to_string(fixture.root.join("probe-pids")).expect("probe and sleeper PIDs");
    let pids: Vec<_> = pids
        .lines()
        .map(|pid| pid.parse::<u32>().expect("fixture PID").to_string())
        .collect();
    assert_eq!(pids.len(), 2);
    for (index, pid) in pids.into_iter().enumerate() {
        let status = Command::new("/bin/ps")
            .args(["-o", "stat=", "-p", &pid])
            .output()
            .expect("inspect fixture process state");
        let state = String::from_utf8_lossy(&status.stdout);
        assert!(
            state.trim().is_empty() || index == 1 && state.trim_start().starts_with('Z'),
            "fixture process {index} remained in state {state}"
        );
    }
}

#[tokio::test]
async fn agy_probe_refuses_malformed_child_output() {
    let fixture = Fixture::new();
    fs::write(fixture.root.join("listing.json"), b"{").expect("malformed fixture output");
    assert_eq!(
        issue_agy_hook_proof(fixture.prepared()).await.err(),
        Some(ProbeError::InvalidListing)
    );
    assert_eq!(fixture.probe_count(), 1);
}

#[tokio::test]
async fn agy_probe_refuses_changed_executable_bytes_before_probing() {
    let fixture = Fixture::new();
    let prepared = fixture.prepared();
    script(
        &prepared.executable,
        &EXECUTABLE.replace("exit 2", "exit 4"),
    );
    assert_eq!(
        issue_agy_hook_proof(prepared).await.err(),
        Some(ProbeError::ExecutableChanged)
    );
    assert_eq!(fixture.probe_count(), 0);
}

#[tokio::test]
async fn agy_probe_refuses_missing_or_unwitnessed_srt_version() {
    for manifest in [
        None,
        Some(r#"{"name":"@anthropic-ai/sandbox-runtime","version":"0.0.80"}"#),
    ] {
        let fixture = Fixture::new();
        let path = fixture.root.join(RUNTIME_PACKAGE);
        if let Some(manifest) = manifest {
            fs::write(path, manifest).expect("fixture package version");
        } else {
            fs::remove_file(path).expect("remove fixture package manifest");
        }
        assert_eq!(
            issue_agy_hook_proof(fixture.prepared()).await.err(),
            Some(ProbeError::UnpinnedSandbox)
        );
        assert!(!fixture.root.join("children").exists());
        assert_eq!(fixture.probe_count(), 0);
    }
}

#[tokio::test]
async fn agy_probe_refuses_gate_under_implicit_srt_write_grant() {
    let fixture = Fixture::new();
    let mut prepared = fixture.prepared();
    let implicit_grant = fixture.root.join(".npm/_logs");
    fs::create_dir_all(&implicit_grant).expect("default writable subtree");
    let registration = implicit_grant.join("hooks.json");
    fs::rename(&prepared.hook_registration, &registration).expect("move fixture registration");
    prepared.hook_registration = registration;

    assert_eq!(
        issue_agy_hook_proof(prepared).await.err(),
        Some(ProbeError::UnpinnedSandbox)
    );
    assert_eq!(fixture.probe_count(), 0);
}

#[tokio::test]
async fn agy_probe_refuses_writable_gate_files() {
    let fixture = Fixture::new();
    let protected = protected_files(&fixture);
    for writable in &protected {
        let mut prepared = fixture.prepared();
        let deny: Vec<_> = protected.iter().filter(|path| *path != writable).collect();
        let config = json!({"filesystem": {"allowWrite": [&fixture.root], "denyWrite": deny}});
        fs::write(&prepared.srt_config, config.to_string()).expect("fixture sandbox");
        prepared.srt_config_hash = hash(&prepared.srt_config);
        assert_eq!(
            issue_agy_hook_proof(prepared).await.err(),
            Some(ProbeError::UnpinnedSandbox),
            "writable {}",
            writable.display()
        );
        assert_eq!(fixture.probe_count(), 0, "writable {}", writable.display());
    }
}

#[tokio::test]
async fn agy_probe_accepts_denies_under_grant_and_files_outside_grants() {
    for granted in [true, false] {
        let fixture = Fixture::new();
        let mut prepared = fixture.prepared();
        let (allow, deny) = if granted {
            (
                vec![fixture.root.clone()],
                protected_files(&fixture)
                    .into_iter()
                    .chain([fixture.root.join("srt-install")])
                    .collect(),
            )
        } else {
            let grant = fixture.root.join("hooks");
            fs::create_dir(&grant).expect("component prefix grant");
            (vec![grant], Vec::new())
        };
        let config = json!({"filesystem": {"allowWrite": allow, "denyWrite": deny}});
        fs::write(&prepared.srt_config, config.to_string()).expect("fixture sandbox");
        prepared.srt_config_hash = hash(&prepared.srt_config);
        let expected = binding(&prepared);
        let proof = issue_agy_hook_proof(prepared)
            .await
            .expect("protected launch proof");
        assert!(proof.matches(&expected));
        assert_eq!(fixture.probe_count(), 1, "grant present: {granted}");
    }
}

#[tokio::test]
async fn agy_probe_refuses_unreadable_write_arrays() {
    let fixture = Fixture::new();
    for filesystem in [
        json!({"denyWrite": []}),
        json!({"allowWrite": []}),
        json!({"allowWrite": "*", "denyWrite": []}),
        json!({"allowWrite": [], "denyWrite": "*"}),
    ] {
        let mut prepared = fixture.prepared();
        let config = json!({"filesystem": filesystem});
        fs::write(&prepared.srt_config, config.to_string()).expect("fixture sandbox");
        prepared.srt_config_hash = hash(&prepared.srt_config);
        assert_eq!(
            issue_agy_hook_proof(prepared).await.err(),
            Some(ProbeError::UnpinnedSandbox)
        );
        assert_eq!(fixture.probe_count(), 0);
    }
}

#[tokio::test]
async fn agy_probe_refuses_disabled_or_unknown_filesystem_policy() {
    for filesystem in [
        json!({"allowWrite": [], "denyWrite": [], "disabled": true}),
        json!({"allowWrite": [], "denyWrite": [], "disabled": "false"}),
        json!({"allowWrite": [], "denyWrite": [], "unknown": true}),
    ] {
        let fixture = Fixture::new();
        let mut prepared = fixture.prepared();
        let config = json!({"filesystem": filesystem});
        fs::write(&prepared.srt_config, config.to_string()).expect("fixture sandbox");
        prepared.srt_config_hash = hash(&prepared.srt_config);
        assert_eq!(
            issue_agy_hook_proof(prepared).await.err(),
            Some(ProbeError::UnpinnedSandbox)
        );
        assert_eq!(fixture.probe_count(), 0);
    }
}

#[tokio::test]
async fn agy_probe_refuses_unverifiable_grants_and_canonical_aliases() {
    let fixture = Fixture::new();
    let alias = fixture.root.join("alias");
    std::os::unix::fs::symlink(&fixture.root, &alias).expect("grant alias");
    for grant in [
        PathBuf::from("/"),
        PathBuf::from("relative"),
        fixture.root.join("*"),
        alias,
    ] {
        let mut prepared = fixture.prepared();
        let config = json!({"filesystem": {
            "allowWrite": [&grant],
            "denyWrite": [&prepared.srt_config, &prepared.installed_ghook],
        }});
        fs::write(&prepared.srt_config, config.to_string()).expect("fixture sandbox");
        prepared.srt_config_hash = hash(&prepared.srt_config);
        assert_eq!(
            issue_agy_hook_proof(prepared).await.err(),
            Some(ProbeError::UnpinnedSandbox),
            "grant {}",
            grant.display()
        );
        assert_eq!(fixture.probe_count(), 0);
    }
}

fn write_policy(fixture: &Fixture, allow: &[PathBuf], deny: &[PathBuf]) -> PreparedAgyProbe {
    let mut prepared = fixture.prepared();
    let config = json!({"filesystem": {"allowWrite": allow, "denyWrite": deny}});
    fs::write(&prepared.srt_config, config.to_string()).expect("fixture sandbox");
    prepared.srt_config_hash = hash(&prepared.srt_config);
    prepared
}

#[tokio::test]
async fn agy_probe_requires_whole_install_tree_denied_when_grants_overlap() {
    let fixture = Fixture::new();
    let install = fixture.root.join("srt-install");
    let alias = fixture.root.join("install-alias");
    std::os::unix::fs::symlink(&install, &alias).expect("grant alias");
    for grant in [
        fixture.root.clone(),
        fixture.root.join(RUNTIME_DIST),
        alias.join("uncreated"),
        install.join("dist*"),
    ] {
        let prepared = write_policy(&fixture, &[grant], &protected_files(&fixture));
        assert_eq!(
            issue_agy_hook_proof(prepared).await.err(),
            Some(ProbeError::UnpinnedSandbox)
        );
        assert_eq!(fixture.probe_count(), 0);
    }
}

#[tokio::test]
async fn agy_probe_refuses_runtime_symlink_outside_install_tree() {
    let fixture = Fixture::new();
    let outside = fixture.root.join("outside.mjs");
    fs::write(&outside, "// outside runtime code\n").expect("fixture file");
    std::os::unix::fs::symlink(&outside, fixture.root.join(RUNTIME_DIST).join("link.mjs"))
        .expect("escaping runtime symlink");
    assert_eq!(
        issue_agy_hook_proof(fixture.prepared()).await.err(),
        Some(ProbeError::UnpinnedSandbox)
    );
    assert_eq!(fixture.probe_count(), 0);
}

#[tokio::test]
async fn agy_probe_accepts_missing_grant_and_ignores_ineffective_denies() {
    let fixture = Fixture::new();
    let alias = fixture.root.join("registration-alias");
    std::os::unix::fs::symlink(fixture.root.join("hooks.json"), &alias).expect("deny alias");
    let prepared = write_policy(
        &fixture,
        &[
            fixture.root.join("cache/missing"),
            fixture.root.join("cache/*.log"),
        ],
        &[
            alias,
            fixture.root.join("missing-deny"),
            fixture.root.join("cache/*.txt"),
        ],
    );
    assert!(issue_agy_hook_proof(prepared).await.is_ok());
    assert_eq!(fixture.probe_count(), 1);
}

#[tokio::test]
async fn agy_probe_does_not_credit_alias_deny_for_writable_gate() {
    let fixture = Fixture::new();
    let alias = fixture.root.join("registration-alias");
    let registration = fixture.root.join("hooks.json");
    std::os::unix::fs::symlink(&registration, &alias).expect("deny alias");
    let prepared = write_policy(&fixture, &[registration], &[alias]);
    assert_eq!(
        issue_agy_hook_proof(prepared).await.err(),
        Some(ProbeError::UnpinnedSandbox)
    );
    assert_eq!(fixture.probe_count(), 0);
}

#[tokio::test]
async fn agy_probe_refuses_srt_config_changed_during_probe() {
    let fixture = Fixture::new();
    let prepared = fixture.prepared();
    let config_path = prepared.srt_config.clone();
    let pinned_hash = prepared.srt_config_hash;
    fs::write(fixture.root.join("change-config-at-probe"), "").expect("config change marker");

    assert_eq!(
        issue_agy_hook_proof(prepared).await.err(),
        Some(ProbeError::UnpinnedSandbox)
    );
    assert_eq!(fixture.probe_count(), 1);
    assert_ne!(hash(&config_path), pinned_hash);
}

#[tokio::test]
async fn agy_probe_rechecks_executable_content_on_both_sides_of_the_probe() {
    for (marker, expected_probes) in [("replace-at-version", 0), ("replace-at-probe", 1)] {
        let fixture = Fixture::new();
        let prepared = fixture.prepared();
        let metadata = fs::metadata(&prepared.executable).expect("original identity");
        fixture.replace_when(marker);
        assert_eq!(
            issue_agy_hook_proof(prepared).await.err(),
            Some(ProbeError::ExecutableChanged),
            "{marker}"
        );
        assert_eq!(fixture.probe_count(), expected_probes, "{marker}");
        let after = fs::metadata(fixture.root.join("agy")).expect("final identity");
        assert_eq!(after.len(), metadata.len());
        assert_eq!(after.ino(), metadata.ino());
        assert_eq!(
            after.modified().expect("final timestamp"),
            metadata.modified().expect("original timestamp")
        );
    }
}

#[tokio::test]
async fn agy_proof_rejects_another_launch_of_the_same_session() {
    let fixture = Fixture::new();
    let prepared = fixture.prepared();
    let mut next_binding = binding(&prepared);
    let mut next_environment = prepared.chat_environment.clone();
    next_environment.insert(
        "GOBBY_AGY_LAUNCH_NONCE".into(),
        "f7ac9ad7-edd8-4dd0-9f7f-986584539509".into(),
    );
    next_binding.hook_environment = hook_environment_hash(&next_environment);
    let proof = issue_agy_hook_proof(prepared)
        .await
        .expect("first launch proof");
    assert!(!proof.matches(&next_binding));
}
