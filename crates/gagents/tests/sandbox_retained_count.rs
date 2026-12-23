//! The count Python's `record_sandbox_retention` (src/gobby/agents/sandbox_reaper.py:379-402)
//! stores beside a reaped run's retained violation log. It runs `sandbox_record` over the
//! retention patch alone, so the count comes from the retained log when `_trusted_path`
//! admits it under `<gobby_home>/logs/sandbox-violations` (_sandbox_records.py:89-91,
//! 130-141), capped by `_count_violation_lines` (:237-265), and is zero otherwise.

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use gobby_agents::retained_violation_count;
use gobby_agents::termination::SandboxViolations;
use tempfile::TempDir;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// A daemon home with its 0700 retention directory, as the reaper creates it.
fn home() -> TestResult<(TempDir, PathBuf)> {
    let home = TempDir::new()?;
    let retention = home.path().join("logs").join("sandbox-violations");
    fs::create_dir_all(&retention)?;
    #[cfg(unix)]
    fs::set_permissions(&retention, fs::Permissions::from_mode(0o700))?;
    Ok((home, retention))
}

fn write_log(path: &Path, body: &str) -> TestResult {
    fs::write(path, body)?;
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

fn text(path: &Path) -> &str {
    path.to_str().expect("utf-8 fixture path")
}

#[test]
fn retained_log_counts_nonblank_lines() -> TestResult {
    let (home, retention) = home()?;
    let log = retention.join("run-a.jsonl");
    write_log(&log, "{\"a\":1}\n\n  \t\n{\"b\":2}\n{\"c\":3}")?;
    assert_eq!(
        retained_violation_count(home.path(), text(&log)),
        SandboxViolations {
            count: 3,
            truncated: false,
        }
    );
    Ok(())
}

#[test]
fn retained_log_beyond_cap_is_truncated() -> TestResult {
    let (home, retention) = home()?;
    let log = retention.join("run-b.jsonl");
    write_log(&log, &"{}\n".repeat(10_001))?;
    assert_eq!(
        retained_violation_count(home.path(), text(&log)),
        SandboxViolations {
            count: 10_000,
            truncated: true,
        }
    );
    Ok(())
}

#[test]
fn retained_log_at_cap_is_not_truncated() -> TestResult {
    let (home, retention) = home()?;
    let log = retention.join("run-c.jsonl");
    write_log(&log, &"{}\n".repeat(10_000))?;
    assert_eq!(
        retained_violation_count(home.path(), text(&log)),
        SandboxViolations {
            count: 10_000,
            truncated: false,
        }
    );
    Ok(())
}

#[test]
fn retained_log_below_retention_root_counts() -> TestResult {
    let (home, retention) = home()?;
    let nested = retention.join("nested");
    fs::create_dir(&nested)?;
    #[cfg(unix)]
    fs::set_permissions(&nested, fs::Permissions::from_mode(0o700))?;
    let log = nested.join("run-d.jsonl");
    write_log(&log, "{}\n{}\n")?;
    assert_eq!(
        retained_violation_count(home.path(), text(&log)),
        SandboxViolations {
            count: 2,
            truncated: false,
        }
    );
    Ok(())
}

/// Born passing: an untrusted path counts zero.
#[test]
fn retained_log_outside_retention_root_counts_zero() -> TestResult {
    let (home, _retention) = home()?;
    let outside = home.path().join("logs").join("run-e.jsonl");
    write_log(&outside, "{}\n{}\n")?;
    assert_eq!(
        retained_violation_count(home.path(), text(&outside)),
        SandboxViolations {
            count: 0,
            truncated: false,
        }
    );
    Ok(())
}

/// Born passing: a symlinked path counts zero.
#[cfg(unix)]
#[test]
fn symlinked_retained_log_counts_zero() -> TestResult {
    let (home, retention) = home()?;
    let target = retention.join("real.jsonl");
    write_log(&target, "{}\n{}\n")?;
    let link = retention.join("run-f.jsonl");
    symlink(&target, &link)?;
    assert_eq!(
        retained_violation_count(home.path(), text(&link)),
        SandboxViolations {
            count: 0,
            truncated: false,
        }
    );
    Ok(())
}
