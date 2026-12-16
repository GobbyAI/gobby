use std::fs::{self, FileTimes};
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime};

use gobby_daemon::agent_workspace_maintenance::run_workspace_cron;

fn git(git_dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    let output = Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(args)
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}

#[tokio::test]
async fn workspace_backup_commits_eligible_files_and_isolates_a_failed_project()
-> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let broken = root.path().join("broken");
    let anchor = root.path().join("healthy");
    let seat = anchor.join("seat/session-12");
    fs::create_dir_all(&broken)?;
    fs::create_dir_all(seat.join("target-fixture"))?;
    let external = root.path().join("outside.txt");
    fs::write(&external, "outside the workspace")?;
    symlink(&external, broken.join("README.md"))?;
    symlink(&external, seat.join("link.txt"))?;
    fs::write(seat.join("notes.txt"), "notes for the next session")?;
    fs::write(seat.join("large.txt"), vec![b'x'; (1 << 20) + 1])?;
    fs::write(seat.join("auth.json"), "fixture authorization data")?;
    fs::write(seat.join("target-fixture/output"), "fixture build output")?;

    let summary = run_workspace_cron(root.path()).await?;

    assert_eq!(summary, "agent workspaces: 1 committed, 1 failed");
    let git_dir = root.path().join("healthy.git");
    assert!(!anchor.join(".git").exists());
    assert_eq!(
        git(&git_dir, &["ls-tree", "-r", "--name-only", "HEAD"])?,
        "README.md\nseat/session-12/notes.txt\n"
    );
    assert_eq!(
        git(&git_dir, &["log", "-1", "--format=%s"])?.trim(),
        "agents-ws: timer seat"
    );
    assert_eq!(fs::read_to_string(external)?, "outside the workspace");

    git(
        &git_dir,
        &[
            "--work-tree",
            anchor
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("non-UTF-8 test workspace"))?,
            "add",
            "--force",
            "--",
            "seat/session-12/large.txt",
        ],
    )?;
    fs::write(seat.join("notes.txt"), "updated eligible notes")?;
    assert_eq!(
        run_workspace_cron(root.path()).await?,
        "agent workspaces: 1 committed, 1 failed"
    );
    assert_eq!(
        git(&git_dir, &["show", "HEAD:seat/session-12/notes.txt"])?,
        "updated eligible notes"
    );
    assert_eq!(
        git(&git_dir, &["ls-files"])?,
        "README.md\nseat/session-12/notes.txt\n"
    );

    fs::write(seat.join("large.txt"), "now eligible")?;
    fs::remove_file(seat.join("notes.txt"))?;
    let summary = run_workspace_cron(root.path()).await?;

    assert_eq!(summary, "agent workspaces: 1 committed, 1 failed");
    assert_eq!(
        git(&git_dir, &["ls-tree", "-r", "--name-only", "HEAD"])?,
        "README.md\nseat/session-12/large.txt\n"
    );
    Ok(())
}

#[tokio::test]
async fn workspace_backup_runs_weekly_gc_even_without_new_commits() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    fs::create_dir(root.path().join("project"))?;

    assert_eq!(
        run_workspace_cron(root.path()).await?,
        "agent workspaces: 1 committed, 0 failed"
    );
    let stamp = root.path().join("project.git/gobby-gc-stamp");
    let recent = fs::metadata(&stamp)?.modified()?;

    assert_eq!(
        run_workspace_cron(root.path()).await?,
        "agent workspaces: 0 committed, 0 failed"
    );
    assert_eq!(fs::metadata(&stamp)?.modified()?, recent);

    let eight_days_ago = SystemTime::now() - Duration::from_secs(8 * 24 * 60 * 60);
    fs::File::options()
        .write(true)
        .open(&stamp)?
        .set_times(FileTimes::new().set_modified(eight_days_ago))?;

    assert_eq!(
        run_workspace_cron(root.path()).await?,
        "agent workspaces: 0 committed, 0 failed"
    );
    assert!(fs::metadata(&stamp)?.modified()? > eight_days_ago);
    Ok(())
}
