use std::fs;
use std::io;
use std::path::{Path, PathBuf};

fn admit_node(candidate: &Path) -> io::Result<PathBuf> {
    fs::canonicalize(candidate)
}

fn admit_npm(candidate: &Path) -> io::Result<PathBuf> {
    fs::canonicalize(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn linked_npm(home: &Path) -> io::Result<(PathBuf, PathBuf, PathBuf)> {
        let package = home.join("lib/node_modules/npm");
        fs::create_dir_all(package.join("bin"))?;
        fs::create_dir(package.join("lib"))?;
        fs::write(package.join("package.json"), r#"{"name":"npm"}"#)?;
        let entry = package.join("bin/npm-cli.js");
        fs::write(&entry, "#!/usr/bin/env node\nrequire('../lib/cli.js')\n")?;
        let module = package.join("lib/cli.js");
        fs::write(&module, "'use strict';\n")?;
        fs::create_dir(home.join("bin"))?;
        let launcher = home.join("bin/npm");
        symlink("../lib/node_modules/npm/bin/npm-cli.js", &launcher)?;
        Ok((launcher, entry, module))
    }

    #[test]
    fn denies_node_writable_by_other_accounts() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let node = home.path().join("node");
        fs::write(&node, [])?;
        fs::set_permissions(&node, fs::Permissions::from_mode(0o722))?;

        assert!(admit_node(&node).is_err(), "admitted writable Node");
        Ok(())
    }

    #[test]
    fn denies_npm_shell_launcher() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let npm = home.path().join("npm");
        fs::write(&npm, "#!/bin/sh\nexit 64\n")?;
        fs::set_permissions(&npm, fs::Permissions::from_mode(0o700))?;

        assert!(admit_npm(&npm).is_err(), "admitted an npm shell launcher");
        Ok(())
    }

    #[test]
    fn denies_writable_module_in_linked_npm_distribution() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let (npm, _, module) = linked_npm(home.path())?;
        fs::set_permissions(module, fs::Permissions::from_mode(0o622))?;

        assert!(admit_npm(&npm).is_err(), "admitted a writable npm module");
        Ok(())
    }

    #[test]
    fn admits_trusted_relative_npm_link() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let (npm, entry, _) = linked_npm(home.path())?;

        assert_eq!(admit_npm(&npm)?, fs::canonicalize(entry)?);
        Ok(())
    }
}
