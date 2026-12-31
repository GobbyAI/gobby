use std::io::{self, Write};

use super::{
    BUNDLED_RUNNER, CONTENT_MANIFEST_NAME, PROXY_PATCHES, Path, PermissionsExt, SRT_RELEASE,
    SandboxError, Value, fs, install_root, lockout, read_json, receipt_fields, sha256_hex,
    string_map, verify_locked, verify_node_health, verify_protected_content,
    verify_proxy_patch_with, verify_srt_content, with_install_lock,
};

pub(super) enum RunnerRestage {
    Restaged,
    Ineligible,
    InvalidTree(SandboxError),
}

pub(crate) fn restage_srt_installation(home: &Path) -> Result<(), SandboxError> {
    let root = install_root(home);
    with_install_lock(&root, || match verify_locked(&root) {
        Ok(_) => Ok(()),
        Err(original) => match restage_runner(&root, || verify_node_health().map(|_| ()))? {
            RunnerRestage::Restaged => verify_locked(&root).map(|_| ()),
            RunnerRestage::Ineligible => Err(original),
            RunnerRestage::InvalidTree(error) => Err(error),
        },
    })
}

pub(super) fn restage_runner(
    root: &Path,
    check_node: impl FnOnce() -> Result<(), SandboxError>,
) -> Result<RunnerRestage, SandboxError> {
    let failed = |_| lockout("failed to restage the managed SRT runner");
    if sha256_hex(BUNDLED_RUNNER) != SRT_RELEASE.runner_sha256 {
        return Err(lockout("bundled SRT runner checksum mismatch"));
    }
    let Ok(metadata) = fs::symlink_metadata(root) else {
        return Ok(RunnerRestage::Ineligible);
    };
    if !metadata.is_dir() {
        return Ok(RunnerRestage::Ineligible);
    }
    let runner = root.join("runner.mjs");
    let receipt = root.join("receipt.json");
    let manifest = root.join(CONTENT_MANIFEST_NAME);
    if [&runner, &receipt, &manifest]
        .into_iter()
        .any(|file| !fs::symlink_metadata(file).is_ok_and(|metadata| metadata.is_file()))
    {
        return Ok(RunnerRestage::Ineligible);
    }
    let (Some(mut receipt_data), Some(mut manifest_data), Some(package), Ok(old_runner)) = (
        read_json(&receipt).and_then(|value| value.as_object().cloned()),
        read_json(&manifest).and_then(|value| string_map(&value)),
        read_json(&root.join("node_modules/@anthropic-ai/sandbox-runtime/package.json")),
        fs::read(&runner),
    ) else {
        return Ok(RunnerRestage::Ineligible);
    };
    let fields = receipt_fields();
    if receipt_data
        .keys()
        .any(|key| key != "node" && !fields.iter().any(|(field, _)| key.as_str() == *field))
        || fields.iter().any(|(key, expected)| {
            *key != "runner_sha256"
                && receipt_data.get(*key).and_then(Value::as_str) != Some(*expected)
        })
        || package.get("name").and_then(Value::as_str) != Some(SRT_RELEASE.package)
        || package.get("version").and_then(Value::as_str) != Some(SRT_RELEASE.version)
        || manifest_data.get("package-lock.json").map(String::as_str)
            != Some(SRT_RELEASE.lockfile_sha256)
    {
        return Ok(RunnerRestage::Ineligible);
    }

    manifest_data.insert("runner.mjs".to_owned(), sha256_hex(&old_runner));
    if let Err(error) = verify_proxy_patch_with(root, PROXY_PATCHES)
        .and_then(|()| verify_srt_content(root, &manifest_data))
        .and_then(|()| verify_protected_content(root, &manifest_data))
    {
        return Ok(RunnerRestage::InvalidTree(error));
    }
    check_node()?;

    manifest_data.insert(
        "runner.mjs".to_owned(),
        SRT_RELEASE.runner_sha256.to_owned(),
    );
    for (key, value) in fields {
        receipt_data.insert(key.to_owned(), Value::String(value.to_owned()));
    }
    let receipt_data = serde_json::to_vec_pretty(&receipt_data)
        .map_err(|_| lockout("failed to encode the managed SRT receipt"))?;
    let manifest_data = serde_json::to_vec(&manifest_data)
        .map_err(|_| lockout("failed to encode the managed SRT content manifest"))?;

    let permissions = metadata.permissions();
    fs::set_permissions(root, fs::Permissions::from_mode(permissions.mode() | 0o200))
        .map_err(failed)?;
    let replaced = replace_file(&runner, BUNDLED_RUNNER, 0o555)
        .and_then(|()| replace_file(&receipt, &receipt_data, 0o444))
        .and_then(|()| replace_file(&manifest, &manifest_data, 0o444));
    fs::set_permissions(root, permissions).map_err(failed)?;
    replaced.map_err(failed)?;
    Ok(RunnerRestage::Restaged)
}

fn replace_file(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("managed SRT file has no parent"))?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(bytes)?;
    temporary
        .as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;

    use super::super::{acquire::install_srt, build_srt_content_manifest, walk};
    use super::*;

    struct Fixture {
        home: tempfile::TempDir,
        root: PathBuf,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            for directory in std::iter::once(self.root.clone()).chain(walk(&self.root)) {
                if directory.is_dir() {
                    let _ = fs::set_permissions(directory, fs::Permissions::from_mode(0o700));
                }
            }
        }
    }

    #[test]
    fn restages_only_runner_drift_in_private_tree() -> anyhow::Result<()> {
        let Some(assets) = std::env::var_os("GOBBY_TEST_SRT_ASSETS") else {
            return Ok(());
        };
        let assets = PathBuf::from(assets);
        let home = tempfile::tempdir()?;
        let root = install_root(home.path());
        let fixture = Fixture { home, root };
        let root = &fixture.root;
        for relative in PROXY_PATCHES.iter().map(|(path, _)| *path).chain([
            "package-lock.json",
            "node_modules/@anthropic-ai/sandbox-runtime/package.json",
        ]) {
            let path = root.join(relative);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, fs::read(assets.join(relative))?)?;
        }
        let runner = root.join("runner.mjs");
        fs::write(&runner, b"// earlier runner\n")?;
        let receipt: serde_json::Map<String, Value> = receipt_fields()
            .into_iter()
            .map(|(key, value)| (key.to_owned(), Value::String(value.to_owned())))
            .collect();
        fs::write(root.join("receipt.json"), serde_json::to_vec(&receipt)?)?;
        let manifest = build_srt_content_manifest(root);
        fs::write(
            root.join(CONTENT_MANIFEST_NAME),
            serde_json::to_vec(&manifest)?,
        )?;
        for path in std::iter::once(root.clone()).chain(walk(root)) {
            let mode = if path.is_dir() { 0o555 } else { 0o444 };
            fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
        }

        let proxy = root.join(PROXY_PATCHES[0].0);
        let proxy_inode = fs::metadata(&proxy)?.ino();
        let runner_inode = fs::metadata(&runner)?.ino();
        install_srt(fixture.home.path())?;
        assert_eq!(fs::read(&runner)?, BUNDLED_RUNNER);
        assert_ne!(fs::metadata(&runner)?.ino(), runner_inode);
        assert_eq!(fs::metadata(&proxy)?.ino(), proxy_inode);
        assert_eq!(fs::metadata(root)?.mode() & 0o777, 0o555);

        fs::set_permissions(&proxy, fs::Permissions::from_mode(0o644))?;
        let runner_inode = fs::metadata(&runner)?.ino();
        let refusal = restage_srt_installation(fixture.home.path()).unwrap_err();
        assert!(
            refusal
                .to_string()
                .contains("managed SRT content is writable")
        );
        assert_eq!(fs::metadata(&runner)?.ino(), runner_inode);
        assert_eq!(fs::metadata(&proxy)?.mode() & 0o777, 0o644);
        Ok(())
    }
}
