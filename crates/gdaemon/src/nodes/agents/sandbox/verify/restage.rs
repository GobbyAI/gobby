use std::io::{self, Write};

use super::{
    BUNDLED_RUNNER, CONTENT_MANIFEST_NAME, PROXY_PATCHES, Path, PermissionsExt, SRT_RELEASE,
    SandboxError, Value, fs, install_root, lockout, read_json, receipt_fields, sha256_hex,
    string_map, verify_locked, verify_node_health, verify_protected_content,
    verify_proxy_patch_with, verify_srt_content, with_install_lock,
};

pub(crate) fn restage_srt_installation(home: &Path) -> Result<(), SandboxError> {
    let root = install_root(home);
    with_install_lock(&root, || match verify_locked(&root) {
        Ok(_) => Ok(()),
        Err(original) => {
            if restage_runner(&root)? {
                verify_locked(&root).map(|_| ())
            } else {
                Err(original)
            }
        }
    })
}

fn restage_runner(root: &Path) -> Result<bool, SandboxError> {
    let failed = |_| lockout("failed to restage the managed SRT runner");
    if sha256_hex(BUNDLED_RUNNER) != SRT_RELEASE.runner_sha256 {
        return Err(lockout("bundled SRT runner checksum mismatch"));
    }
    let Ok(metadata) = fs::symlink_metadata(root) else {
        return Ok(false);
    };
    if !metadata.is_dir() {
        return Ok(false);
    }
    let runner = root.join("runner.mjs");
    let receipt = root.join("receipt.json");
    let manifest = root.join(CONTENT_MANIFEST_NAME);
    if [&runner, &receipt, &manifest]
        .into_iter()
        .any(|file| !fs::symlink_metadata(file).is_ok_and(|metadata| metadata.is_file()))
    {
        return Ok(false);
    }
    let (Some(mut receipt_data), Some(mut manifest_data), Some(package), Ok(old_runner)) = (
        read_json(&receipt).and_then(|value| value.as_object().cloned()),
        read_json(&manifest).and_then(|value| string_map(&value)),
        read_json(&root.join("node_modules/@anthropic-ai/sandbox-runtime/package.json")),
        fs::read(&runner),
    ) else {
        return Ok(false);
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
        return Ok(false);
    }

    manifest_data.insert("runner.mjs".to_owned(), sha256_hex(&old_runner));
    verify_proxy_patch_with(root, PROXY_PATCHES)?;
    verify_srt_content(root, &manifest_data)?;
    verify_protected_content(root, &manifest_data)?;
    verify_node_health()?;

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
    Ok(true)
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
