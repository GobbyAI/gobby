use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File, FileTimes};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use gobby_ingress::integrations::rtk::{
    DEFAULT_PROBE_TIMEOUT, PROBE_OUTPUT_LIMIT, ProbeOutput, ProbeRunner, REWRITE_CONTRACT_MARKER,
    RtkProbeCache, managed_rtk_path, probe_rtk, resolve_rtk, rtk_candidates,
};

const EXE_NAME: &str = if cfg!(windows) { "rtk.exe" } else { "rtk" };

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let path = std::env::temp_dir().join(format!(
                "gingress-rtk-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("create RTK fixture: {error}"),
            }
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // Only this fixture's files and directories are created below this path.
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct ScriptedRunner {
    responses: RefCell<VecDeque<Option<ProbeOutput>>>,
    calls: RefCell<Vec<(Vec<OsString>, Duration)>>,
}

impl ScriptedRunner {
    fn new(responses: impl IntoIterator<Item = Option<ProbeOutput>>) -> Self {
        Self {
            responses: RefCell::new(responses.into_iter().collect()),
            calls: RefCell::default(),
        }
    }
}

impl ProbeRunner for ScriptedRunner {
    fn run(&self, argv: &[OsString], timeout: Duration) -> Option<ProbeOutput> {
        self.calls.borrow_mut().push((argv.to_vec(), timeout));
        self.responses.borrow_mut().pop_front().flatten()
    }
}

fn output(status: i32, stdout: impl AsRef<[u8]>, stderr: impl AsRef<[u8]>) -> Option<ProbeOutput> {
    Some(ProbeOutput {
        status,
        stdout: stdout.as_ref().to_vec(),
        stderr: stderr.as_ref().to_vec(),
    })
}

fn compatible() -> [Option<ProbeOutput>; 2] {
    [
        output(0, "rtk 0.45.0\n", ""),
        output(0, "", REWRITE_CONTRACT_MARKER),
    ]
}

fn argv(path: &Path, args: &[&str]) -> Vec<OsString> {
    std::iter::once(path.as_os_str().to_owned())
        .chain(args.iter().map(OsString::from))
        .collect()
}

fn rtk_env(path: &Path, dirs: &[&Path]) -> HashMap<OsString, OsString> {
    HashMap::from([
        ("GOBBY_RTK_BIN".into(), path.as_os_str().to_owned()),
        ("PATH".into(), std::env::join_paths(dirs).unwrap()),
        ("PATHEXT".into(), ".EXE".into()),
    ])
}

fn executable(path: &Path) {
    fs::write(path, b"fixture").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
}

#[test]
fn rtk_explicit_managed_path_precedence_and_dedup() {
    let fixture = Fixture::new();
    let home = fixture.0.join("home");
    let managed = home.join(".gobby").join("bin").join(EXE_NAME);
    let explicit = fixture.0.join("explicit path; literal");
    let non_exec = fixture.0.join("non-executable");
    let path_dir = fixture.0.join("path");
    let later_dir = fixture.0.join("later");
    for dir in [&non_exec, &path_dir, &later_dir] {
        fs::create_dir(dir).unwrap();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = non_exec.join(EXE_NAME);
        fs::write(&path, b"fixture").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let path = path_dir.join(EXE_NAME);
    executable(&path);
    executable(&later_dir.join(EXE_NAME));
    let dirs = [non_exec.as_path(), path_dir.as_path(), later_dir.as_path()];
    let mut env = rtk_env(&explicit, &dirs);
    assert_eq!(
        rtk_candidates(&env, &home),
        [explicit.clone(), managed.clone(), path.clone()]
    );
    assert_eq!(managed_rtk_path(&home), managed);
    env.insert("GOBBY_RTK_BIN".into(), OsString::new());
    assert_eq!(rtk_candidates(&env, &home), [managed.clone(), path.clone()]);
    env.insert("GOBBY_RTK_BIN".into(), managed.as_os_str().to_owned());
    assert_eq!(rtk_candidates(&env, &home), [managed.clone(), path.clone()]);

    fs::create_dir_all(managed.parent().unwrap()).unwrap();
    executable(&managed);
    fs::create_dir(&explicit).unwrap();
    let runner = ScriptedRunner::new(compatible());
    let probe = resolve_rtk(
        &RtkProbeCache::default(),
        &runner,
        &rtk_env(&explicit, &dirs),
        &home,
        DEFAULT_PROBE_TIMEOUT,
    );
    assert_eq!(
        probe.map(|probe| probe.path),
        Some(resolved_fixture_path(&managed))
    );
    assert_eq!(
        *runner.calls.borrow(),
        [
            (argv(&managed, &["--version"]), DEFAULT_PROBE_TIMEOUT),
            (
                argv(&managed, &["rewrite", "--help"]),
                DEFAULT_PROBE_TIMEOUT
            )
        ]
    );

    let process_home = std::env::home_dir().expect("test process home");
    let tilde = Path::new("~").join(".gobby").join("bin").join(EXE_NAME);
    let mut env = rtk_env(&tilde, &[]);
    env.insert("HOME".into(), home.as_os_str().to_owned());
    assert_eq!(
        rtk_candidates(&env, &process_home).as_slice(),
        std::slice::from_ref(&tilde)
    );
    assert_eq!(rtk_candidates(&env, &home), [tilde, managed]);
    let dot_tilde = Path::new(".")
        .join("~")
        .join(".gobby")
        .join("bin")
        .join(EXE_NAME);
    let env = rtk_env(&dot_tilde, &[]);
    assert_eq!(rtk_candidates(&env, &process_home), [dot_tilde]);

    let fixture_name = fixture.0.file_name().unwrap();
    for tilde in [
        Path::new("~").join(fixture_name).join(EXE_NAME),
        Path::new(&format!("~{}", fixture_name.to_string_lossy())).join(EXE_NAME),
    ] {
        let runner = ScriptedRunner::default();
        let missing_home = fixture.0.join("missing-home");
        let env = rtk_env(&tilde, &[]);
        assert_eq!(
            rtk_candidates(&env, &missing_home),
            [
                tilde,
                missing_home.join(".gobby").join("bin").join(EXE_NAME)
            ]
        );
        assert!(
            resolve_rtk(
                &RtkProbeCache::default(),
                &runner,
                &env,
                &missing_home,
                DEFAULT_PROBE_TIMEOUT,
            )
            .is_none()
        );
        assert!(runner.calls.borrow().is_empty());
    }
}

#[test]
fn rtk_incompatible_or_unconfirmed_candidate_is_skipped() {
    let fixture = Fixture::new();
    let explicit = fixture.0.join("explicit");
    let managed = fixture.0.join(".gobby").join("bin").join(EXE_NAME);
    fs::create_dir_all(managed.parent().unwrap()).unwrap();
    fs::write(&explicit, b"explicit").unwrap();
    fs::write(&managed, b"managed").unwrap();
    let env = rtk_env(&explicit, &[]);
    let timeout = DEFAULT_PROBE_TIMEOUT;
    let cases = [
        ("fake executable", vec![output(0, "unrelated 3.5.0", "")]),
        ("old version", vec![output(0, "rtk 0.44.9", "")]),
        ("floor prerelease", vec![output(0, "rtk 0.45.0-rc1", "")]),
        ("failed version", vec![output(1, "rtk 0.45.0", "")]),
        ("timeout or process error", vec![None]),
        (
            "oversized version",
            vec![output(0, "rtk 0.45.0", vec![0; PROBE_OUTPUT_LIMIT])],
        ),
        ("not UTF-8", vec![output(0, b"rtk 0.45.0+\xff", "")]),
        (
            "missing marker",
            vec![output(0, "rtk 0.45.0", ""), output(0, "usage", "")],
        ),
        (
            "failed help",
            vec![
                output(0, "rtk 0.45.0", ""),
                output(1, REWRITE_CONTRACT_MARKER, ""),
            ],
        ),
    ];
    for (name, responses) in cases {
        let rejected_calls = responses.len();
        let runner = ScriptedRunner::new(responses.into_iter().chain(compatible()));
        let cache = RtkProbeCache::default();
        let probe = resolve_rtk(&cache, &runner, &env, &fixture.0, timeout);
        assert_eq!(
            probe.map(|probe| probe.path),
            Some(resolved_fixture_path(&managed)),
            "{name}"
        );
        assert_eq!(runner.calls.borrow().len(), rejected_calls + 2, "{name}");
        assert_eq!(
            runner.calls.borrow()[0].0,
            argv(&explicit, &["--version"]),
            "{name}"
        );
        assert_eq!(
            runner.calls.borrow()[rejected_calls].0,
            argv(&managed, &["--version"]),
            "{name}"
        );
    }

    let runner = ScriptedRunner::new([None, None]);
    let result = resolve_rtk(
        &RtkProbeCache::default(),
        &runner,
        &env,
        &fixture.0,
        timeout,
    );
    assert_eq!(runner.calls.borrow().len(), 2);
    assert!(result.is_none());
}

#[test]
fn rtk_probe_passes_exact_argv_timeout_and_output_bound() {
    let fixture = Fixture::new();
    let path = fixture.0.join("rtk ; literal");
    fs::write(&path, b"fixture").unwrap();
    let timeout = Duration::from_millis(371);
    let marker = REWRITE_CONTRACT_MARKER.as_bytes();
    let help_stdout = vec![0xff; PROBE_OUTPUT_LIMIT - marker.len()];
    let runner =
        ScriptedRunner::new([output(0, "rtk 0.45.0", ""), output(0, &help_stdout, marker)]);
    let accepted = probe_rtk(&runner, &path, timeout);
    assert_eq!(
        *runner.calls.borrow(),
        [
            (argv(&path, &["--version"]), timeout),
            (argv(&path, &["rewrite", "--help"]), timeout),
        ]
    );
    assert!(accepted.compatible);
    assert_eq!(accepted.path, resolved_fixture_path(&path));
    assert_eq!(accepted.error, None);

    let runner = ScriptedRunner::new([
        output(0, "rtk 0.45.0", ""),
        output(0, [&help_stdout[..], b"x"].concat(), marker),
    ]);
    let refused = probe_rtk(&runner, &path, timeout);
    assert!(!refused.compatible);
    assert_eq!(refused.version.as_deref(), Some("0.45.0"));
    assert_eq!(refused.error.as_deref(), Some("rewrite probe failed"));

    let version_line = "rtk 0.45.0";
    let version_stderr = vec![b'x'; PROBE_OUTPUT_LIMIT - version_line.len()];
    let runner = ScriptedRunner::new([
        output(0, version_line, &version_stderr),
        output(0, REWRITE_CONTRACT_MARKER, ""),
    ]);
    assert!(probe_rtk(&runner, &path, timeout).compatible);
    let runner = ScriptedRunner::new([output(
        0,
        version_line,
        [version_stderr, vec![b'x']].concat(),
    )]);
    assert_eq!(
        probe_rtk(&runner, &path, timeout).error.as_deref(),
        Some("version probe failed")
    );
}

#[test]
fn rtk_caches_only_success_and_reprobes_changed_identity() {
    let fixture = Fixture::new();
    let path = fixture.0.join(EXE_NAME);
    fs::write(&path, b"first").unwrap();
    let earlier = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let later = earlier + Duration::from_secs(1);
    let set_mtime = |path: &Path, mtime| {
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(mtime))
            .unwrap();
    };
    set_mtime(&path, earlier);
    let runner = ScriptedRunner::new(
        [None]
            .into_iter()
            .chain(compatible())
            .chain(compatible())
            .chain([None])
            .chain(compatible())
            .chain(compatible()),
    );
    let cache = RtkProbeCache::default();
    let probe = || cache.probe(&runner, &path, DEFAULT_PROBE_TIMEOUT);
    assert!(!probe().compatible);
    let first = probe();
    assert!(first.compatible);
    assert_eq!(probe(), first);
    assert_eq!(runner.calls.borrow().len(), 3);

    let old_path = fixture.0.join("renamed-original");
    fs::rename(&path, &old_path).unwrap();
    fs::write(&path, b"other").unwrap();
    set_mtime(&path, earlier);
    assert_eq!(
        fs::metadata(&path).unwrap().len(),
        fs::metadata(&old_path).unwrap().len()
    );
    assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), earlier);
    assert!(probe().compatible);
    assert_eq!(runner.calls.borrow().len(), 5);

    set_mtime(&path, later);
    assert!(!probe().compatible);
    assert_eq!(runner.calls.borrow().len(), 6);
    assert!(probe().compatible);
    assert_eq!(runner.calls.borrow().len(), 8);

    cache.clear();
    assert!(probe().compatible);
    assert_eq!(runner.calls.borrow().len(), 10);
}

#[test]
fn rtk_version_grammar_matches_python() {
    let fixture = Fixture::new();
    let path = fixture.0.join(EXE_NAME);
    fs::write(&path, b"fixture").unwrap();
    let accepted = [
        ("rtk 0.45.0", "0.45.0"),
        ("RTK 0.45.0", "0.45.0"),
        ("rtk\t0.45.0", "0.45.0"),
        ("rtk 0.045.0", "0.045.0"),
        ("rtk 0.45.0+build", "0.45.0+build"),
        ("rtk 0.46.0-rc1", "0.46.0-rc1"),
        ("\n RTK\t0.045.0\r\n", "0.045.0"),
        ("rtk\u{000b}0.45.0", "0.45.0"),
        ("rtk\u{000c}0.45.0", "0.45.0"),
        ("rtk\n\r0.45.0+build", "0.45.0+build"),
        ("rtk 0.45.1-rc1", "0.45.1-rc1"),
    ];
    for (line, version) in accepted {
        let runner =
            ScriptedRunner::new([output(0, line, ""), output(0, REWRITE_CONTRACT_MARKER, "")]);
        let probe = probe_rtk(&runner, &path, DEFAULT_PROBE_TIMEOUT);
        assert!(probe.compatible, "{line:?}: {:?}", probe.error);
        assert_eq!(probe.version.as_deref(), Some(version), "{line:?}");
    }

    let refused = [
        ("suffix with whitespace", "rtk 0.45.0+b x"),
        ("empty suffix", "rtk 0.45.0+"),
        ("bare prerelease suffix", "rtk 0.45.0-"),
        ("unexpected trailing text", "rtk 0.45.0 extra"),
        ("missing component", "rtk 0.45"),
        ("extra component", "rtk 0.45.0.1"),
        ("rtk-ascii-fullwidth-digit", "rtk \u{ff10}.45.0"),
        ("rtk-ascii-nbsp-separator", "rtk\u{00a0}0.45.0"),
        ("rtk-ascii-nbsp-separator", "rtk\u{001c}0.45.0"),
        ("rtk-ascii-u64-overflow", "rtk 99999999999999999999.0.0"),
        ("rtk-ascii-kelvin-sign", "rt\u{212a} 0.45.0"),
        ("rtk-ascii-suffix-char", "rtk 0.45.0+b\u{00e9}"),
        ("rtk-ascii-suffix-char", "rtk 0.45.0+b\u{0001}"),
        ("rtk-ascii-c0-wrap", "\u{001c}rtk 0.45.0\u{001f}"),
    ];
    for (case, line) in refused {
        let runner = ScriptedRunner::new([output(0, line, "")]);
        let probe = probe_rtk(&runner, &path, DEFAULT_PROBE_TIMEOUT);
        assert!(!probe.compatible, "{case}: {line:?}");
        assert_eq!(
            probe.error.as_deref(),
            Some("executable identity probe failed"),
            "{case}: {line:?}"
        );
        assert_eq!(runner.calls.borrow().len(), 1, "{case}: {line:?}");
    }

    for (line, error, version) in [
        (
            b"rtk 0.44.9".as_slice(),
            "RTK 0.45.0 or newer is required",
            Some("0.44.9"),
        ),
        (
            b"rtk 0.45.0-rc1".as_slice(),
            "RTK 0.45.0 or newer is required",
            Some("0.45.0-rc1"),
        ),
        (
            b"rtk 0.45.0+\xff".as_slice(),
            "version output is not UTF-8",
            None,
        ),
    ] {
        let runner = ScriptedRunner::new([output(0, line, "")]);
        let probe = probe_rtk(&runner, &path, DEFAULT_PROBE_TIMEOUT);
        assert!(!probe.compatible);
        assert_eq!(probe.error.as_deref(), Some(error));
        assert_eq!(probe.version.as_deref(), version);
    }
}

#[cfg(windows)]
#[test]
fn rtk_windows_file_index_invalidates_same_size_and_mtime() {
    let fixture = Fixture::new();
    let path = fixture.0.join(EXE_NAME);
    let replacement = fixture.0.join("replacement.exe");
    let mtime = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for candidate in [&path, &replacement] {
        fs::write(candidate, b"same size").unwrap();
        File::options()
            .write(true)
            .open(candidate)
            .unwrap()
            .set_times(FileTimes::new().set_modified(mtime))
            .unwrap();
    }

    let cache = RtkProbeCache::default();
    let runner = ScriptedRunner::new(compatible().into_iter().chain([None]));
    let first = cache.probe(&runner, &path, DEFAULT_PROBE_TIMEOUT);
    assert!(first.compatible);
    fs::rename(&path, fixture.0.join("original.exe")).unwrap();
    fs::rename(&replacement, &path).unwrap();
    let after_replacement = cache.probe(&runner, &path, DEFAULT_PROBE_TIMEOUT);
    assert_eq!(runner.calls.borrow().len(), 3);
    assert_eq!(
        after_replacement.error.as_deref(),
        Some("version probe failed")
    );
}

#[cfg(unix)]
#[test]
fn rtk_unix_path_execute_bit_limitation() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let first_dir = fixture.0.join("first");
    let later_dir = fixture.0.join("later");
    fs::create_dir(&first_dir).unwrap();
    fs::create_dir(&later_dir).unwrap();
    let first = first_dir.join(EXE_NAME);
    fs::write(&first, b"fixture").unwrap();
    // The caller owns this file. Only the other-users execute bit is set.
    fs::set_permissions(&first, fs::Permissions::from_mode(0o001)).unwrap();
    executable(&later_dir.join(EXE_NAME));
    let env = rtk_env(Path::new(""), &[&first_dir, &later_dir]);
    let managed = fixture.0.join(".gobby").join("bin").join(EXE_NAME);
    assert_eq!(rtk_candidates(&env, &fixture.0), [managed, first.clone()]);

    // Model an execution failure independently of the test account's privileges.
    let runner = ScriptedRunner::new([None].into_iter().chain(compatible()));
    let probe = resolve_rtk(
        &RtkProbeCache::default(),
        &runner,
        &env,
        &fixture.0,
        DEFAULT_PROBE_TIMEOUT,
    );
    assert!(probe.is_none());
    assert_eq!(
        *runner.calls.borrow(),
        [(argv(&first, &["--version"]), DEFAULT_PROBE_TIMEOUT)]
    );
}

#[test]
fn rtk_skips_existing_named_tilde_override() {
    const CHILD: &str = "GOBBY_RTK_TILDE_FIXTURE_CHILD";
    let relative = Path::new("~rtk-fixture").join(EXE_NAME);
    if std::env::var_os(CHILD).is_some() {
        for relative in [relative.clone(), Path::new(".").join(relative)] {
            assert!(relative.is_file(), "literal relative override fixture");
            let home = Path::new("missing-home");
            let env = rtk_env(&relative, &[]);
            let runner = ScriptedRunner::default();
            let result = resolve_rtk(
                &RtkProbeCache::default(),
                &runner,
                &env,
                home,
                DEFAULT_PROBE_TIMEOUT,
            );
            assert!(result.is_none());
            assert!(runner.calls.borrow().is_empty());
            assert_eq!(
                rtk_candidates(&env, home),
                [relative, home.join(".gobby").join("bin").join(EXE_NAME)]
            );
        }
        return;
    }

    // The resolver sees process-relative paths. Give the child its own cwd so
    // this fixture never changes the parent test process or checkout.
    let fixture = Fixture::new();
    fs::create_dir(fixture.0.join("~rtk-fixture")).unwrap();
    executable(&fixture.0.join(relative));
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .current_dir(&fixture.0)
        .env(CHILD, "1")
        .args([
            "--exact",
            "rtk_skips_existing_named_tilde_override",
            "--nocapture",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "named-tilde fixture child exited {}\n{stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

fn resolved_fixture_path(path: &Path) -> PathBuf {
    let resolved = path.canonicalize().unwrap();
    #[cfg(windows)]
    {
        let resolved = resolved.to_str().expect("fixture path is UTF-8");
        if let Some(path) = resolved.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{path}"));
        }
        if let Some(path) = resolved.strip_prefix(r"\\?\") {
            return PathBuf::from(path);
        }
    }
    resolved
}

#[cfg(windows)]
#[test]
fn rtk_windows_path_uses_process_pathext_and_cwd_setting() {
    const CHILD: &str = "GOBBY_RTK_WINDOWS_PATH_FIXTURE_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let path_dir = Path::new("path");
        let env = HashMap::from([(OsString::from("PATH"), path_dir.as_os_str().to_owned())]);
        let home = Path::new("managed");
        assert_eq!(
            rtk_candidates(&env, home),
            [
                home.join(".gobby").join("bin").join(EXE_NAME),
                path_dir.join("rtk.cmd")
            ]
        );
        return;
    }

    let fixture = Fixture::new();
    let path_dir = fixture.0.join("path");
    fs::create_dir(&path_dir).unwrap();
    executable(&fixture.0.join("rtk.cmd"));
    executable(&path_dir.join("rtk.cmd"));
    executable(&path_dir.join(EXE_NAME));
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .current_dir(&fixture.0)
        .env(CHILD, "1")
        .env("PATHEXT", ".CMD")
        .env("NoDefaultCurrentDirectoryInExePath", "1")
        .args([
            "--exact",
            "rtk_windows_path_uses_process_pathext_and_cwd_setting",
            "--nocapture",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "Windows PATH fixture child exited {}\n{stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}
