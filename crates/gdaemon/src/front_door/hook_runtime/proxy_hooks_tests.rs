//! The keep-original guards of the RTK rewrite (tests/workflows/test_proxy_hooks.py vectors).
//! Each test checks its controls before the commands its guard keeps.

use std::ffi::OsString;
use std::fs;
use std::time::{Duration, Instant};

use gobby_core::child::ProviderEnvironment;
use gobby_ingress::integrations::rtk::ProbeRunner;
use gobby_workflows::event::SessionSource;
use tempfile::TempDir;

use super::{
    ChildProbeRunner, detaches_shell_context, drops_package_manager_launcher, is_plausible_rewrite,
    is_refused_worktree_git_rewrite, pytest_collection_command,
};

#[test]
fn pytest_collection_runs_are_kept() {
    for command in [
        "echo pytest --co",
        "uv run echo pytest --co",
        "coverage run script.py --co",
        "pytest tests/x.py -q",
    ] {
        assert!(
            !pytest_collection_command(command),
            "{command:?} is no collection run"
        );
    }
    for command in [
        "pytest tests/e2e/test_live.py --collect-only -q",
        "uv run pytest tests/e2e/test_live.py --co -q",
        "python -m pytest --collect-only tests/e2e/test_live.py",
        "GOBBY_TEST_PROTECT=1 uv run pytest tests/e2e/test_live.py --collect-only -q",
    ] {
        assert!(
            pytest_collection_command(command),
            "{command:?} is a collection run"
        );
    }
}

#[test]
fn a_detached_shell_context_is_kept() {
    for (command, transformed) in [
        (
            "DATABASE_URL=postgresql://fixture@127.0.0.1:1/fixture GOBBY_TEST_PROTECT=1 uv run pytest tests/x.py -q",
            "DATABASE_URL=postgresql://fixture@127.0.0.1:1/fixture GOBBY_TEST_PROTECT=1 uv run rtk pytest tests/x.py -q",
        ),
        (
            "A=\"x y\" B=2 cargo test -p gobby-core",
            "A=\"x y\" B=2 rtk cargo test -p gobby-core",
        ),
        (
            "X=/some/path; git -C \"$X\" status",
            "X=/some/path; rtk git -C \"$X\" status",
        ),
        (
            "cd /some/path && git status",
            "cd /some/path && rtk git status",
        ),
        ("cdk deploy --all", "rtk cdk deploy --all"),
    ] {
        assert!(
            !detaches_shell_context(command, transformed),
            "{transformed:?} keeps the context of {command:?}"
        );
    }
    for command in [
        "X=/some/path; git -C \"$X\" status",
        "GOBBY_TEST_PROTECT=1 uv run pytest tests/x.py",
        "cd /some/path && git status",
    ] {
        let transformed = format!("rtk {command}");
        assert!(
            detaches_shell_context(command, &transformed),
            "{transformed:?} detaches the context of {command:?}"
        );
    }
}

#[test]
fn a_dropped_package_manager_launcher_is_kept() {
    for (command, transformed) in [
        (
            "npx vitest run tests/workflows/x.test.ts",
            "npx rtk vitest tests/workflows/x.test.ts",
        ),
        (
            "cd web && npx vitest run src/hooks",
            "cd web && npx rtk vitest src/hooks",
        ),
        (
            "npx tsc --noEmit && npx vitest run tests/workflows/x.test.ts",
            "npx rtk tsc --noEmit && npx rtk vitest tests/workflows/x.test.ts",
        ),
        (
            "bunx vitest run tests/x.test.ts",
            "rtk bunx vitest run tests/x.test.ts",
        ),
        ("pnpm install", "rtk pnpm install"),
        ("pnpm dlx some-cli --check", "pnpm dlx rtk some-cli --check"),
        ("npm exec tsc --noEmit", "npm exec rtk tsc --noEmit"),
        ("yarn dlx some-cli --check", "yarn dlx rtk some-cli --check"),
        (
            "bun x vitest run tests/x.test.ts",
            "rtk bun x vitest run tests/x.test.ts",
        ),
        ("cargo test", "rtk cargo test"),
    ] {
        assert!(
            !drops_package_manager_launcher(command, transformed),
            "{transformed:?} keeps the launchers of {command:?}"
        );
    }
    for (command, transformed) in [
        (
            "npx vitest run tests/workflows/x.test.ts",
            "rtk vitest tests/workflows/x.test.ts",
        ),
        (
            "pnpm exec vitest run tests/workflows/x.test.ts",
            "rtk vitest tests/workflows/x.test.ts",
        ),
        (
            "npm exec vitest run tests/workflows/x.test.ts",
            "rtk vitest tests/workflows/x.test.ts",
        ),
        (
            "cd web && npx vitest run src/hooks",
            "cd web && rtk vitest src/hooks",
        ),
        (
            "GOBBY_TEST_PROTECT=1 npx vitest run tests/workflows/x.test.ts",
            "GOBBY_TEST_PROTECT=1 rtk vitest tests/workflows/x.test.ts",
        ),
        (
            "npx tsc --noEmit && npx vitest run tests/workflows/x.test.ts",
            "npx rtk tsc --noEmit && rtk vitest tests/workflows/x.test.ts",
        ),
    ] {
        assert!(
            drops_package_manager_launcher(command, transformed),
            "{transformed:?} drops a launcher of {command:?}"
        );
    }
}

#[test]
fn implausible_rewrites_are_kept() {
    for transformed in ["rtk git status", "rtk cargo test\n\trtk ls", "rtk jqx ."] {
        assert!(
            is_plausible_rewrite(transformed),
            "{transformed:?} is accepted"
        );
    }
    for transformed in [
        "",
        "rtk: unsupported command",
        "[rtk: warning] no rewrite",
        "rtk error: failed",
        "rtk jq empty manifest.json",
        "uv run rtk jq empty manifest.json && rtk ruff check script.py",
        "command rtk jq empty manifest.json",
        "rtk /usr/bin/jq empty manifest.json",
        "X=1 rtk jq empty manifest.json",
        "env X=1 rtk jq empty manifest.json",
        "sudo rtk jq empty manifest.json",
        "rtk git status\u{7}",
    ] {
        assert!(
            !is_plausible_rewrite(transformed),
            "{transformed:?} is refused"
        );
    }
}

#[test]
fn claude_git_stays_bare_in_a_linked_worktree() -> std::io::Result<()> {
    let root = TempDir::new()?;
    let main = root.path().join("main");
    let admin = main.join(".git").join("worktrees").join("lane");
    fs::create_dir_all(&admin)?;
    let lane = root.path().join("lane");
    fs::create_dir_all(lane.join("src"))?;
    fs::write(lane.join(".git"), format!("gitdir: {}\n", admin.display()))?;
    let nested = lane.join("src");

    for (source, cwd, transformed) in [
        (
            SessionSource::Claude,
            Some(lane.as_path()),
            "rtk cargo test",
        ),
        (
            SessionSource::Claude,
            Some(main.as_path()),
            "rtk git status",
        ),
        (SessionSource::Claude, None, "rtk git status"),
        (SessionSource::Codex, Some(lane.as_path()), "rtk git status"),
    ] {
        assert!(
            !is_refused_worktree_git_rewrite(source, cwd, transformed),
            "{transformed:?} from {source:?} applies"
        );
    }
    for (cwd, transformed) in [
        (&lane, "rtk git add -A"),
        (&lane, "rtk git commit -m wip"),
        (&nested, "rtk git -C ../other status"),
    ] {
        assert!(
            is_refused_worktree_git_rewrite(SessionSource::Claude, Some(cwd), transformed),
            "{transformed:?} stays bare in the linked worktree"
        );
    }
    Ok(())
}

fn probe_runner(cutoff: Instant) -> ChildProbeRunner {
    ChildProbeRunner {
        cwd: std::env::temp_dir(),
        base: ProviderEnvironment::new(),
        cutoff,
    }
}

#[test]
fn an_expired_probe_budget_starts_no_child() -> std::io::Result<()> {
    let root = TempDir::new()?;
    let argv = |marker: &str| -> Vec<OsString> {
        ["/bin/sh", "-c", "/usr/bin/touch \"$0\"", marker]
            .map(OsString::from)
            .to_vec()
    };
    let control = root.path().join("control");
    let control_argv = argv(control.to_str().expect("utf-8 temp path"));
    let ran = probe_runner(Instant::now() + Duration::from_secs(30))
        .run(&control_argv, Duration::from_secs(10));
    assert!(ran.is_some(), "a live budget runs the probe");
    assert!(control.exists(), "a live budget starts the child");

    let marker = root.path().join("expired");
    let expired_argv = argv(marker.to_str().expect("utf-8 temp path"));
    let ran = probe_runner(Instant::now()).run(&expired_argv, Duration::from_secs(10));
    assert!(ran.is_none(), "an expired budget yields no probe");
    assert!(!marker.exists(), "an expired budget starts no child");
    Ok(())
}

#[test]
fn the_delivery_cutoff_ends_a_slow_probe() {
    let argv = ["/bin/sh", "-c", "exec /bin/sleep 5"].map(OsString::from);
    let started = Instant::now();
    let ran =
        probe_runner(started + Duration::from_millis(200)).run(&argv, Duration::from_secs(10));
    assert!(
        ran.is_none(),
        "a probe cut off by the delivery yields nothing"
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "the cutoff ends the probe before its own timeout: {:?}",
        started.elapsed()
    );
}

#[test]
fn an_unclassifiable_checkout_keeps_bare_git() -> std::io::Result<()> {
    let root = TempDir::new()?;
    // A `gitdir:` outside `.git/worktrees`: read as a plain file, the checkout is no linked
    // worktree, so the rewrite applies.
    let admin = root
        .path()
        .join("main")
        .join(".git")
        .join("modules")
        .join("lane");
    fs::create_dir_all(&admin)?;
    let gitdir = format!("gitdir: {}\n", admin.display());
    let plain = root.path().join("plain");
    fs::create_dir_all(&plain)?;
    fs::write(plain.join(".git"), &gitdir)?;
    #[cfg(unix)]
    let linked = {
        let target = root.path().join("gitdir-target");
        fs::write(&target, &gitdir)?;
        let linked = root.path().join("linked");
        fs::create_dir_all(&linked)?;
        std::os::unix::fs::symlink(&target, linked.join(".git"))?;
        linked
    };
    let oversized = root.path().join("oversized");
    fs::create_dir_all(&oversized)?;
    fs::write(
        oversized.join(".git"),
        format!("{gitdir}{}", " ".repeat(8192)),
    )?;

    assert!(
        !is_refused_worktree_git_rewrite(SessionSource::Claude, Some(&plain), "rtk git status"),
        "a plain gitdir file outside .git/worktrees lets the rewrite apply"
    );
    for cwd in [
        #[cfg(unix)]
        &linked,
        &oversized,
    ] {
        assert!(
            is_refused_worktree_git_rewrite(SessionSource::Claude, Some(cwd), "rtk git status"),
            "{cwd:?} cannot be classified, so bare git stays"
        );
    }
    Ok(())
}
