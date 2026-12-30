use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::Command;

pub struct NodeSandbox {
    root: tempfile::TempDir,
}

impl NodeSandbox {
    pub fn new() -> Self {
        let root = tempfile::tempdir().expect("create node sandbox");
        let bundle = root.path().join("gobby-node");
        let home = root.path().join("home");
        let bin = root.path().join("bin");
        for directory in [&bundle, &home, &bin] {
            fs::create_dir(directory).expect("create sandbox directory");
        }
        fs::copy(env!("CARGO_BIN_EXE_gdaemon"), bundle.join("gdaemon"))
            .expect("copy the candidate daemon into the bundle");
        symlink("/usr/bin/tar", bin.join("tar")).expect("link system tar into the sandbox PATH");
        for tool in ["python", "python3", "uv", "cargo", "rustc", "zig"] {
            let tripwire = bin.join(tool);
            fs::write(
                &tripwire,
                "#!/bin/sh\n: > \"$GOBBY_HOME/toolchain-invoked\"\nexit 127\n",
            )
            .expect("write the toolchain tripwire");
            fs::set_permissions(tripwire, fs::Permissions::from_mode(0o755))
                .expect("make the tripwire executable");
        }
        Self { root }
    }

    pub fn daemon(&self) -> Command {
        let root = self.root.path();
        let home = root.join("home");
        let bundle = root.join("gobby-node");
        let mut command = Command::new(bundle.join("gdaemon"));
        command
            .env_clear()
            .env("HOME", &home)
            .env("GOBBY_HOME", &home)
            .env("PATH", root.join("bin"))
            .current_dir(bundle);
        command
    }

    pub fn assert_no_toolchain(&self) {
        assert!(!self.root.path().join("home/toolchain-invoked").exists());
    }

    pub fn home(&self) -> PathBuf {
        self.root.path().join("home")
    }
}
