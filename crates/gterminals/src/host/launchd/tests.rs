use std::ffi::OsString;
use std::future::Future;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use super::*;
use crate::host::{EpochAuthority, EpochBinding, HostFailure, HostOptions, HostSupervisor};

/// Shared with the Python suite: the same literal path gives the same label.
const VECTOR_PATH: &str = "/Users/example/.gobby";
const VECTOR_LABEL: &str = "com.gobby.gterm.dec92b24c657";
const SENTINEL_NAME: &str = "GOBBY_TEST_LAUNCHD_SECRET_NAME";
const SENTINEL_VALUE: &str = "sentinel-value-9f3e";

fn uid() -> u32 {
    rustix::process::getuid().as_raw()
}

#[derive(Debug, Clone)]
struct Snapshot {
    mode: u32,
    xml: String,
}

#[derive(Debug, Default)]
struct FakeState {
    loaded: bool,
    pid: Option<u32>,
    last_exit_status: i32,
    bootstrap_status: i32,
    bootstrap_stderr: String,
    timeout_on: Option<&'static str>,
    calls: Vec<Vec<String>>,
    snapshots: Vec<Snapshot>,
}

/// Answers launchctl argv from in-memory state; never runs a process.
#[derive(Debug, Default)]
struct FakeLaunchctl(Mutex<FakeState>);

impl FakeLaunchctl {
    fn with(update: impl FnOnce(&mut FakeState)) -> Self {
        let fake = Self::default();
        update(&mut fake.0.lock().unwrap());
        fake
    }

    fn calls(&self) -> Vec<Vec<String>> {
        self.0.lock().unwrap().calls.clone()
    }

    fn verbs(&self) -> Vec<String> {
        self.calls()
            .into_iter()
            .map(|call| call[1].clone())
            .collect()
    }

    fn snapshots(&self) -> Vec<Snapshot> {
        self.0.lock().unwrap().snapshots.clone()
    }
}

impl Launchctl for FakeLaunchctl {
    fn run(&self, argv: &[OsString]) -> std::io::Result<LaunchctlOutput> {
        let args: Vec<String> = argv
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let mut state = self.0.lock().unwrap();
        state.calls.push(args.clone());
        let verb = args[1].as_str();
        if state.timeout_on == Some(verb) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "fake launchctl timeout",
            ));
        }
        let ok = |stdout: String| LaunchctlOutput {
            status: 0,
            stdout,
            stderr: String::new(),
        };
        match verb {
            "list" => {
                let label = &args[2];
                if !state.loaded {
                    return Ok(LaunchctlOutput {
                        status: NOT_FOUND_EXIT,
                        stdout: String::new(),
                        stderr: format!("Could not find service \"{label}\" in domain for port\n"),
                    });
                }
                // Modeled on real `launchctl list <label>` output.
                let pid = state
                    .pid
                    .map(|pid| format!("\t\"PID\" = {pid};\n"))
                    .unwrap_or_default();
                Ok(ok(format!(
                    "{{\n\t\"LimitLoadToSessionType\" = \"Aqua\";\n\t\"Label\" = \"{label}\";\n\
                     \t\"OnDemand\" = true;\n\t\"LastExitStatus\" = {};\n{pid}\
                     \t\"Program\" = \"/example/bin/gterm\";\n}};\n",
                    state.last_exit_status
                )))
            }
            "bootstrap" => {
                let path = PathBuf::from(&args[3]);
                let mode = std::fs::symlink_metadata(&path)?.permissions().mode() & 0o7777;
                let xml = std::fs::read_to_string(&path)?;
                state.snapshots.push(Snapshot { mode, xml });
                if state.bootstrap_status != 0 {
                    return Ok(LaunchctlOutput {
                        status: state.bootstrap_status,
                        stdout: String::new(),
                        stderr: state.bootstrap_stderr.clone(),
                    });
                }
                state.loaded = true;
                state.pid = Some(4242);
                Ok(ok(String::new()))
            }
            "bootout" => {
                state.loaded = false;
                state.pid = None;
                Ok(ok(String::new()))
            }
            other => panic!("unexpected launchctl verb {other}"),
        }
    }
}

fn spec_parts(socket_dir: &Path) -> (Vec<OsString>, Vec<(OsString, OsString)>, PathBuf) {
    let log = socket_dir.join("logs").join("gterm.log");
    let argv = vec![
        OsString::from("/example/bin/gterm"),
        OsString::from("host"),
        OsString::from("--socket-dir"),
        socket_dir.as_os_str().to_owned(),
    ];
    let env = vec![
        (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
        (
            OsString::from("GTERM_LOG_FILE"),
            log.clone().into_os_string(),
        ),
    ];
    (argv, env, log)
}

fn launch_with(
    socket_dir: &Path,
    fake: &FakeLaunchctl,
    env: Option<Vec<(OsString, OsString)>>,
) -> Result<String, LaunchdError> {
    let (argv, default_env, log) = spec_parts(socket_dir);
    let env = env.unwrap_or(default_env);
    launch(
        fake,
        uid(),
        &JobSpec {
            socket_dir,
            argv: &argv,
            env: &env,
            log_path: &log,
            cwd: socket_dir,
        },
    )
}

fn plists(socket_dir: &Path) -> Vec<PathBuf> {
    match std::fs::read_dir(socket_dir.join(LAUNCHD_DIR_NAME)) {
        Ok(entries) => entries.map(|entry| entry.unwrap().path()).collect(),
        Err(_) => Vec::new(),
    }
}

// --- label ----------------------------------------------------------------

#[test]
fn label_vector_matches_python_suite() {
    assert_eq!(label_for_resolved(VECTOR_PATH), VECTOR_LABEL);
    assert!(VECTOR_LABEL.starts_with(&format!("{LABEL_PREFIX}.")));
}

#[test]
fn job_label_resolves_symlinks_and_differs_per_directory() {
    let root = tempfile::tempdir().unwrap();
    let real = root.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let link = root.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let other = root.path().join("other");
    std::fs::create_dir(&other).unwrap();

    let resolved = std::fs::canonicalize(&real).unwrap();
    assert_eq!(
        job_label(&real).unwrap(),
        label_for_resolved(resolved.to_str().unwrap())
    );
    assert_eq!(job_label(&link).unwrap(), job_label(&real).unwrap());
    assert_ne!(job_label(&other).unwrap(), job_label(&real).unwrap());
}

// --- plist serialization ----------------------------------------------------

#[test]
fn plist_carries_fixed_keys_and_exact_environment() {
    let argv = [OsString::from("/example/bin/gterm"), OsString::from("host")];
    let env = [
        (OsString::from("PATH"), OsString::from("/usr/bin")),
        (
            OsString::from("GTERM_LOG_FILE"),
            OsString::from("/x/gterm.log"),
        ),
    ];
    let xml = plist_xml(
        VECTOR_LABEL,
        &JobSpec {
            socket_dir: Path::new("/x"),
            argv: &argv,
            env: &env,
            log_path: Path::new("/x/gterm.log"),
            cwd: Path::new("/work"),
        },
    )
    .unwrap();
    let expected = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n\
         \t<key>Label</key>\n\t<string>{VECTOR_LABEL}</string>\n\
         \t<key>ProgramArguments</key>\n\t<array>\n\
         \t\t<string>/example/bin/gterm</string>\n\t\t<string>host</string>\n\t</array>\n\
         \t<key>EnvironmentVariables</key>\n\t<dict>\n\
         \t\t<key>PATH</key>\n\t\t<string>/usr/bin</string>\n\
         \t\t<key>GTERM_LOG_FILE</key>\n\t\t<string>/x/gterm.log</string>\n\t</dict>\n\
         \t<key>WorkingDirectory</key>\n\t<string>/work</string>\n\
         \t<key>StandardOutPath</key>\n\t<string>/x/gterm.log</string>\n\
         \t<key>StandardErrorPath</key>\n\t<string>/x/gterm.log</string>\n\
         \t<key>RunAtLoad</key>\n\t<true/>\n\
         \t<key>KeepAlive</key>\n\t<false/>\n\
         \t<key>ProcessType</key>\n\t<string>Interactive</string>\n\
         \t<key>AbandonProcessGroup</key>\n\t<true/>\n\
         </dict>\n</plist>\n"
    );
    assert_eq!(String::from_utf8(xml).unwrap(), expected);
}

#[test]
fn plist_escapes_markup_characters() {
    let argv = [OsString::from("a&b<c>d\"e'f")];
    let env = [(OsString::from("K"), OsString::from("a&b<c>d\"e'f"))];
    let xml = plist_xml(
        VECTOR_LABEL,
        &JobSpec {
            socket_dir: Path::new("/x"),
            argv: &argv,
            env: &env,
            log_path: Path::new("/x/gterm.log"),
            cwd: Path::new("/x"),
        },
    )
    .unwrap();
    let xml = String::from_utf8(xml).unwrap();
    assert!(xml.contains("<string>a&amp;b&lt;c&gt;d&quot;e&apos;f</string>"));
    assert!(!xml.contains("a&b<c>"));
}

#[test]
fn plist_refuses_xml_forbidden_characters() {
    type Case = (Vec<OsString>, Vec<(OsString, OsString)>);
    let cases: Vec<Case> = vec![
        (
            vec![OsString::from("g")],
            vec![(OsString::from("K"), OsString::from("bad\u{1}value"))],
        ),
        (
            vec![OsString::from("g")],
            vec![(OsString::from("BAD\u{2}KEY"), OsString::from("v"))],
        ),
        (
            vec![OsString::from("g")],
            vec![(
                OsString::from("K"),
                OsString::from_vec(b"bad\xffvalue".to_vec()),
            )],
        ),
        (
            vec![OsString::from("arg\u{1b}escape")],
            vec![(OsString::from("K"), OsString::from("v"))],
        ),
    ];
    for (argv, env) in cases {
        let error = plist_xml(
            VECTOR_LABEL,
            &JobSpec {
                socket_dir: Path::new("/x"),
                argv: &argv,
                env: &env,
                log_path: Path::new("/x/gterm.log"),
                cwd: Path::new("/x"),
            },
        )
        .unwrap_err();
        assert_eq!(error, LaunchdError::Refused(Refusal::ForbiddenCharacter));
        assert!(!error.to_string().contains("bad"));
        assert!(!error.to_string().contains("BAD"));
    }
}

// --- directory and file -------------------------------------------------------

#[test]
fn prepare_dir_creates_owner_only_directory() {
    let root = tempfile::tempdir().unwrap();
    let dir = prepare_dir(root.path(), uid()).unwrap();
    assert_eq!(dir, root.path().join(LAUNCHD_DIR_NAME));
    let meta = std::fs::symlink_metadata(&dir).unwrap();
    assert!(meta.is_dir());
    assert_eq!(meta.permissions().mode() & 0o7777, 0o700);
}

#[test]
fn prepare_dir_refuses_loose_mode_symlink_and_foreign_owner() {
    let loose = tempfile::tempdir().unwrap();
    let dir = loose.path().join(LAUNCHD_DIR_NAME);
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        prepare_dir(loose.path(), uid()),
        Err(LaunchdError::Refused(Refusal::UnsafeDirectory))
    );

    let linked = tempfile::tempdir().unwrap();
    let target = linked.path().join("elsewhere");
    std::fs::create_dir(&target).unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::os::unix::fs::symlink(&target, linked.path().join(LAUNCHD_DIR_NAME)).unwrap();
    assert_eq!(
        prepare_dir(linked.path(), uid()),
        Err(LaunchdError::Refused(Refusal::UnsafeDirectory))
    );

    let foreign = tempfile::tempdir().unwrap();
    prepare_dir(foreign.path(), uid()).unwrap();
    assert_eq!(
        prepare_dir(foreign.path(), uid() + 1),
        Err(LaunchdError::Refused(Refusal::UnsafeDirectory))
    );
}

#[test]
fn write_plist_creates_owner_only_file_by_fixed_name() {
    let root = tempfile::tempdir().unwrap();
    let dir = prepare_dir(root.path(), uid()).unwrap();
    let path = write_plist(&dir, VECTOR_LABEL, b"<plist/>").unwrap();
    assert_eq!(path, dir.join(format!("{VECTOR_LABEL}.plist")));
    let meta = std::fs::symlink_metadata(&path).unwrap();
    assert_eq!(meta.permissions().mode() & 0o7777, 0o600);
    assert_eq!(meta.uid(), uid());
    assert_eq!(std::fs::read(&path).unwrap(), b"<plist/>");
}

#[test]
fn write_plist_refuses_existing_file_and_never_follows_a_symlink() {
    let root = tempfile::tempdir().unwrap();
    let dir = prepare_dir(root.path(), uid()).unwrap();
    let existing = dir.join(format!("{VECTOR_LABEL}.plist"));
    std::fs::write(&existing, b"prior").unwrap();
    assert_eq!(
        write_plist(&dir, VECTOR_LABEL, b"<plist/>"),
        Err(LaunchdError::Refused(Refusal::PlistExists))
    );
    assert_eq!(std::fs::read(&existing).unwrap(), b"prior");

    std::fs::remove_file(&existing).unwrap();
    let victim = root.path().join("victim");
    std::fs::write(&victim, b"untouched").unwrap();
    std::os::unix::fs::symlink(&victim, &existing).unwrap();
    assert!(write_plist(&dir, VECTOR_LABEL, b"<plist/>").is_err());
    assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");
}

// --- launchd record -------------------------------------------------------------

#[test]
fn job_state_reads_launchd_record() {
    let running = FakeLaunchctl::with(|state| {
        state.loaded = true;
        state.pid = Some(58219);
    });
    assert_eq!(
        job_state(&running, VECTOR_LABEL).unwrap(),
        JobState {
            loaded: true,
            pid: Some(58219),
            last_exit_status: Some(0)
        }
    );
    assert_eq!(
        running.calls(),
        vec![vec![
            LAUNCHCTL.to_owned(),
            "list".to_owned(),
            VECTOR_LABEL.to_owned()
        ]]
    );

    let stopped = FakeLaunchctl::with(|state| {
        state.loaded = true;
        state.last_exit_status = 9;
    });
    assert_eq!(
        job_state(&stopped, VECTOR_LABEL).unwrap(),
        JobState {
            loaded: true,
            pid: None,
            last_exit_status: Some(9)
        }
    );

    let absent = FakeLaunchctl::default();
    assert!(!job_state(&absent, VECTOR_LABEL).unwrap().loaded);
}

// --- launch flow -----------------------------------------------------------------

#[test]
fn launch_bootstraps_in_gui_domain_and_deletes_plist() {
    let root = tempfile::tempdir().unwrap();
    let fake = FakeLaunchctl::default();
    let label = launch_with(root.path(), &fake, None).unwrap();

    assert_eq!(label, job_label(root.path()).unwrap());
    let plist = root
        .path()
        .join(LAUNCHD_DIR_NAME)
        .join(format!("{label}.plist"));
    assert_eq!(
        fake.calls(),
        vec![
            vec![LAUNCHCTL.to_owned(), "list".to_owned(), label.clone()],
            vec![
                LAUNCHCTL.to_owned(),
                "bootstrap".to_owned(),
                format!("gui/{}", uid()),
                plist.to_string_lossy().into_owned(),
            ],
        ]
    );
    let snapshot = &fake.snapshots()[0];
    assert_eq!(snapshot.mode, 0o600);
    assert!(snapshot.xml.contains(&format!("<string>{label}</string>")));
    assert!(plists(root.path()).is_empty());
}

#[test]
fn launch_boots_out_a_loaded_label_with_no_host() {
    let root = tempfile::tempdir().unwrap();
    let fake = FakeLaunchctl::with(|state| {
        state.loaded = true;
        state.last_exit_status = 1;
    });
    let label = launch_with(root.path(), &fake, None).unwrap();
    assert_eq!(fake.verbs(), ["list", "bootout", "bootstrap"]);
    assert_eq!(
        fake.calls()[1],
        vec![
            LAUNCHCTL.to_owned(),
            "bootout".to_owned(),
            format!("gui/{}/{label}", uid())
        ]
    );
}

#[test]
fn launch_never_touches_a_running_host() {
    let root = tempfile::tempdir().unwrap();
    let fake = FakeLaunchctl::with(|state| {
        state.loaded = true;
        state.pid = Some(777);
    });
    let error = launch_with(root.path(), &fake, None).unwrap_err();
    assert_eq!(error, LaunchdError::HostRunning);
    assert!(!error.falls_back());
    assert_eq!(fake.verbs(), ["list"]);
    assert!(plists(root.path()).is_empty());
}

#[test]
fn launch_bootstrap_failure_deletes_plist_and_bounds_stderr() {
    let root = tempfile::tempdir().unwrap();
    let fake = FakeLaunchctl::with(|state| {
        state.bootstrap_status = 5;
        state.bootstrap_stderr = "\u{1b}[31mInput/output error".repeat(50);
    });
    let (_, mut env, _) = spec_parts(root.path());
    env.push((
        OsString::from(SENTINEL_NAME),
        OsString::from(SENTINEL_VALUE),
    ));
    let error = launch_with(root.path(), &fake, Some(env)).unwrap_err();

    assert_eq!(error.kind(), "bootstrap_failed");
    assert!(error.falls_back());
    let message = error.to_string();
    assert!(!message.contains('\u{1b}'));
    assert!(message.chars().count() <= "bootstrap_failed: ".len() + STDERR_EXCERPT_CHARS + 16);
    assert!(!message.contains(SENTINEL_NAME));
    assert!(!message.contains(SENTINEL_VALUE));
    assert!(!message.contains(LAUNCHCTL));
    assert!(plists(root.path()).is_empty());
}

#[test]
fn launchctl_timeout_is_a_failed_call() {
    for verb in ["list", "bootstrap"] {
        let root = tempfile::tempdir().unwrap();
        let fake = FakeLaunchctl::with(|state| state.timeout_on = Some(verb));
        let error = launch_with(root.path(), &fake, None).unwrap_err();
        assert!(error.falls_back(), "{verb} timeout falls back");
        assert!(
            plists(root.path()).is_empty(),
            "{verb} timeout leaves no plist"
        );
    }
}

#[test]
fn launch_sweeps_a_stale_plist_before_writing() {
    let root = tempfile::tempdir().unwrap();
    let dir = prepare_dir(root.path(), uid()).unwrap();
    let label = job_label(root.path()).unwrap();
    std::fs::write(dir.join(format!("{label}.plist")), "stale").unwrap();
    let fake = FakeLaunchctl::default();
    launch_with(root.path(), &fake, None).unwrap();

    assert!(fake.snapshots()[0].xml.contains(&label));
    assert!(plists(root.path()).is_empty());
}

#[test]
fn refused_directory_is_never_swept_or_followed() {
    let root = tempfile::tempdir().unwrap();
    let elsewhere = root.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket_dir = root.path().join("sock");
    std::fs::create_dir(&socket_dir).unwrap();
    let planted = elsewhere.join(format!("{}.plist", job_label(&socket_dir).unwrap()));
    std::fs::write(&planted, "planted").unwrap();
    std::os::unix::fs::symlink(&elsewhere, socket_dir.join(LAUNCHD_DIR_NAME)).unwrap();
    let fake = FakeLaunchctl::default();

    let error = launch_with(&socket_dir, &fake, None).unwrap_err();
    assert_eq!(error, LaunchdError::Refused(Refusal::UnsafeDirectory));
    assert_eq!(std::fs::read_to_string(&planted).unwrap(), "planted");
    assert!(
        !fake
            .verbs()
            .iter()
            .any(|verb| verb == "bootstrap" || verb == "bootout")
    );
}

#[test]
fn forbidden_character_refuses_before_anything_is_written() {
    let root = tempfile::tempdir().unwrap();
    let fake = FakeLaunchctl::default();
    let env = vec![(OsString::from("K"), OsString::from("bad\u{1}"))];
    let error = launch_with(root.path(), &fake, Some(env)).unwrap_err();
    assert_eq!(error, LaunchdError::Refused(Refusal::ForbiddenCharacter));
    assert!(error.falls_back());
    assert!(plists(root.path()).is_empty());
    assert!(!fake.verbs().iter().any(|verb| verb == "bootstrap"));
}

#[test]
fn bootout_exited_only_without_a_running_host() {
    let running = FakeLaunchctl::with(|state| {
        state.loaded = true;
        state.pid = Some(777);
    });
    assert!(!bootout_exited(&running, uid(), VECTOR_LABEL).unwrap());
    assert_eq!(running.verbs(), ["list"]);

    let exited = FakeLaunchctl::with(|state| state.loaded = true);
    assert!(bootout_exited(&exited, uid(), VECTOR_LABEL).unwrap());
    assert_eq!(
        exited.calls().last().unwrap(),
        &vec![
            LAUNCHCTL.to_owned(),
            "bootout".to_owned(),
            format!("gui/{}/{VECTOR_LABEL}", uid())
        ]
    );

    let absent = FakeLaunchctl::default();
    assert!(!bootout_exited(&absent, uid(), VECTOR_LABEL).unwrap());
    assert_eq!(absent.verbs(), ["list"]);
}

// --- the job's argv and environment ---------------------------------------------

#[test]
fn host_argv_matches_the_plain_spawn() {
    let options = HostOptions {
        socket_dir: PathBuf::from("/x/sockets"),
        binary_path: PathBuf::from("/x/bin/gterm"),
        spawn_args: vec!["fixture-extra".to_owned()],
        ..HostOptions::default()
    };
    assert_eq!(
        host_argv(&options),
        [
            "/x/bin/gterm",
            "host",
            "--socket-dir",
            "/x/sockets",
            "fixture-extra"
        ]
        .map(OsString::from)
    );
}

#[test]
fn host_environment_is_todays_minus_the_supervisor_descriptor() {
    for with_home in [false, true] {
        let options = HostOptions {
            socket_dir: PathBuf::from("/x/sockets"),
            gobby_home: with_home.then(|| PathBuf::from("/x/home")),
            ..HostOptions::default()
        };
        let base = [
            ("PATH", "/usr/bin"),
            (SENTINEL_NAME, SENTINEL_VALUE),
            ("GOBBY_SUPERVISOR_FD", "17"),
            ("GOBBY_PANE_ID", "launching-seat"),
            ("GOBBY_PANE_REF", "launching-seat-ref"),
        ]
        .map(|(key, value)| (OsString::from(key), OsString::from(value)));
        let mut environment = host_environment(base, &options);
        environment.sort();
        let mut expected = vec![
            ("PATH", "/usr/bin".to_owned()),
            (SENTINEL_NAME, SENTINEL_VALUE.to_owned()),
            ("GTERM_LOG_FILE", "/x/sockets/logs/gterm.log".to_owned()),
        ];
        if with_home {
            expected.push(("GOBBY_HOME", "/x/home".to_owned()));
        }
        let mut expected: Vec<_> = expected
            .into_iter()
            .map(|(key, value)| (OsString::from(key), OsString::from(value)))
            .collect();
        expected.sort();
        assert_eq!(environment, expected);
    }
}

// --- selection ---------------------------------------------------------------------

#[test]
fn default_options_keep_the_plain_spawn() {
    assert!(HostOptions::default().launchctl.is_none());
}

#[test]
fn platform_launchctl_is_macos_only() {
    assert_eq!(
        platform_launchctl().is_some(),
        cfg!(target_os = "macos"),
        "the daemon selects launchd on macOS and nowhere else"
    );
}

// --- supervisor wiring ---------------------------------------------------------------

struct NoBindings;

impl EpochAuthority for NoBindings {
    fn bindings<'a>(
        &'a self,
        _epoch: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<EpochBinding>, HostFailure>> + Send + 'a>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// A host fixture that records that the plain spawn ran it, then exits.
fn plain_spawn_marker(root: &Path) -> (PathBuf, PathBuf) {
    let marker = root.join("plain-spawn-ran");
    let binary = root.join("gterm-fixture");
    std::fs::write(&binary, format!("#!/bin/sh\n: > '{}'\n", marker.display())).unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
    (binary, marker)
}

async fn start_with(fake: Arc<FakeLaunchctl>) -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let (binary_path, marker) = plain_spawn_marker(root.path());
    let launchctl: Arc<dyn Launchctl> = fake;
    let supervisor = HostSupervisor::new(
        HostOptions {
            socket_dir: root.path().join("sockets"),
            binary_path,
            machine_id: uuid::Uuid::new_v4().to_string(),
            launchctl: Some(launchctl),
            ..HostOptions::default()
        },
        Arc::new(NoBindings),
    );
    let _ = supervisor.start().await;
    supervisor.stop().await;
    (root, marker)
}

#[tokio::test]
async fn supervisor_starts_the_host_as_a_launchd_job() {
    let fake = Arc::new(FakeLaunchctl::default());
    let (_root, marker) = start_with(Arc::clone(&fake)).await;
    assert!(fake.verbs().iter().any(|verb| verb == "bootstrap"));
    assert!(!marker.exists(), "the plain spawn must not run");
}

#[tokio::test]
async fn supervisor_falls_back_to_the_plain_spawn_when_bootstrap_fails() {
    let fake = Arc::new(FakeLaunchctl::with(|state| state.bootstrap_status = 5));
    let (_root, marker) = start_with(Arc::clone(&fake)).await;
    assert!(fake.verbs().iter().any(|verb| verb == "bootstrap"));
    assert!(marker.exists(), "a failed bootstrap takes the plain spawn");
}

#[tokio::test]
async fn supervisor_never_starts_a_second_host_past_a_running_job() {
    let fake = Arc::new(FakeLaunchctl::with(|state| {
        state.loaded = true;
        state.pid = Some(777);
    }));
    let (_root, marker) = start_with(Arc::clone(&fake)).await;
    assert!(!fake.verbs().is_empty(), "launchd's record is read");
    assert!(
        fake.verbs().iter().all(|verb| verb == "list"),
        "no bootstrap and no bootout"
    );
    assert!(!marker.exists(), "no plain spawn past a running job");
}

// --- post-cutover proof ----------------------------------------------------------------

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod responsibility {
    unsafe extern "C" {
        // libquarantine/responsibility SPI, present in libSystem on macOS.
        fn responsibility_get_pid_responsible_for_pid(pid: libc::pid_t) -> libc::pid_t;
    }

    pub(super) fn responsible_for(pid: u32) -> u32 {
        // SAFETY: the call reads kernel bookkeeping for `pid` and takes no pointers.
        let responsible = unsafe { responsibility_get_pid_responsible_for_pid(pid as libc::pid_t) };
        responsible as u32
    }
}

/// Observation only: run by hand after the cutover that ships the launchd host.
/// Every direct child of the live host must name the host as its responsible
/// process. It reads the pidfile under GOBBY_HOME and spawns or signals nothing.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "post-cutover proof: needs a live host started as a launchd job"]
fn live_host_children_are_attributed_to_the_host() {
    let home = std::env::var_os("GOBBY_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap()).join(".gobby"));
    let host: u32 = std::fs::read_to_string(home.join("gterm.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let children = std::process::Command::new("/usr/bin/pgrep")
        .arg("-P")
        .arg(host.to_string())
        .output()
        .unwrap();
    let children: Vec<u32> = String::from_utf8(children.stdout)
        .unwrap()
        .lines()
        .map(|line| line.trim().parse().unwrap())
        .collect();
    assert!(!children.is_empty(), "the live host has panes to observe");
    for child in children {
        assert_eq!(
            responsibility::responsible_for(child),
            host,
            "pane process {child} is attributed to the host"
        );
    }
}

// --- the enabling key (supplemental RED) -------------------------------------------

#[test]
fn launchctl_from_config_is_off_unless_the_key_is_true() {
    assert!(launchctl_from_config(None).unwrap().is_none());
    assert!(
        launchctl_from_config(Some(&serde_json::Value::Bool(false)))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        launchctl_from_config(Some(&serde_json::Value::Bool(true)))
            .unwrap()
            .is_some(),
        cfg!(target_os = "macos")
    );
}

#[test]
fn launchctl_from_config_refuses_a_non_boolean_value() {
    assert!(launchctl_from_config(Some(&serde_json::json!("yes"))).is_err());
    assert!(launchctl_from_config(Some(&serde_json::Value::Null)).is_err());
}

// --- directory fd and sweep (supplemental RED) -------------------------------------

fn symlinked_dir(root: &Path) -> (PathBuf, PathBuf) {
    let target = root.join("elsewhere");
    std::fs::create_dir(&target).unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
    let swapped = root.join(LAUNCHD_DIR_NAME);
    std::os::unix::fs::symlink(&target, &swapped).unwrap();
    (swapped, target)
}

#[test]
fn write_plist_refuses_a_symlinked_directory() {
    let root = tempfile::tempdir().unwrap();
    let (swapped, target) = symlinked_dir(root.path());
    assert_eq!(
        write_plist(&swapped, VECTOR_LABEL, b"<plist/>"),
        Err(LaunchdError::Refused(Refusal::UnsafeDirectory))
    );
    assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
}

#[test]
fn sweep_plist_refuses_a_symlinked_directory() {
    let root = tempfile::tempdir().unwrap();
    let (swapped, target) = symlinked_dir(root.path());
    let planted = target.join(format!("{VECTOR_LABEL}.plist"));
    std::fs::write(&planted, b"planted").unwrap();
    assert_eq!(
        sweep_plist(&swapped, VECTOR_LABEL),
        Err(LaunchdError::Refused(Refusal::UnsafeDirectory))
    );
    assert_eq!(std::fs::read(&planted).unwrap(), b"planted");
}

/// A real directory swapped in after the path check: open succeeds, so only
/// the descriptor check refuses it.
fn loose_dir(root: &Path) -> PathBuf {
    let dir = root.join(LAUNCHD_DIR_NAME);
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    dir
}

#[test]
fn write_plist_refuses_a_swapped_loose_directory() {
    let root = tempfile::tempdir().unwrap();
    let dir = loose_dir(root.path());
    assert_eq!(
        write_plist(&dir, VECTOR_LABEL, b"<plist/>"),
        Err(LaunchdError::Refused(Refusal::UnsafeDirectory))
    );
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
}

#[test]
fn sweep_plist_refuses_a_swapped_loose_directory() {
    let root = tempfile::tempdir().unwrap();
    let dir = loose_dir(root.path());
    let planted = dir.join(format!("{VECTOR_LABEL}.plist"));
    std::fs::write(&planted, b"planted").unwrap();
    assert_eq!(
        sweep_plist(&dir, VECTOR_LABEL),
        Err(LaunchdError::Refused(Refusal::UnsafeDirectory))
    );
    assert_eq!(std::fs::read(&planted).unwrap(), b"planted");
}

#[test]
fn sweep_plist_removes_the_file_and_tolerates_its_absence() {
    let root = tempfile::tempdir().unwrap();
    let dir = prepare_dir(root.path(), uid()).unwrap();
    write_plist(&dir, VECTOR_LABEL, b"<plist/>").unwrap();
    assert_eq!(sweep_plist(&dir, VECTOR_LABEL), Ok(()));
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    assert_eq!(sweep_plist(&dir, VECTOR_LABEL), Ok(()));
}

#[test]
fn write_plist_in_an_unwritable_directory_is_plist_unwritable() {
    let root = tempfile::tempdir().unwrap();
    let dir = prepare_dir(root.path(), uid()).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    let written = write_plist(&dir, VECTOR_LABEL, b"<plist/>");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        written,
        Err(LaunchdError::Refused(Refusal::PlistUnwritable))
    );
}

// --- canonical listing integers (supplemental RED) ----------------------------------

/// Answers every launchctl call with one fixed status-0 listing.
#[derive(Debug)]
struct RawListing(String);

impl RawListing {
    fn with_line(line: &str) -> Self {
        Self(format!(
            "{{\n\t\"Label\" = \"{VECTOR_LABEL}\";\n\t\"OnDemand\" = true;\n\t{line}\n\t\"Program\" = \"/example/bin/gterm\";\n}};\n"
        ))
    }
}

impl Launchctl for RawListing {
    fn run(&self, _argv: &[OsString]) -> std::io::Result<LaunchctlOutput> {
        Ok(LaunchctlOutput {
            status: 0,
            stdout: self.0.clone(),
            stderr: String::new(),
        })
    }
}

#[test]
fn job_state_refuses_non_canonical_listing_integers() {
    for line in [
        "\"PID\" = +5;",
        "\"PID\" = \u{0665};",
        "\"PID\" = 4294967296;",
        "\"LastExitStatus\" = +5;",
        "\"LastExitStatus\" = \u{0665};",
        "\"LastExitStatus\" = 2147483648;",
        "\"LastExitStatus\" = -2147483649;",
    ] {
        assert_eq!(
            job_state(&RawListing::with_line(line), VECTOR_LABEL),
            Err(LaunchdError::LaunchctlFailed),
            "listing line {line}"
        );
    }
}

#[test]
fn job_state_refuses_a_label_line_with_trailing_whitespace() {
    // Python's listing pattern ends the Label line at ';'; Rust reads it alike.
    let listing = RawListing(format!(
        "{{\n\t\"Label\" = \"{VECTOR_LABEL}\"; \n\t\"PID\" = 5;\n}};\n"
    ));
    assert_eq!(
        job_state(&listing, VECTOR_LABEL),
        Err(LaunchdError::LaunchctlFailed)
    );
}

#[test]
fn job_state_accepts_listing_integers_at_their_bounds() {
    let cases = [
        ("\"PID\" = 4294967295;", Some(u32::MAX), None),
        ("\"LastExitStatus\" = 2147483647;", None, Some(i32::MAX)),
        ("\"LastExitStatus\" = -2147483648;", None, Some(i32::MIN)),
    ];
    for (line, pid, last_exit_status) in cases {
        assert_eq!(
            job_state(&RawListing::with_line(line), VECTOR_LABEL),
            Ok(JobState {
                loaded: true,
                pid,
                last_exit_status,
            }),
            "listing line {line}"
        );
    }
}

// --- bootstrap errors carry the exit status only (supplemental RED) -------------------

#[test]
fn bootstrap_error_carries_the_exit_status_and_no_stderr() {
    let root = tempfile::tempdir().unwrap();
    let fake = FakeLaunchctl::with(|state| {
        state.bootstrap_status = 5;
        state.bootstrap_stderr = format!("{SENTINEL_NAME}={SENTINEL_VALUE} /example/bin/gterm");
    });
    let error = launch_with(root.path(), &fake, None).unwrap_err();
    let message = error.to_string();
    assert_eq!(error.kind(), "bootstrap_failed");
    assert!(message.contains("exit 5"));
    assert!(!message.contains(SENTINEL_NAME));
    assert!(!message.contains(SENTINEL_VALUE));
    assert!(!message.contains("/example/bin/gterm"));
}
