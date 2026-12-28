use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use crate::logging::classify::NATIVE_WARNING_ROOTS;

// These roots already emit tracing warnings and are queued for review in #27321.
const PENDING_TRACING: &[&str] = &[
    "gobby_agents",
    "gobby_ai",
    "gobby_comms",
    "gobby_cron",
    "gobby_workflows",
];

// These roots currently emit through the log facade. Conversion belongs to #27322.
const PENDING_LOG: &[&str] = &[
    "gobby_code",
    "gobby_codeindex",
    "gobby_core",
    "gobby_memory",
    "gobby_projects",
];

const NO_NATIVE_WARNINGS: &[&str] = &[
    "gobby_assets",
    "gobby_chat",
    "gobby_maintenance",
    "gobby_obs",
    "gobby_pipelines",
    "gobby_plans",
    "gobby_runtime",
    "gobby_skills",
    "gobby_source",
    "gobby_templates",
    "gobby_terminals",
    "gobby_voice",
    "gobby_voice_wire",
];

fn cargo_output(args: &[&str]) -> Vec<u8> {
    let output = Command::new(env!("CARGO"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(args)
        .output()
        .expect("run Cargo");
    assert!(
        output.status.success(),
        "Cargo {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

#[test]
fn every_linked_workspace_root_has_a_warning_routing_disposition() {
    // Use the daemon's normal tree for reachability and metadata for actual target names.
    // Workspace-wide metadata resolution can unify features from unrelated dev targets.
    let tree = String::from_utf8(cargo_output(&[
        "tree",
        "--locked",
        "--offline",
        "-p",
        "gobby-daemon",
        "-e",
        "normal",
        "--prefix",
        "none",
    ]))
    .expect("Cargo tree is UTF-8");
    let linked_dirs: BTreeSet<_> = tree
        .lines()
        .filter_map(|line| line.trim_end_matches(" (*)").rsplit_once(" ("))
        .filter_map(|(_, path)| path.strip_suffix(')'))
        .map(Path::new)
        .collect();
    let metadata: serde_json::Value = serde_json::from_slice(&cargo_output(&[
        "metadata",
        "--format-version",
        "1",
        "--no-deps",
        "--locked",
        "--offline",
    ]))
    .expect("Cargo metadata is JSON");

    let actual: BTreeSet<_> = metadata["packages"]
        .as_array()
        .expect("workspace packages")
        .iter()
        .filter(|package| {
            let manifest = Path::new(package["manifest_path"].as_str().expect("manifest path"));
            linked_dirs.contains(manifest.parent().expect("package directory"))
        })
        .flat_map(|package| {
            package["targets"]
                .as_array()
                .expect("package targets")
                .iter()
                .filter(move |target| {
                    let kinds = target["kind"].as_array().expect("target kinds");
                    let source = Path::new(target["src_path"].as_str().expect("target source"));
                    // The daemon package also declares an integration-test fixture binary.
                    let daemon_bin = package["name"] == "gobby-daemon"
                        && source.starts_with(Path::new(env!("CARGO_MANIFEST_DIR")).join("src"));
                    kinds.iter().any(|kind| {
                        matches!(kind.as_str(), Some("lib" | "rlib" | "proc-macro"))
                            || (kind == "bin" && daemon_bin)
                    })
                })
                .map(|target| target["name"].as_str().expect("target name"))
        })
        .collect();

    let listed = [
        NATIVE_WARNING_ROOTS,
        PENDING_TRACING,
        PENDING_LOG,
        NO_NATIVE_WARNINGS,
    ];
    let expected: BTreeSet<_> = listed
        .iter()
        .flat_map(|roots| roots.iter().copied())
        .collect();
    let root_count: usize = listed.iter().map(|roots| roots.len()).sum();
    assert_eq!(expected.len(), root_count);
    assert_eq!(
        actual, expected,
        "review new roots and remove stale entries"
    );
}
