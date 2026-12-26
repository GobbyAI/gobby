use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use gobby_core::installed_set::{self, Identity};

const CHECKOUT_PIN: &str = "src/gobby/storage/schema_expected_identity.json";
const DEFAULT_IDENTITY: &str =
    include_str!("../../../../../src/gobby/storage/schema_expected_identity.json");
const WORKTREE_OVERRIDE: &str = "GOBBY_ALLOW_WORKTREE_DAEMON";

pub(super) fn candidate_identity(
    binary: &Path,
    expected: Option<&str>,
) -> Result<Identity, String> {
    let candidate = installed_set::probe_member(binary, "gdaemon")
        .map_err(|_| "candidate gdaemon cannot be verified: schema identity probe failed")?;
    let expected = parse_identity(expected.unwrap_or(DEFAULT_IDENTITY).as_bytes())
        .map_err(|error| format!("candidate gdaemon cannot be verified: {error}"))?;
    if candidate != expected {
        return Err(format!(
            "candidate gdaemon identity {} does not match the checkout pin {}",
            describe_identity(&candidate),
            describe_identity(&expected)
        ));
    }
    Ok(candidate)
}

pub(super) fn check_checkout_pin(
    checkout: &Path,
    current: Option<&Identity>,
) -> Result<(), String> {
    let Some(current) = current else {
        return Ok(());
    };
    let bytes = match fs::read(checkout.join(CHECKOUT_PIN)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err("checkout schema identity pin is unreadable".to_owned()),
    };
    let expected = parse_identity(&bytes)?;
    if current != &expected {
        return Err(format!(
            "installed gdaemon carries schema identity {}, which is not this checkout's {}",
            describe_identity(current),
            describe_identity(&expected)
        ));
    }
    Ok(())
}

pub(super) fn check_worktree(checkout: &Path) -> Result<(), String> {
    if std::env::var_os(WORKTREE_OVERRIDE).as_deref() == Some("1".as_ref()) {
        return Ok(());
    }
    let Some(main) = main_checkout(checkout) else {
        return Ok(());
    };
    Err(format!(
        "Refusing to start the Gobby daemon from linked worktree {}: startup syncs this \
         checkout's bundled templates into the shared database. Start it from the main checkout \
         {} instead, or set {WORKTREE_OVERRIDE}=1 to override deliberately.",
        checkout.display(),
        main.display()
    ))
}

fn main_checkout(checkout: &Path) -> Option<PathBuf> {
    let metadata = fs::read_to_string(checkout.join(".git")).ok()?;
    let git_dir = Path::new(metadata.trim().strip_prefix("gitdir:")?.trim());
    let git_dir = if git_dir.is_absolute() {
        git_dir.to_path_buf()
    } else {
        checkout.join(git_dir).canonicalize().ok()?
    };
    let worktrees = git_dir.parent()?;
    let git = worktrees.parent()?;
    if worktrees.file_name()? != "worktrees" || git.file_name()? != ".git" {
        return None;
    }
    Some(git.parent()?.to_path_buf())
}

fn parse_identity(bytes: &[u8]) -> Result<Identity, String> {
    let value = serde_json::from_slice(bytes)
        .map_err(|_| "schema identity must be a valid JSON object".to_owned())?;
    installed_set::validate_identity(&value)
}

fn describe_identity(identity: &Identity) -> String {
    let version = &identity["latest_version"];
    let checksum: String = identity["latest_checksum"]
        .as_str()
        .unwrap_or_default()
        .chars()
        .take(12)
        .collect();
    format!("v{version} ({checksum})")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_candidate_must_match_its_identity() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir()?;
        let candidate = directory.path().join("gdaemon");
        fs::write(
            &candidate,
            format!("#!/bin/sh\nprintf '%s\\n' '{}'\n", DEFAULT_IDENTITY.trim()),
        )?;
        fs::set_permissions(&candidate, fs::Permissions::from_mode(0o700))?;
        let same = parse_identity(DEFAULT_IDENTITY.as_bytes()).map_err(anyhow::Error::msg)?;
        assert_eq!(candidate_identity(&candidate, None), Ok(same.clone()));

        let mut different = same;
        different.insert("latest_checksum".to_owned(), "different".into());
        let pin = serde_json::to_string(&different)?;
        let refusal = candidate_identity(&candidate, Some(&pin)).unwrap_err();
        assert!(refusal.starts_with("candidate gdaemon identity v"));
        assert!(refusal.contains("does not match the checkout pin v"));
        assert!(refusal.ends_with("(different)"));
        Ok(())
    }

    #[test]
    fn the_checkout_pin_is_compared_when_present() -> anyhow::Result<()> {
        let checkout = tempfile::tempdir()?;
        let pin = checkout.path().join(CHECKOUT_PIN);
        let expected = parse_identity(DEFAULT_IDENTITY.as_bytes()).map_err(anyhow::Error::msg)?;
        assert_eq!(check_checkout_pin(checkout.path(), Some(&expected)), Ok(()));
        fs::create_dir_all(pin.parent().expect("schema pin directory"))?;
        fs::write(&pin, DEFAULT_IDENTITY)?;
        assert_eq!(check_checkout_pin(checkout.path(), Some(&expected)), Ok(()));

        let mut different = expected;
        different.insert("latest_checksum".to_owned(), "different".into());
        assert!(
            check_checkout_pin(checkout.path(), Some(&different))
                .unwrap_err()
                .contains("which is not this checkout's")
        );
        Ok(())
    }
}
