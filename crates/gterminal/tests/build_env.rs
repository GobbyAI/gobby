//! Cargo-level Zig gating for the gobby-terminal package.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

// The macOS-only archive test is the one caller of `machine_zig`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[path = "../build_zig.rs"]
mod build_zig;

use build_zig::resolve_zig;

#[test]
#[cfg(unix)]
fn the_staged_build_root_copies_the_manifests_and_links_the_rest() {
    let temp = tempfile::tempdir().expect("tempdir");
    let vendored = temp.path().join("vendored");
    for dir in ["src", "pkg", ".zig-cache", "zig-out", "zig-pkg"] {
        fs::create_dir_all(vendored.join(dir)).expect("vendored dir");
    }
    for file in ["build.zig", "build.zig.zon", "VERSION"] {
        fs::write(vendored.join(file), file).expect("vendored file");
    }
    let root = temp.path().join("root");

    build_zig::stage_build_root(&vendored, &root).expect("first staging");
    fs::create_dir_all(root.join("zig-pkg/fetched")).expect("a fetched package");
    build_zig::stage_build_root(&vendored, &root).expect("restaging");

    for manifest in ["build.zig", "build.zig.zon"] {
        let staged = root.join(manifest);
        let kind = fs::symlink_metadata(&staged).expect("staged manifest");
        assert!(kind.file_type().is_file(), "{manifest} must be a real file");
        assert_eq!(
            fs::read_to_string(&staged).expect("read manifest"),
            manifest
        );
    }
    for linked in ["src", "pkg", "VERSION"] {
        assert_eq!(
            fs::read_link(root.join(linked)).expect("staged link"),
            vendored.join(linked)
        );
    }
    for output in [".zig-cache", "zig-out"] {
        assert!(
            fs::symlink_metadata(root.join(output)).is_err(),
            "{output} must not be staged"
        );
    }
    assert!(
        root.join("zig-pkg/fetched").is_dir(),
        "restaging keeps the packages Zig unpacked"
    );
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crates/gterminal -> workspace")
        .to_path_buf()
}

fn cargo_build(args: &[&str], extra_env: &[(&str, OsString)]) -> (i32, String) {
    let scratch = tempfile::Builder::new()
        .prefix("gterminal-cargo-")
        .tempdir()
        .expect("cargo scratch dir");
    let mut command = Command::new("cargo");
    command
        .args(args)
        .current_dir(workspace_root())
        .env("CARGO_TERM_COLOR", "never");
    for (key, value) in extra_env {
        command.env(key, value);
    }
    command.env("CARGO_TARGET_DIR", scratch.path().join("target"));
    let output = command.output().expect("spawn cargo");
    let mut text = String::new();
    text.push_str(&String::from_utf8_lossy(&output.stdout));
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    let code = output.status.code().unwrap_or(1);
    (code, text)
}

#[test]
#[cfg(unix)]
fn build_env_uses_private_target_dir() {
    use std::os::unix::fs::PermissionsExt;

    let scratch = tempfile::tempdir().expect("tempdir");
    let bin_dir = scratch.path().join("bin");
    let cargo = bin_dir.join("cargo");
    let marker = scratch.path().join("cargo-target-dir");
    fs::create_dir(&bin_dir).expect("create fake cargo bin dir");
    fs::write(
        &cargo,
        "#!/bin/sh\nprintf '%s' \"$CARGO_TARGET_DIR\" > \"$GOBBY_CARGO_TARGET_MARKER\"\n",
    )
    .expect("write fake cargo");
    let mut permissions = fs::metadata(&cargo)
        .expect("fake cargo metadata")
        .permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&cargo, permissions).expect("chmod fake cargo");

    let (code, text) = cargo_build(
        &["build"],
        &[
            ("PATH", bin_dir.into_os_string()),
            ("GOBBY_CARGO_TARGET_MARKER", marker.clone().into_os_string()),
        ],
    );
    assert_eq!(code, 0, "fake cargo must succeed:\n{text}");

    let target_dir = PathBuf::from(fs::read_to_string(marker).expect("read target marker"));
    assert_ne!(target_dir, workspace_root().join("target"));
    assert!(
        target_dir.starts_with(std::env::temp_dir()),
        "cargo target dir must be private scratch space: {}",
        target_dir.display()
    );
}

#[test]
fn missing_zig_reports_requirement() {
    let temp = tempfile::tempdir().expect("tempdir");
    let missing_zig = temp.path().join("missing-zig");
    let (code, text) = cargo_build(
        &["build", "-p", "gobby-terminal", "--features", "vt-engine"],
        &[("ZIG", missing_zig.into_os_string())],
    );
    assert_ne!(code, 0, "vt-engine build must fail without zig:\n{text}");
    assert!(
        text.contains("Zig 0.16"),
        "missing zig must name Zig 0.16:\n{text}"
    );
}

#[test]
fn default_features_build_invokes_no_zig() {
    let temp = tempfile::tempdir().expect("tempdir");
    let probe = temp.path().join("zig-probe");
    let marker = temp.path().join("zig-invoked");
    fs::write(
        &probe,
        format!(
            "#!/bin/sh\necho invoked > '{}'\nexit 42\n",
            marker.display()
        ),
    )
    .expect("write zig probe");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(&probe).expect("probe metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&probe, permissions).expect("chmod probe");
    }

    let (code, text) = cargo_build(
        &["build", "-p", "gobby-terminal"],
        &[("ZIG", probe.into_os_string())],
    );
    assert_eq!(
        code, 0,
        "default-features build must succeed without zig:\n{text}"
    );
    assert!(!marker.exists(), "default-features build invoked Zig");
}

#[test]
#[cfg(target_os = "macos")]
fn darwin_nonsimd_archive_links_every_member() {
    let temp = tempfile::tempdir().expect("tempdir");
    let vendor = workspace_root().join("crates/gterminal/vendor/libghostty-vt");
    let root = temp.path().join("build-root");
    build_zig::stage_build_root(&vendor, &root).expect("stage the Zig build root");
    let prefix = temp.path().join("install");
    let cache = temp.path().join("cache");
    let global_cache = temp.path().join("global-cache");
    let version = fs::read_to_string(vendor.join("VERSION")).expect("vendor version");
    let zig = build_zig::machine_zig().expect("Zig 0.16 for the vendored build");
    // The attempts build.rs tries: an explicit dir alone, else each complete
    // local package dir, then a fetch. `-Dsimd=false` keeps Kitty graphics,
    // which requests a lazy pin a leading dir may lack.
    let attempts = build_zig::system_dir_attempts(
        std::env::var_os("LIBGHOSTTY_VT_ZIG_SYSTEM_DIR").map(PathBuf::from),
        &vendor,
        build_zig::zig_global_cache_dir(|name| std::env::var_os(name), cfg!(windows)).as_deref(),
    );
    let run_zig = |system_dir: Option<&Path>| -> Result<(), String> {
        let mut command = Command::new(&zig);
        command
            .current_dir(&root)
            .args([
                "build",
                "-Demit-lib-vt",
                "-Dsimd=false",
                "-Doptimize=ReleaseFast",
                "-Demit-xcframework=false",
            ])
            .arg(format!("-Dtarget={}-macos", std::env::consts::ARCH))
            .arg(format!("-Dversion-string={}", version.trim()))
            .arg("--prefix")
            .arg(&prefix)
            .arg("--cache-dir")
            .arg(&cache)
            .arg("--global-cache-dir")
            .arg(&global_cache);
        if let Some(system_dir) = system_dir {
            command.arg("--system").arg(system_dir);
        }
        let output = command.output().expect("build non-SIMD archive with Zig");
        if output.status.success() {
            return Ok(());
        }
        Err(format!(
            "{}:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ))
    };
    if let Err(failures) = build_zig::first_success(&attempts, run_zig) {
        let tried = failures
            .iter()
            .map(|(system_dir, error)| match system_dir {
                Some(system_dir) => format!("--system {}: {error}", system_dir.display()),
                None => format!("fetch: {error}"),
            })
            .collect::<Vec<_>>()
            .join("\n");
        panic!("non-SIMD Zig build failed on every attempt:\n{tried}");
    }
    let archive = prefix.join("lib/libghostty-vt.a");
    let members = Command::new("ar")
        .arg("t")
        .arg(&archive)
        .output()
        .expect("list archive members");
    assert!(members.status.success());
    assert!(
        String::from_utf8_lossy(&members.stdout)
            .lines()
            .any(|name| name == "compiler_rt.o"),
        "archive normalization must retain the compiler runtime"
    );
    let output = Command::new("cc")
        .arg("-dynamiclib")
        .arg(format!("-Wl,-force_load,{}", archive.display()))
        .arg("-o")
        .arg(temp.path().join("archive-probe.dylib"))
        .output()
        .expect("force-load every archive member with Apple linker");
    assert!(
        output.status.success(),
        "non-SIMD archive must retain linkable members:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn version(text: &str) -> impl FnOnce() -> Option<String> + '_ {
    move || Some(text.to_string())
}

#[test]
fn zig_env_wins_without_probing_path() {
    let zig = resolve_zig(
        Some(OsString::from("/custom/zig")),
        || panic!("ZIG set: the PATH zig is never asked"),
        &[Path::new("/absent/zig")],
    );
    assert_eq!(zig, Ok(OsString::from("/custom/zig")));
}

#[test]
fn a_path_zig_016_is_used_before_the_homebrew_keg() {
    let keg = tempfile::NamedTempFile::new().expect("keg stand-in");
    let zig = resolve_zig(None, version("0.16.0\n"), &[keg.path()]);
    assert_eq!(zig, Ok(OsString::from("zig")));
}

#[test]
fn another_path_zig_falls_back_to_the_homebrew_keg() {
    let keg = tempfile::NamedTempFile::new().expect("keg stand-in");
    let zig = resolve_zig(None, version("0.17.0\n"), &[keg.path()]);
    assert_eq!(zig, Ok(keg.path().as_os_str().to_owned()));
    let zig = resolve_zig(None, || None, &[keg.path()]);
    assert_eq!(
        zig,
        Ok(keg.path().as_os_str().to_owned()),
        "a missing PATH zig falls back too"
    );
}

#[test]
fn an_intel_keg_serves_when_the_apple_silicon_keg_is_absent() {
    let dir = tempfile::tempdir().expect("tempdir");
    let apple_silicon = dir.path().join("opt-homebrew-zig");
    let intel = tempfile::NamedTempFile::new().expect("Intel keg stand-in");
    let zig = resolve_zig(
        None,
        version("0.17.0\n"),
        &[apple_silicon.as_path(), intel.path()],
    );
    assert_eq!(zig, Ok(intel.path().as_os_str().to_owned()));
    let first = tempfile::NamedTempFile::new().expect("Apple silicon keg stand-in");
    let zig = resolve_zig(None, version("0.17.0\n"), &[first.path(), intel.path()]);
    assert_eq!(
        zig,
        Ok(first.path().as_os_str().to_owned()),
        "with both kegs present the first wins"
    );
}

#[test]
fn no_zig_016_anywhere_names_the_brew_fix() {
    let dir = tempfile::tempdir().expect("tempdir");
    let apple_silicon = dir.path().join("opt-homebrew-zig");
    let intel = dir.path().join("usr-local-zig");
    let kegs = [apple_silicon.as_path(), intel.as_path()];
    let message = resolve_zig(None, version("0.17.0\n"), &kegs).expect_err("no Zig 0.16");
    assert!(message.contains("brew install zig@0.16"), "{message}");
    assert!(message.contains("0.17.0"), "names the PATH zig: {message}");
    for keg in kegs {
        let keg = keg.display().to_string();
        assert!(
            message.contains(&keg),
            "names every keg it tried: {message}"
        );
    }
    let message = resolve_zig(None, || None, &kegs).expect_err("no zig at all");
    assert!(message.contains("PATH zig is missing"), "{message}");
}

/// Writes `dir/build.zig.zon` declaring `dependencies`, the body of its
/// `.dependencies = .{ ... }` table.
fn write_zon(dir: &Path, dependencies: &str) -> PathBuf {
    fs::create_dir_all(dir).expect("manifest dir");
    let manifest = dir.join("build.zig.zon");
    fs::write(
        &manifest,
        format!(
            ".{{\n    .name = .synthetic,\n    .version = \"0.0.0\",\n    \
             .paths = .{{\"\"}},\n    .dependencies = .{{\n{dependencies}\n    }},\n}}\n"
        ),
    )
    .expect("write manifest");
    manifest
}

/// A non-lazy dependency table pinning `hash`.
fn pin(name: &str, hash: &str) -> String {
    format!("        .{name} = .{{ .url = \"https://example.invalid/{hash}.tar.gz\", .hash = \"{hash}\" }},")
}

/// A lazy dependency table pinning `hash`.
fn lazy_pin(name: &str, hash: &str) -> String {
    format!(
        "        .{name} = .{{\n            .url = \"https://example.invalid/{hash}.tar.gz\",\n            \
         .hash = \"{hash}\",\n            .lazy = true,\n        }},"
    )
}

/// Unpacks package `hash` into `packages`, with its own manifest.
fn unpack(packages: &Path, hash: &str, dependencies: &str) {
    write_zon(&packages.join(hash), dependencies);
}

fn sorted(mut pins: Vec<String>) -> Vec<String> {
    pins.sort();
    pins
}

#[test]
fn a_nested_non_lazy_pin_is_required() {
    let temp = tempfile::tempdir().expect("tempdir");
    let vendored = temp.path().join("vendored");
    let packages = temp.path().join("packages");
    fs::create_dir_all(&packages).expect("packages dir");
    let manifest = write_zon(
        &vendored,
        &[
            "        .helper = .{ .path = \"./pkg/helper\" },".to_string(),
            pin("top", "top-1"),
        ]
        .join("\n"),
    );
    write_zon(
        &vendored.join("pkg/helper"),
        &pin("behind_path", "behind-path-1"),
    );
    unpack(&packages, "top-1", &pin("deeper", "deeper-1"));

    assert_eq!(
        sorted(build_zig::missing_pins(&manifest, &packages)),
        ["behind-path-1", "deeper-1"],
        "a pin behind a path dependency or a resolved package is required"
    );

    unpack(&packages, "behind-path-1", "");
    unpack(&packages, "deeper-1", "");
    assert_eq!(
        build_zig::missing_pins(&manifest, &packages),
        Vec::<String>::new(),
        "every pin resolves once each package is unpacked"
    );
}

#[test]
fn a_lazy_pin_is_not_required_or_walked() {
    let temp = tempfile::tempdir().expect("tempdir");
    let vendored = temp.path().join("vendored");
    let packages = temp.path().join("packages");
    fs::create_dir_all(&packages).expect("packages dir");
    let lazy_path = "        .optional = .{ .path = \"./pkg/optional\", .lazy = true },";
    let manifest = write_zon(
        &vendored,
        &[
            lazy_pin("lazy", "lazy-1"),
            lazy_path.to_string(),
            pin("eager", "eager-1"),
        ]
        .join("\n"),
    );
    write_zon(
        &vendored.join("pkg/optional"),
        &pin("behind_lazy", "behind-lazy-1"),
    );

    assert_eq!(
        build_zig::missing_pins(&manifest, &packages),
        ["eager-1"],
        "only the non-lazy pin is required"
    );
}

#[test]
fn a_partial_package_dir_is_refused_and_the_next_candidate_wins() {
    let temp = tempfile::tempdir().expect("tempdir");
    let vendored = temp.path().join("vendored");
    let global_cache = temp.path().join("global-cache");
    write_zon(
        &vendored,
        &[
            pin("one", "one-1"),
            pin("two", "two-1"),
            lazy_pin("lazy", "lazy-1"),
        ]
        .join("\n"),
    );
    let vendored_packages = vendored.join("zig-pkg");
    let machine_packages = global_cache.join("p");
    unpack(&vendored_packages, "one-1", "");
    for hash in ["one-1", "two-1"] {
        unpack(&machine_packages, hash, "");
    }

    assert_eq!(
        build_zig::system_dir_attempts(None, &vendored, Some(&global_cache)),
        vec![Some(machine_packages.clone()), None],
        "a vendored dir missing a pin is refused for the complete machine cache"
    );

    unpack(&vendored_packages, "two-1", "");
    assert_eq!(
        build_zig::system_dir_attempts(None, &vendored, Some(&global_cache)),
        vec![
            Some(vendored_packages),
            Some(machine_packages.clone()),
            None
        ],
        "a complete vendored dir comes first"
    );

    fs::remove_dir_all(vendored.join("zig-pkg/two-1")).expect("drop a vendored package");
    fs::remove_dir_all(machine_packages.join("two-1")).expect("drop a cached package");
    assert_eq!(
        build_zig::system_dir_attempts(None, &vendored, Some(&global_cache)),
        vec![None],
        "no candidate holds every pin"
    );
    assert_eq!(
        build_zig::system_dir_attempts(None, &vendored, None),
        vec![None],
        "no machine cache and a partial vendored dir"
    );
}

/// A vendored tree pinning `one-1` and lazy `lazy-1`, with `one-1` unpacked
/// in its `zig-pkg` and in the machine cache's `p`: both candidates pass
/// the non-lazy prefilter. Returns (vendored, global cache, vendored
/// packages, machine packages).
fn two_complete_candidates(root: &Path) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    let vendored = root.join("vendored");
    let global_cache = root.join("global-cache");
    write_zon(
        &vendored,
        &[pin("one", "one-1"), lazy_pin("lazy", "lazy-1")].join("\n"),
    );
    let vendored_packages = vendored.join("zig-pkg");
    let machine_packages = global_cache.join("p");
    for packages in [&vendored_packages, &machine_packages] {
        unpack(packages, "one-1", "");
    }
    (vendored, global_cache, vendored_packages, machine_packages)
}

/// A fake Zig run that records each attempt and refuses a `--system` dir
/// lacking the requested lazy `lazy-1`, as Zig does; a fetch succeeds
/// unless `fetch_fails`.
fn fake_zig(
    calls: &mut Vec<Option<PathBuf>>,
    fetch_fails: bool,
) -> impl FnMut(Option<&Path>) -> Result<(), String> + '_ {
    move |system| {
        calls.push(system.map(Path::to_path_buf));
        match system {
            Some(dir) if !dir.join("lazy-1").is_dir() => {
                Err(format!("{} lacks lazy-1", dir.display()))
            }
            Some(_) => Ok(()),
            None if fetch_fails => Err("fetch failed".to_string()),
            None => Ok(()),
        }
    }
}

#[test]
fn an_explicit_system_dir_is_the_only_attempt() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (vendored, global_cache, _, _) = two_complete_candidates(temp.path());
    let explicit = temp.path().join("explicit");

    assert_eq!(
        build_zig::system_dir_attempts(Some(explicit.clone()), &vendored, Some(&global_cache)),
        vec![Some(explicit)],
        "an explicit dir is used alone, even with complete candidates"
    );
}

#[test]
fn the_automatic_attempts_are_the_complete_candidates_then_fetch() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (vendored, global_cache, vendored_packages, machine_packages) =
        two_complete_candidates(temp.path());

    assert_eq!(
        build_zig::system_dir_attempts(None, &vendored, Some(&global_cache)),
        vec![
            Some(vendored_packages.clone()),
            Some(machine_packages.clone()),
            None
        ],
        "every complete candidate in order, then fetch"
    );

    write_zon(
        &vendored,
        &[
            pin("one", "one-1"),
            pin("two", "two-1"),
            lazy_pin("lazy", "lazy-1"),
        ]
        .join("\n"),
    );
    unpack(&machine_packages, "two-1", "");
    assert_eq!(
        build_zig::system_dir_attempts(None, &vendored, Some(&global_cache)),
        vec![Some(machine_packages), None],
        "a candidate missing a non-lazy pin is left out"
    );
    assert_eq!(
        build_zig::system_dir_attempts(None, &vendored, None),
        vec![None],
        "with no complete candidate the build only fetches"
    );
}

#[test]
fn a_refused_automatic_dir_falls_through_to_the_next_then_to_fetching() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (vendored, global_cache, vendored_packages, machine_packages) =
        two_complete_candidates(temp.path());
    unpack(&machine_packages, "lazy-1", "");
    let attempts = build_zig::system_dir_attempts(None, &vendored, Some(&global_cache));

    let mut calls = Vec::new();
    assert_eq!(
        build_zig::first_success(&attempts, fake_zig(&mut calls, false)),
        Ok(Some(machine_packages.clone())),
        "the machine cache holding the requested lazy pin wins"
    );
    assert_eq!(
        calls,
        [
            Some(vendored_packages.clone()),
            Some(machine_packages.clone())
        ],
        "the vendored dir Zig refused was tried first"
    );

    fs::remove_dir_all(machine_packages.join("lazy-1")).expect("drop the lazy package");
    let mut calls = Vec::new();
    assert_eq!(
        build_zig::first_success(&attempts, fake_zig(&mut calls, false)),
        Ok(None),
        "with every local dir refused, fetching wins"
    );
    assert_eq!(
        calls,
        [Some(vendored_packages), Some(machine_packages), None],
        "each attempt ran once, in order"
    );
}

#[test]
fn when_every_attempt_fails_each_error_is_returned_in_order() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (vendored, global_cache, vendored_packages, machine_packages) =
        two_complete_candidates(temp.path());
    let attempts = build_zig::system_dir_attempts(None, &vendored, Some(&global_cache));

    let mut calls = Vec::new();
    let result = build_zig::first_success(&attempts, fake_zig(&mut calls, true));
    assert_eq!(
        result,
        Err(vec![
            (
                Some(vendored_packages.clone()),
                format!("{} lacks lazy-1", vendored_packages.display())
            ),
            (
                Some(machine_packages.clone()),
                format!("{} lacks lazy-1", machine_packages.display())
            ),
            (None, "fetch failed".to_string()),
        ]),
        "every attempt is reported with its error"
    );
}

#[test]
fn a_failing_explicit_dir_does_not_fall_through() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (vendored, global_cache, _, _) = two_complete_candidates(temp.path());
    let explicit = temp.path().join("explicit");
    let attempts =
        build_zig::system_dir_attempts(Some(explicit.clone()), &vendored, Some(&global_cache));

    let mut calls = Vec::new();
    assert_eq!(
        build_zig::first_success(&attempts, fake_zig(&mut calls, false)),
        Err(vec![(
            Some(explicit.clone()),
            format!("{} lacks lazy-1", explicit.display())
        )]),
        "the explicit dir's failure is the build's failure"
    );
    assert_eq!(calls, [Some(explicit)], "no candidate or fetch is tried");
}

fn env_of<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
    move |name| {
        vars.iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| OsString::from(value))
    }
}

#[test]
fn the_zig_global_cache_dir_honors_zig_global_cache_dir_first() {
    let all = [
        ("ZIG_GLOBAL_CACHE_DIR", "/zig-global"),
        ("LOCALAPPDATA", "/local-app-data"),
        ("XDG_CACHE_HOME", "/xdg-cache"),
        ("HOME", "/home/user"),
    ];
    for windows in [false, true] {
        assert_eq!(
            build_zig::zig_global_cache_dir(env_of(&all), windows),
            Some(PathBuf::from("/zig-global")),
            "ZIG_GLOBAL_CACHE_DIR wins (windows: {windows})"
        );
    }
    assert_eq!(
        build_zig::zig_global_cache_dir(env_of(&all[1..]), true),
        Some(Path::new("/local-app-data").join("zig")),
        "Windows reads LOCALAPPDATA next"
    );
    assert_eq!(
        build_zig::zig_global_cache_dir(env_of(&all[1..]), false),
        Some(Path::new("/xdg-cache").join("zig")),
        "elsewhere XDG_CACHE_HOME comes next"
    );
    assert_eq!(
        build_zig::zig_global_cache_dir(env_of(&all[3..]), false),
        Some(Path::new("/home/user").join(".cache").join("zig")),
        "then HOME's .cache"
    );
    assert_eq!(
        build_zig::zig_global_cache_dir(env_of(&[]), false),
        None,
        "no env, no machine cache"
    );

    let temp = tempfile::tempdir().expect("tempdir");
    let vendored = temp.path().join("vendored");
    let zig_global = temp.path().join("zig-global");
    write_zon(&vendored, &pin("one", "one-1"));
    unpack(&zig_global.join("p"), "one-1", "");
    let zig_global_text = zig_global.to_str().expect("utf-8 tempdir");
    let honored = build_zig::zig_global_cache_dir(
        env_of(&[
            ("ZIG_GLOBAL_CACHE_DIR", zig_global_text),
            ("HOME", "/home/user"),
        ]),
        false,
    );
    assert_eq!(
        build_zig::system_dir_attempts(None, &vendored, honored.as_deref()),
        vec![Some(zig_global.join("p")), None],
        "the package dir under ZIG_GLOBAL_CACHE_DIR serves the build"
    );
}
