//! Portable volume fixtures exercise the real oneshot path with Docker absent.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;

use super::{fixture_process, python_archive_fixture};

const ARCHIVE_FIXTURE: &str = r#"
import io
import sys
import tarfile

def add(archive, name, data):
    member = tarfile.TarInfo(name)
    member.size = len(data)
    archive.addfile(member, io.BytesIO(data))

nested = io.BytesIO()
with tarfile.open(fileobj=nested, mode="w:gz") as volume:
    add(volume, sys.argv[2], b"sample volume data\n")
with tarfile.open(sys.argv[1], "w:gz") as archive:
    add(archive, "gobby/config.yaml", b"{}\n")
    for role in ("falkordb", "qdrant"):
        add(archive, f"gobby/docker-volumes/gobby_{role}_data.tar.gz", nested.getvalue())
"#;

#[test]
fn unpack_checks_nested_volume_paths_before_restoring_files() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let account = root.path().join("operator");
    fs::create_dir_all(account.join(".gobby"))?;
    fs::write(account.join(".gobby/bootstrap.yaml"), b"{}\n")?;

    for (nested_name, expected_success) in [("../escape", false), ("./data", true)] {
        let home = tempfile::tempdir_in(root.path())?;
        fs::set_permissions(home.path(), fs::Permissions::from_mode(0o700))?;
        let archive = home.path().join("input.tar.gz");
        python_archive_fixture(ARCHIVE_FIXTURE, &archive, nested_name)?;
        let arguments = [
            "unpack".to_owned(),
            archive.display().to_string(),
            "--no-postgres".to_owned(),
        ];
        let output = fixture_process(&account, home.path(), root.path(), &arguments)?.output()?;
        let stderr = String::from_utf8(output.stderr)?;
        assert_eq!(
            output.status.success(),
            expected_success,
            "{nested_name}: {stderr}"
        );
        assert_eq!(home.path().join("config.yaml").exists(), expected_success);
        if expected_success {
            assert!(stderr.contains("Docker not available"), "{stderr}");
        } else {
            assert!(stderr.contains("../escape"), "{stderr}");
        }
    }
    Ok(())
}
