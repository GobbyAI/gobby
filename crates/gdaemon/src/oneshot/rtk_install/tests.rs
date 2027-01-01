use std::io::Write as _;

use flate2::{Compression, write::GzEncoder};
use rawzip::{CompressionMethod, ZipArchiveWriter};

use super::{ArchiveKind, release_executable};

fn tar_gzip(entries: &[(&str, tar::EntryType, &[u8])]) -> anyhow::Result<Vec<u8>> {
    let mut archive = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
    for &(name, kind, data) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_size(data.len() as u64);
        header.set_mode(0o755);
        if kind.is_symlink() {
            header.set_link_name("not-the-executable")?;
        }
        archive.append_data(&mut header, name, data)?;
    }
    Ok(archive.into_inner()?.finish()?)
}

fn zip_stored(entries: &[(&str, u32, &[u8])]) -> anyhow::Result<Vec<u8>> {
    let mut archive = ZipArchiveWriter::new(Vec::new());
    for &(name, mode, data) in entries {
        let (mut entry, config) = archive
            .new_file(name)
            .compression_method(CompressionMethod::STORE)
            .unix_permissions(mode)
            .start()?;
        let mut writer = config.wrap(&mut entry);
        writer.write_all(data)?;
        let (_, descriptor) = writer.finish()?;
        entry.finish(descriptor)?;
    }
    Ok(archive.finish()?)
}

#[test]
fn tar_release_extracts_only_the_bounded_executable() -> anyhow::Result<()> {
    let tar = tar_gzip(&[
        ("notes", tar::EntryType::Regular, b"readme"),
        ("release/rtk", tar::EntryType::Regular, b"binary"),
    ])?;
    assert_eq!(
        release_executable(ArchiveKind::TarGzip, &tar, "rtk", 16)?,
        b"binary"
    );
    assert!(release_executable(ArchiveKind::TarGzip, &tar, "rtk", 5).is_err());
    Ok(())
}

#[test]
fn zip_release_extracts_only_the_bounded_executable() -> anyhow::Result<()> {
    let zip = zip_stored(&[
        ("notes", 0o100644, b"readme"),
        ("release/rtk.exe", 0o100755, b"windows"),
    ])?;
    assert_eq!(
        release_executable(ArchiveKind::Zip, &zip, "rtk.exe", 16)?,
        b"windows"
    );
    assert!(release_executable(ArchiveKind::Zip, &zip, "rtk.exe", 6).is_err());
    Ok(())
}

#[test]
fn ambiguous_or_linked_release_binary_is_refused() -> anyhow::Result<()> {
    let duplicate_tar = tar_gzip(&[
        ("rtk", tar::EntryType::Regular, b"first"),
        ("another/rtk", tar::EntryType::Regular, b"second"),
    ])?;
    let linked_tar = tar_gzip(&[("rtk", tar::EntryType::Symlink, b"")])?;
    let duplicate_zip = zip_stored(&[
        ("rtk.exe", 0o100755, b"first"),
        ("another/rtk.exe", 0o100755, b"second"),
    ])?;
    let linked_zip = zip_stored(&[("rtk.exe", 0o120777, b"not-the-executable")])?;
    assert!(release_executable(ArchiveKind::TarGzip, &duplicate_tar, "rtk", 16).is_err());
    assert!(release_executable(ArchiveKind::TarGzip, &linked_tar, "rtk", 16).is_err());
    assert!(release_executable(ArchiveKind::Zip, &duplicate_zip, "rtk.exe", 16).is_err());
    assert!(release_executable(ArchiveKind::Zip, &linked_zip, "rtk.exe", 16).is_err());
    Ok(())
}

struct StagedProbe {
    calls: std::cell::RefCell<Vec<std::path::PathBuf>>,
}

impl gobby_ingress::integrations::rtk::ProbeRunner for StagedProbe {
    fn run(
        &self,
        argv: &[std::ffi::OsString],
        _timeout: std::time::Duration,
    ) -> Option<gobby_ingress::integrations::rtk::ProbeOutput> {
        let (program, args) = argv.split_first()?;
        let program = std::path::PathBuf::from(program);
        let response = match args {
            [version] if version == "--version" => b"rtk 0.45.0\n".as_slice(),
            [rewrite, help] if rewrite == "rewrite" && help == "--help" => {
                b"Raw command to rewrite\n".as_slice()
            }
            _ => return None,
        };
        let bytes = std::fs::read(&program).ok()?;
        if bytes != b"fixture executable" {
            return None;
        }
        self.calls.borrow_mut().push(program);
        Some(gobby_ingress::integrations::rtk::ProbeOutput {
            status: 0,
            stdout: response.to_vec(),
            stderr: Vec::new(),
        })
    }
}

#[test]
fn managed_install_probes_staged_bytes_and_publishes_the_pair() -> anyhow::Result<()> {
    use gobby_ingress::integrations::rtk::managed_rtk_path;
    use sha2::{Digest as _, Sha256};

    let directory = tempfile::tempdir()?;
    let home = directory.path().canonicalize()?;
    let runner = StagedProbe {
        calls: Default::default(),
    };
    let target = managed_rtk_path(&home);
    let sidecar = target.with_file_name(".rtk-gobby-install.json");
    let probe = super::publish_rtk_release(&home, b"fixture executable", &runner)?;
    assert_eq!(probe.path, target);
    assert_eq!(probe.version.as_deref(), Some("0.45.0"));
    assert_eq!(std::fs::read(&target)?, b"fixture executable");
    let record: serde_json::Value = serde_json::from_slice(&std::fs::read(sidecar)?)?;
    assert_eq!(record["path"], serde_json::to_value(&target)?);
    assert_eq!(
        record["sha256"],
        format!("{:x}", Sha256::digest(b"fixture executable"))
    );
    {
        let calls = runner.calls.borrow();
        assert_eq!(calls.len(), 2);
        assert!(
            calls
                .iter()
                .all(|path| path != &target && path.is_absolute())
        );
    }
    let bin = super::managed_bin(&home, false)?;
    let lock = super::lock_managed_install(&bin, false)?.expect("published installer lock");
    let env = Default::default();
    assert!(super::find_existing_rtk(&home, &env, &runner, false)?.is_none());
    let error = super::find_existing_rtk(&home, &env, &runner, true).unwrap_err();
    assert!(error.to_string().contains("another RTK installation"));
    assert_eq!(runner.calls.borrow().len(), 2);
    drop(lock);
    for provision in [false, true] {
        let probe = super::find_existing_rtk(&home, &env, &runner, provision)?
            .expect("the published managed executable is compatible");
        assert_eq!(probe.path, target);
    }
    Ok(())
}

#[test]
fn incomplete_managed_install_is_preserved_on_retry() -> anyhow::Result<()> {
    use gobby_ingress::integrations::rtk::managed_rtk_path;

    let directory = tempfile::tempdir()?;
    let home = directory.path().canonicalize()?;
    let target = managed_rtk_path(&home);
    std::fs::create_dir_all(target.parent().expect("managed target has a parent"))?;
    std::fs::write(&target, b"unmatched existing executable")?;
    let sidecar = target.with_file_name(".rtk-gobby-install.json");
    let runner = StagedProbe {
        calls: Default::default(),
    };
    assert!(super::publish_rtk_release(&home, b"fixture executable", &runner).is_err());
    assert_eq!(std::fs::read(target)?, b"unmatched existing executable");
    assert!(!sidecar.exists());
    Ok(())
}

#[test]
fn verified_managed_pair_can_be_replaced() -> anyhow::Result<()> {
    use gobby_ingress::integrations::rtk::managed_rtk_path;
    use sha2::{Digest as _, Sha256};

    let directory = tempfile::tempdir()?;
    let home = directory.path().canonicalize()?;
    let target = managed_rtk_path(&home);
    let bin = target.parent().expect("managed target has a parent");
    std::fs::create_dir_all(bin)?;
    let old = b"previous release";
    std::fs::write(&target, old)?;
    let sidecar = target.with_file_name(super::MANAGED_SIDECAR);
    std::fs::write(
        &sidecar,
        serde_json::to_vec(&serde_json::json!({
            "path": target,
            "sha256": format!("{:x}", Sha256::digest(old)),
            "version": "0.44.0",
        }))?,
    )?;
    let runner = StagedProbe {
        calls: Default::default(),
    };
    super::publish_rtk_release(&home, b"fixture executable", &runner)?;
    assert_eq!(std::fs::read(&target)?, b"fixture executable");
    let record: serde_json::Value = serde_json::from_slice(&std::fs::read(sidecar)?)?;
    assert_eq!(record["version"], "0.45.0");
    assert_eq!(
        record["sha256"],
        format!("{:x}", Sha256::digest(b"fixture executable"))
    );
    assert_eq!(
        std::fs::read_dir(bin)?
            .collect::<std::io::Result<Vec<_>>>()?
            .len(),
        3
    );
    Ok(())
}

#[test]
fn parked_owned_files_are_preserved_when_both_public_names_are_absent() -> anyhow::Result<()> {
    use std::ffi::OsStr;

    let directory = tempfile::tempdir()?;
    let home = directory.path().canonicalize()?;
    let bin = super::managed_bin(&home, true)?;
    let stage_name = format!("{}{}", super::STAGE_PREFIX, uuid::Uuid::new_v4());
    let stage = bin.create_edit_stage(OsStr::new(&stage_name))?;
    stage
        .create(OsStr::new("old-executable"))?
        .write_all(b"parked runtime")?;
    stage
        .create(OsStr::new("old-ownership-record"))?
        .write_all(b"parked record")?;
    let runner = StagedProbe {
        calls: Default::default(),
    };
    let env = Default::default();
    assert!(super::find_existing_rtk(&home, &env, &runner, false)?.is_none());
    let error = super::find_existing_rtk(&home, &env, &runner, true).unwrap_err();
    assert!(error.to_string().contains(&stage_name));
    let error = super::publish_rtk_release(&home, b"fixture executable", &runner).unwrap_err();
    assert!(error.to_string().contains(&stage_name));
    let stage_path = home.join(".gobby/bin").join(stage_name);
    assert_eq!(
        std::fs::read(stage_path.join("old-executable"))?,
        b"parked runtime"
    );
    assert_eq!(
        std::fs::read(stage_path.join("old-ownership-record"))?,
        b"parked record"
    );
    assert!(runner.calls.borrow().is_empty());
    assert!(!gobby_ingress::integrations::rtk::managed_rtk_path(&home).exists());
    Ok(())
}

#[test]
fn agent_callers_are_rejected_before_install_operations() {
    use super::{Caller, Operation, run};

    for operation in [
        Operation::ReadRuleState,
        Operation::SetRuleState { enabled: true },
        Operation::ProbeRuntime,
        Operation::EnsureRuntime,
    ] {
        assert_eq!(run(operation, Caller::with_agent_token(true)), 1);
    }
}

fn existing_executable(home: &std::path::Path) -> anyhow::Result<std::path::PathBuf> {
    let target = gobby_ingress::integrations::rtk::managed_rtk_path(home);
    std::fs::create_dir_all(target.parent().expect("managed target has a parent"))?;
    std::fs::write(&target, b"fixture executable")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(target)
}

#[test]
fn provisioner_refuses_an_interrupted_fresh_publication_through_managed_aliases()
-> anyhow::Result<()> {
    use std::{collections::HashMap, ffi::OsStr};

    let directory = tempfile::tempdir()?;
    let home = directory.path().canonicalize()?;
    let target = existing_executable(&home)?;
    let bin = super::managed_bin(&home, true)?;
    let stage_name = format!("{}{}", super::STAGE_PREFIX, uuid::Uuid::new_v4());
    let stage = bin.create_edit_stage(OsStr::new(&stage_name))?;
    stage
        .create(OsStr::new(super::MANAGED_SIDECAR))?
        .write_all(b"staged ownership record")?;
    let alias = target
        .parent()
        .expect("managed target has a parent")
        .join("..")
        .join("bin")
        .join(target.file_name().expect("managed executable has a name"));
    let runner = StagedProbe {
        calls: Default::default(),
    };
    for env in [
        HashMap::new(),
        HashMap::from([("GOBBY_RTK_BIN".into(), alias.into_os_string())]),
    ] {
        let error = super::find_existing_rtk(&home, &env, &runner, true).unwrap_err();
        assert!(error.to_string().contains(&stage_name));
    }
    assert!(runner.calls.borrow().is_empty());
    assert_eq!(std::fs::read(&target)?, b"fixture executable");
    assert!(!target.with_file_name(super::MANAGED_SIDECAR).exists());
    Ok(())
}

#[test]
fn runtime_probe_accepts_a_bare_legacy_executable_without_creating_files() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let home = directory.path().canonicalize()?;
    let target = existing_executable(&home)?;
    let runner = StagedProbe {
        calls: Default::default(),
    };
    let probe = super::find_existing_rtk(&home, &Default::default(), &runner, false)?
        .expect("the unmanaged legacy executable is compatible");
    assert_eq!(probe.version.as_deref(), Some("0.45.0"));
    assert!(!target.with_file_name(super::MANAGED_LOCK).exists());
    assert!(!target.with_file_name(super::MANAGED_SIDECAR).exists());
    Ok(())
}
