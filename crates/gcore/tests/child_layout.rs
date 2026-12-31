//! Inventory of the shared child engine: the watchdog lives in `gobby_core::child` behind its own
//! feature, ACP reaches it from there, and every child source file keeps to its line budget.

use std::path::{Path, PathBuf};

fn crates() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the crates directory")
        .to_owned()
}

fn source(relative: &str) -> Option<String> {
    std::fs::read_to_string(crates().join(relative)).ok()
}

/// The production line budgets of `plan.md` (S13-CHILDTREE), each below the 1,000-line ceiling.
const BUDGETS: [(&str, usize); 14] = [
    ("gcore/src/child.rs", 300),
    ("gcore/src/child/env.rs", 300),
    ("gcore/src/child/watchdog.rs", 350),
    ("gcore/src/child/unix.rs", 850),
    ("gcore/src/child/windows.rs", 850),
    ("gcore/src/child/windows_spawn.rs", 550),
    ("gcore/src/child/run.rs", 450),
    ("gcore/src/child/run/blocking.rs", 150),
    ("gcore/src/child/cleanup.rs", 300),
    ("gcore/src/child/cleanup/duty.rs", 150),
    ("gcore/src/child/staged.rs", 200),
    ("gcore/src/child/staged/feed.rs", 50),
    ("gcore/src/child/staged/gate.rs", 75),
    ("gcore/src/child/staged/tap.rs", 100),
];

/// The files the extraction creates.
const EXTRACTED: [&str; 4] = [
    "gcore/src/child.rs",
    "gcore/src/child/unix.rs",
    "gcore/src/child/windows.rs",
    "gcore/src/child/watchdog.rs",
];

#[test]
fn shared_engine_owns_acp_provider() {
    for file in EXTRACTED {
        assert!(
            crates().join(file).is_file(),
            "{file}: the shared engine is not extracted"
        );
    }
    for moved in [
        "gcore/src/acp/supervisor.rs",
        "gcore/src/acp/supervisor_windows.rs",
    ] {
        assert!(
            !crates().join(moved).exists(),
            "{moved}: ACP still carries its own watchdog"
        );
    }
    let acp = source("gcore/src/acp/mod.rs").unwrap_or_default();
    assert!(
        acp.contains("crate::child"),
        "ACP must launch through the shared engine"
    );
    let lib = source("gcore/src/lib.rs").unwrap_or_default();
    assert!(
        lib.contains("#[cfg(feature = \"child-process\")]\npub mod child;"),
        "gobby_core::child must be public behind the child-process feature"
    );
    let manifest = source("gcore/Cargo.toml").unwrap_or_default();
    assert!(
        manifest.contains("child-process = [")
            && manifest.contains("acp-client = [\"child-process\""),
        "acp-client must enable the child-process feature"
    );
    let daemon = source("gdaemon/Cargo.toml").unwrap_or_default();
    let core = daemon
        .lines()
        .find(|line| line.starts_with("gobby-core = "))
        .unwrap_or_default();
    assert!(
        core.contains("\"child-process\""),
        "gdaemon must enable child-process for its private watchdog arm: {core}"
    );
}

#[test]
fn child_targets_respect_repo_source_guards() {
    for file in EXTRACTED {
        assert!(crates().join(file).is_file(), "{file}: missing");
    }
    for (file, budget) in BUDGETS {
        if let Some(text) = source(file) {
            let lines = text.lines().count();
            assert!(
                lines <= budget,
                "{file}: {lines} lines over its {budget}-line budget"
            );
        }
    }
    let mut files = vec![crates().join("gdaemon/src/main.rs")];
    if let Ok(entries) = std::fs::read_dir(crates().join("gcore/src/child")) {
        files.extend(entries.filter_map(|entry| entry.ok().map(|entry| entry.path())));
    }
    for path in files
        .iter()
        .filter(|path| path.extension().is_some_and(|ext| ext == "rs"))
    {
        let lines = std::fs::read_to_string(path).map(|text| text.lines().count());
        assert!(
            lines.as_ref().is_ok_and(|lines| *lines < 1_000),
            "{}: {lines:?} lines reach the 1,000-line ceiling",
            path.display()
        );
    }
}
