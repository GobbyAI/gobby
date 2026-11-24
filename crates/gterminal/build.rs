use std::env;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;

#[path = "build_zig.rs"]
mod build_zig;

fn zig_target(target: &str) -> &str {
    match target {
        "x86_64-unknown-linux-gnu" => "x86_64-linux-gnu",
        "aarch64-unknown-linux-gnu" => "aarch64-linux-gnu",
        "x86_64-unknown-linux-musl" => "x86_64-linux-musl",
        "aarch64-unknown-linux-musl" => "aarch64-linux-musl",
        "x86_64-apple-darwin" => "x86_64-macos",
        "aarch64-apple-darwin" => "aarch64-macos",
        "x86_64-pc-windows-msvc" => "x86_64-windows-msvc",
        "aarch64-pc-windows-msvc" => "aarch64-windows-msvc",
        other => panic!("unsupported target for libghostty-vt build: {other}"),
    }
}

fn env_bool(name: &str) -> Option<bool> {
    match env::var(name) {
        Ok(value) => match value.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Some(true),
            "0" | "false" | "no" | "off" => Some(false),
            other => panic!("invalid boolean value for {name}: {other}"),
        },
        Err(env::VarError::NotPresent) => None,
        Err(err) => panic!("failed to read {name}: {err}"),
    }
}

/// Each local Zig package dir the vt-engine build could use, with the
/// non-lazy pins it lacks.
fn missing_pins_report(vendored_dir: &Path) -> String {
    let manifest = vendored_dir.join("build.zig.zon");
    let global_cache = build_zig::zig_global_cache_dir(|name| env::var_os(name), cfg!(windows));
    build_zig::package_dir_candidates(vendored_dir, global_cache.as_deref())
        .iter()
        .map(|candidate| {
            let missing = build_zig::missing_pins(&manifest, candidate);
            if candidate.is_dir() {
                format!("{} lacks {}", candidate.display(), missing.join(", "))
            } else {
                format!("{} does not exist", candidate.display())
            }
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=build_zig.rs");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_VT_ENGINE");
    if env::var_os("CARGO_FEATURE_VT_ENGINE").is_none() {
        return;
    }

    println!("cargo:rerun-if-changed=vendor/libghostty-vt.vendor.json");
    println!("cargo:rerun-if-changed=vendor/libghostty-vt/build.zig");
    println!("cargo:rerun-if-changed=vendor/libghostty-vt/build.zig.zon");
    println!("cargo:rerun-if-changed=vendor/libghostty-vt/include");
    println!("cargo:rerun-if-changed=vendor/libghostty-vt/pkg");
    println!("cargo:rerun-if-changed=vendor/libghostty-vt/src");
    println!("cargo:rerun-if-changed=vendor/libghostty-vt/VERSION");
    println!("cargo:rerun-if-env-changed=LIBGHOSTTY_VT_OPTIMIZE");
    println!("cargo:rerun-if-env-changed=LIBGHOSTTY_VT_SIMD");
    println!("cargo:rerun-if-env-changed=LIBGHOSTTY_VT_ZIG_SYSTEM_DIR");
    println!("cargo:rerun-if-env-changed=GTERM_BUILD_CHANNEL");
    println!("cargo:rerun-if-env-changed=GTERM_BUILD_ID");
    println!("cargo:rerun-if-env-changed=GTERM_BUILD_COMMIT");
    println!("cargo:rerun-if-env-changed=ZIG");
    println!("cargo:rerun-if-env-changed=DEVELOPER_DIR");
    for zig_cache_var in [
        "ZIG_GLOBAL_CACHE_DIR",
        "XDG_CACHE_HOME",
        "HOME",
        "LOCALAPPDATA",
    ] {
        println!("cargo:rerun-if-env-changed={zig_cache_var}");
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let vendored_dir = manifest_dir.join("vendor/libghostty-vt");
    let optimize = env::var("LIBGHOSTTY_VT_OPTIMIZE").unwrap_or_else(|_| "ReleaseFast".into());
    let simd = env_bool("LIBGHOSTTY_VT_SIMD").unwrap_or(true);
    let target = env::var("TARGET").expect("TARGET");
    let zig_target = zig_target(&target);
    let version_string = fs::read_to_string(vendored_dir.join("VERSION"))
        .expect("failed to read vendored libghostty-vt VERSION")
        .trim()
        .to_string();

    // Every Zig output and cache lives in OUT_DIR, fetched packages included:
    // Zig unpacks them beside build.zig, so it runs from a staged build root.
    // The vendored tree is only read, so a build from a read-only checkout or
    // sandbox writes nothing there or in the user's ~/.cache/zig.
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let zig_prefix = out_dir.join("zig-out");
    let build_root = out_dir.join("libghostty-vt");
    if let Err(err) = build_zig::stage_build_root(&vendored_dir, &build_root) {
        panic!(
            "failed to stage {} as a Zig build root in {}: {err}",
            vendored_dir.display(),
            build_root.display()
        );
    }
    let zig = build_zig::machine_zig().unwrap_or_else(|message| panic!("{message}"));
    let mut command = Command::new(&zig);
    command
        .arg("build")
        .arg("-Demit-lib-vt")
        .arg(format!("-Doptimize={optimize}"))
        .arg(format!("-Dsimd={simd}"))
        .arg(format!("-Dtarget={zig_target}"))
        .arg(format!("-Dversion-string={version_string}"))
        .arg("-Demit-xcframework=false")
        .arg("--prefix")
        .arg(&zig_prefix)
        .arg("--cache-dir")
        .arg(out_dir.join("zig-cache"))
        .arg("--global-cache-dir")
        .arg(out_dir.join("zig-global-cache"));
    // A package dir that holds every non-lazy pin builds offline: the one
    // LIBGHOSTTY_VT_ZIG_SYSTEM_DIR names, else the vendored or machine one.
    // Both defaults are only read. With none, Zig fetches as before.
    let system_dir = env::var_os("LIBGHOSTTY_VT_ZIG_SYSTEM_DIR")
        .map(PathBuf::from)
        .or_else(|| build_zig::default_system_dir(&vendored_dir));
    if let Some(system_dir) = &system_dir {
        command.arg("--system").arg(system_dir);
    }

    let status = match command.current_dir(&build_root).status() {
        Ok(status) => status,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            panic!(
                "zig not found (required Zig 0.16). Install Zig 0.16 and ensure `{}` is on PATH, or set ZIG to the zig binary.",
                zig.to_string_lossy()
            );
        }
        Err(err) => panic!("failed to execute zig build for vendored libghostty-vt: {err}"),
    };
    if !status.success() {
        match &system_dir {
            Some(system_dir) => panic!(
                "zig build for vendored libghostty-vt failed: {status} (--system {})",
                system_dir.display()
            ),
            None => panic!(
                "zig build for vendored libghostty-vt failed: {status}. No local Zig package \
                 dir holds every non-lazy pin ({}), so this build had to fetch; if the error \
                 above is a fetch failure, run scripts/build_vendored_libghostty_vt.sh to fill \
                 one, or set LIBGHOSTTY_VT_ZIG_SYSTEM_DIR to a complete Zig package dir.",
                missing_pins_report(&vendored_dir)
            ),
        }
    }

    // The installed archive is a Cargo-owned artifact, so cached build-script
    // output never names a source checkout that may be deleted.
    let archive_name = if target.contains("windows-msvc") {
        "ghostty-vt-static.lib"
    } else {
        "libghostty-vt.a"
    };
    let lib_dir = zig_prefix.join("lib");
    let static_lib = lib_dir.join(archive_name);
    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    if target.contains("apple-darwin") {
        println!("cargo:rustc-link-arg={}", static_lib.display());
    } else if target.contains("windows-msvc") {
        println!("cargo:rustc-link-lib=static=ghostty-vt-static");
    } else {
        println!("cargo:rustc-link-lib=static=ghostty-vt");
    }
}
