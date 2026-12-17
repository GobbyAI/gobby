use std::fs;
use std::path::Path;
use std::process::Command;

use super::workspace_source_identity;

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn write(root: &Path, path: &str, contents: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn workspace() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    write(
        root.path(),
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/*\"]\n",
    );
    for name in [
        "gcode",
        "gdaemon",
        "ghook",
        "gclient",
        "gmcp",
        "gterminal",
        "gcore",
    ] {
        let dependencies = match name {
            "gcore" => "",
            "gclient" => {
                "\n[dependencies]\ngobby-core = { path = \"../gcore\" }\ngobby-terminal = { path = \"../gterminal\" }\n"
            }
            _ => "\n[dependencies]\ngobby-core = { path = \"../gcore\" }\n",
        };
        write(
            root.path(),
            &format!("crates/{name}/Cargo.toml"),
            &format!("[package]\nname = \"{name}\"\nversion = \"1.0.0\"\n{dependencies}"),
        );
        write(
            root.path(),
            &format!("crates/{name}/src/lib.rs"),
            "pub fn initial() {}\n",
        );
    }
    git(root.path(), &["init", "-q"]);
    root
}

#[test]
fn matches_the_six_python_promotion_goldens() {
    let root = workspace();
    // These hashes and the fixture above are from tests/install/test_promotion_goldens.py.
    for (name, expected) in [
        (
            "gclient",
            "2d51d9d6e0ea216605b899821ef29630a62231abd9bab0087a044e12a7aa7c40",
        ),
        (
            "gcode",
            "04f71cb7435ba9c5595b1b1e755a1d86c12a5523920b2e4a882241561eb2e157",
        ),
        (
            "gdaemon",
            "01d60c3d3923bccab099c8c82633c7525734b5b99f585cf74354b28c73b43d36",
        ),
        (
            "ghook",
            "2452997e5fff0daf6832ddbbfc689f1badc8a349d1222307544d9a71c9ebbc16",
        ),
        (
            "gmcp",
            "bbea242649543747cbe0f9ac9fc3ee0d0c3578b512db57103e37dbd778b5e34f",
        ),
        (
            "gterm",
            "9ee556709bceff51af217f93436f8a8ab933d92b29bab6f1930b8d035106d254",
        ),
    ] {
        assert_eq!(
            workspace_source_identity(root.path(), name).as_deref(),
            Ok(expected),
            "{name}"
        );
    }
}

#[test]
fn includes_workspace_inherited_and_target_build_paths_but_excludes_dev_paths() {
    let root = workspace();
    write(
        root.path(),
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\nshared = { path = \"crates/gcore\" }\n",
    );
    write(
        root.path(),
        "crates/gdaemon/Cargo.toml",
        "[package]\nname = \"gdaemon\"\nversion = \"1.0.0\"\n[dependencies]\nshared.workspace = true\n[target.'cfg(unix)'.build-dependencies]\nrunner = { path = \"../gcode\" }\n[dev-dependencies]\nfixture = { path = \"../ghook\" }\n",
    );
    let fingerprint = || workspace_source_identity(root.path(), "gdaemon").unwrap();
    let original = fingerprint();
    write(
        root.path(),
        "crates/ghook/src/lib.rs",
        "pub fn irrelevant() {}\n",
    );
    assert_eq!(fingerprint(), original);
    write(
        root.path(),
        "crates/gcore/src/lib.rs",
        "pub fn inherited() {}\n",
    );
    let inherited = fingerprint();
    assert_ne!(inherited, original);
    write(
        root.path(),
        "crates/gcode/src/lib.rs",
        "pub fn build() {}\n",
    );
    assert_ne!(fingerprint(), inherited);
}

#[test]
fn includes_visible_production_files_and_literal_embedded_inputs() {
    let root = workspace();
    write(root.path(), ".gitignore", "*.ignored\n");
    write(
        root.path(),
        "crates/gdaemon/Cargo.toml",
        "[package]\nname = \"gdaemon\"\nversion = \"1.0.0\"\n[package.metadata.gobby]\nembedded = [\"docs/data[1].json\"]\n",
    );
    write(root.path(), "docs/data[1].json", "declared");
    write(root.path(), "crates/gdaemon/src/tracked.ignored", "tracked");
    git(
        root.path(),
        &["add", "-f", "crates/gdaemon/src/tracked.ignored"],
    );
    let fingerprint = || workspace_source_identity(root.path(), "gdaemon").unwrap();
    let original = fingerprint();
    write(root.path(), "docs/data1.json", "glob-like sibling");
    write(root.path(), "crates/gdaemon/src/tests.rs", "test only");
    write(
        root.path(),
        "crates/gdaemon/examples/example.rs",
        "example only",
    );
    write(
        root.path(),
        "crates/gdaemon/src/generated.ignored",
        "ignored",
    );
    assert_eq!(fingerprint(), original);
    write(
        root.path(),
        "crates/gdaemon/src/fresh.rs",
        "visible untracked",
    );
    let untracked = fingerprint();
    assert_ne!(untracked, original);
    write(
        root.path(),
        "crates/gdaemon/src/tracked.ignored",
        "tracked update",
    );
    let tracked = fingerprint();
    assert_ne!(tracked, untracked);
    write(root.path(), "docs/data[1].json", "embedded update");
    assert_ne!(fingerprint(), tracked);
}

#[test]
fn includes_only_reachable_lock_entries_and_selects_the_named_version() {
    let root = workspace();
    let lock = r#"version = 4
[[package]]
name = "gdaemon"
version = "1.0.0"
dependencies = ["dep 1.0.0"]
[[package]]
name = "dep"
version = "1.0.0"
checksum = "reachable-prev"
[[package]]
name = "dep"
version = "2.0.0"
checksum = "unreachable-prev"
"#;
    write(root.path(), "Cargo.lock", lock);
    let fingerprint = || workspace_source_identity(root.path(), "gdaemon").unwrap();
    let original = fingerprint();
    write(
        root.path(),
        "Cargo.lock",
        &lock.replace("unreachable-prev", "unreachable-next"),
    );
    assert_eq!(fingerprint(), original);
    write(
        root.path(),
        "Cargo.lock",
        &lock.replace("\"reachable-prev\"", "\"reachable-next\""),
    );
    assert_ne!(fingerprint(), original);
}

#[test]
fn refuses_parent_escape_from_a_path_dependency() {
    let root = workspace();
    write(
        root.path(),
        "crates/gdaemon/Cargo.toml",
        "[package]\nname = \"gdaemon\"\nversion = \"1.0.0\"\n[dependencies]\noutside = { path = \"../../../outside\" }\n",
    );
    let error = workspace_source_identity(root.path(), "gdaemon").unwrap_err();
    assert!(
        error.contains("path dependency leaves the workspace"),
        "{error}"
    );
}

#[test]
fn refuses_an_embedded_path_without_a_visible_file() {
    let root = workspace();
    write(
        root.path(),
        "crates/gdaemon/Cargo.toml",
        "[package]\nname = \"gdaemon\"\nversion = \"1.0.0\"\n[package.metadata.gobby]\nembedded = [\"missing.json\"]\n",
    );
    let error = workspace_source_identity(root.path(), "gdaemon").unwrap_err();
    assert_eq!(
        error,
        "embedded path missing.json names no file in the checkout"
    );
}

#[cfg(unix)]
#[test]
fn hashes_git_visible_symlinks_to_regular_files() {
    let root = workspace();
    let outside = tempfile::tempdir().unwrap();
    write(root.path(), "shared/input.rs", "linked source");
    let fingerprint = || workspace_source_identity(root.path(), "gdaemon").unwrap();
    let original = fingerprint();
    std::os::unix::fs::symlink(
        root.path().join("shared/input.rs"),
        root.path().join("crates/gdaemon/src/link.rs"),
    )
    .unwrap();
    let linked = fingerprint();
    assert_ne!(linked, original);
    write(root.path(), "shared/input.rs", "changed linked source");
    let changed = fingerprint();
    assert_ne!(changed, linked);
    write(outside.path(), "input.rs", "outside the workspace");
    std::os::unix::fs::symlink(
        outside.path().join("input.rs"),
        root.path().join("crates/gdaemon/src/external.rs"),
    )
    .unwrap();
    let external = fingerprint();
    assert_ne!(external, changed);
    write(outside.path(), "input.rs", "changed external source");
    assert_ne!(fingerprint(), external);
}

#[cfg(unix)]
#[test]
fn refuses_a_git_visible_symlink_to_a_non_regular_target() {
    let root = workspace();
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(
        outside.path(),
        root.path().join("crates/gdaemon/src/directory.rs"),
    )
    .unwrap();
    let error = workspace_source_identity(root.path(), "gdaemon").unwrap_err();
    assert_eq!(
        error,
        "crates/gdaemon/src/directory.rs: release input is not a regular file"
    );
}

#[test]
fn hashes_reachable_lock_packages_with_python_json_bytes() {
    let root = workspace();
    write(
        root.path(),
        "Cargo.lock",
        "[[package]]\nname = \"gdaemon\"\nversion = \"1.0.0\"\ndependencies = [\"dep 1.0.0\"]\n\
         [[package]]\nversion = \"1.0.0\"\nname = \"dep\"\nsource = \"git+https://example.invalid/café🎵\"\n",
    );
    assert_eq!(
        workspace_source_identity(root.path(), "gdaemon").as_deref(),
        Ok("f2b20747f3d5a3ca745e79acb45b5a837b591058284946ea5cdf3068fa903c60"),
    );
}

#[cfg(unix)]
#[test]
fn derives_the_workspace_identity_during_release_admission() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::SystemTime;

    use super::super::native::{AdmissionRequest, admit_workspace_binary_release};

    let root = workspace();
    let output = tempfile::tempdir().unwrap();
    write(
        output.path(),
        "candidate",
        "#!/bin/sh\nprintf 'gdaemon 1.0.0\\n'\n",
    );
    let candidate = output.path().join("candidate");
    fs::set_permissions(&candidate, fs::Permissions::from_mode(0o700)).unwrap();
    let result = admit_workspace_binary_release(
        root.path(),
        AdmissionRequest {
            name: "gdaemon",
            candidate: &candidate,
            bin_dir: output.path(),
            workspace: true,
            source_identity: None,
            hold_token: None,
            now: SystemTime::UNIX_EPOCH,
        },
    )
    .unwrap();
    assert_eq!(
        result.source_identity,
        workspace_source_identity(root.path(), "gdaemon").unwrap()
    );
    assert_eq!(result.version, "1.0.0");
}
