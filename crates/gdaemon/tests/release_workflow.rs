use std::fs;
use std::path::Path;

#[test]
fn release_workflow_builds_and_packages_gdaemon() {
    let workflow_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.github/workflows/release-gdaemon.yml");
    let workflow = fs::read_to_string(&workflow_path)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", workflow_path.display()));

    for required in [
        "tags:\n      - \"gdaemon-v*\"",
        "cargo clippy -p gobby-daemon --all-targets -- -D warnings",
        "cargo nextest run --profile ci -p gobby-daemon",
        "cargo build --release --target ${{ matrix.target }} -p gobby-daemon",
        "gh release create \"$tag\"",
        ".sha256",
    ] {
        assert!(
            workflow.contains(required),
            "release-gdaemon.yml is missing required contract: {required}"
        );
    }

    assert!(
        !workflow.contains("--no-default-features"),
        "release-gdaemon.yml must check gdaemon with its default features only"
    );
    assert!(!workflow.contains("cargo publish"));
    assert!(!workflow.contains("\n  publish:"));
    let manifest = include_str!("../Cargo.toml");
    assert!(manifest.lines().any(|line| line == "publish = false"));

    for target in [
        "x86_64-unknown-linux-gnu",
        "aarch64-unknown-linux-gnu",
        "x86_64-apple-darwin",
        "aarch64-apple-darwin",
        "x86_64-pc-windows-msvc",
        "aarch64-pc-windows-msvc",
    ] {
        assert!(
            workflow.contains(target),
            "release-gdaemon.yml is missing target {target}"
        );
    }

    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    check_actions_are_pinned(&workflow, |action| {
        fs::read_to_string(repository.join(action).join("action.yml")).ok()
    })
    .unwrap_or_else(|error| panic!("release-gdaemon.yml: {error}"));
}

/// Every action must name a full commit SHA. The repository's own actions run from the
/// checked-out commit, so they name none; the actions they use must.
fn check_actions_are_pinned(
    workflow: &str,
    read_local_action: impl Fn(&str) -> Option<String>,
) -> Result<(), String> {
    for action in used_actions(workflow) {
        if !action.starts_with("./.github/actions/") || action.contains("..") {
            check_pinned(action)?;
            continue;
        }
        let definition = read_local_action(action)
            .ok_or_else(|| format!("local action has no readable action.yml: {action}"))?;
        for nested in used_actions(&definition) {
            check_pinned(nested).map_err(|error| format!("{action}: {error}"))?;
        }
    }
    Ok(())
}

fn used_actions(yaml: &str) -> impl Iterator<Item = &str> {
    yaml.lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_once("uses:"))
        .map(|(_, action)| action.trim().trim_matches(['"', '\'']))
}

fn check_pinned(action: &str) -> Result<(), String> {
    let pinned = action.rsplit_once('@').is_some_and(|(_, reference)| {
        reference.len() == 40 && reference.bytes().all(|byte| byte.is_ascii_hexdigit())
    });
    if pinned {
        Ok(())
    } else {
        Err(format!("action must use a full commit SHA: {action}"))
    }
}

#[test]
fn unpinned_actions_are_refused_in_the_workflow_and_in_local_actions() {
    const PINNED: &str = "      - uses: owner/tool@0123456789abcdef0123456789abcdef01234567\n";
    const UNPINNED: &str = "      - uses: owner/tool@v4\n";
    const LOCAL: &str = "        uses: ./.github/actions/store\n";
    let check = |workflow: &str, definition: Option<&str>| {
        check_actions_are_pinned(workflow, |_| definition.map(str::to_owned))
    };

    assert_eq!(check(PINNED, None), Ok(()));
    assert_eq!(check(LOCAL, Some(PINNED)), Ok(()));

    for (case, workflow, definition) in [
        ("unpinned in the workflow", UNPINNED, None),
        ("unpinned in the local action", LOCAL, Some(UNPINNED)),
        ("local action without a definition", LOCAL, None),
        ("local action inside a local action", LOCAL, Some(LOCAL)),
        (
            "another relative path",
            "uses: ./tools/store\n",
            Some(PINNED),
        ),
        (
            "a path that leaves the actions folder",
            "uses: ./.github/actions/../../tools/store\n",
            Some(PINNED),
        ),
    ] {
        assert!(check(workflow, definition).is_err(), "{case} was accepted");
    }
}

#[test]
fn release_workflow_publishes_node_bundles() {
    let workflow = include_str!("../../../.github/workflows/release-gdaemon.yml");
    let (_, jobs) = workflow.split_once("\n  prepare-bundles:\n").unwrap();
    let (prepare, jobs) = jobs.split_once("\n  probe-bundles:\n").unwrap();
    let (probe, release) = jobs.split_once("\n  release:\n").unwrap();
    let (seal, signing) = release.split_once("- name: Sign checksums").unwrap();
    let (signing, upload) = signing.split_once("- name: Create GitHub Release").unwrap();
    assert!(prepare.contains("contents: read"));
    assert!(prepare.contains("node_bundle.sh\" prepare --tag \"$tag\""));
    assert!(probe.contains("node_bundle.sh\" probe --tag \"$tag\""));
    assert!(probe.contains("contents: read"));
    for job in [prepare, probe] {
        assert!(!job.contains("GOBBY_RELEASE_SIGNING_KEY"));
        assert!(!job.contains("environment: release"));
    }
    assert!(seal.contains("- name: Generate SHA-256 checksums"));
    assert!(seal.contains("node_bundle.sh\" seal --tag \"$tag\""));
    assert!(seal.contains("needs.prepare-bundles.outputs.manifest-sha256"));
    assert!(!release.contains("node_bundle.sh\" prepare"));
    assert!(!release.contains("node_bundle.sh\" probe"));
    for step in [signing, upload] {
        assert!(step.contains("gobby-node-*.tar.gz"));
        assert!(step.contains("node-release.json node-release.json.sig"));
    }
}
