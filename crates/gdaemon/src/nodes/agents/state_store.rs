//! Where a node's run state lives between restarts.
use super::state::AgentState;
use anyhow::{Context, Result};
use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Write},
    path::Path,
};

/// Loads and saves the run state that launch code owns.
pub trait RunStateStore {
    /// Reads the last saved state, or the default state when none was saved.
    fn load(&self) -> Result<AgentState>;

    /// Saves the state durably before returning.
    fn save(&self, state: &AgentState) -> Result<()>;
}

/// The node's run-state file, `node/agents.json` under the node home.
pub struct FileRunStateStore<'a> {
    home: &'a Path,
}

impl<'a> FileRunStateStore<'a> {
    pub fn new(home: &'a Path) -> Self {
        Self { home }
    }
}

impl RunStateStore for FileRunStateStore<'_> {
    fn load(&self) -> Result<AgentState> {
        let path = self.home.join("node/agents.json");
        let state = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<AgentState>(&bytes).with_context(|| {
                format!(
                    "cannot parse node agent state {}; move it aside to reset",
                    path.display()
                )
            })?,
            Err(error) if error.kind() == ErrorKind::NotFound => AgentState::default(),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("cannot read node agent state {}", path.display()));
            }
        };
        Ok(state)
    }

    fn save(&self, state: &AgentState) -> Result<()> {
        let directory = self.home.join("node");
        let path = directory.join("agents.json");
        let temporary = directory.join("agents.json.tmp");
        let bytes = serde_json::to_vec(state).context("serialize node agent state")?;
        let result = (|| -> Result<()> {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
                builder.mode(0o700);
                builder.create(&directory)?;
                fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
            }
            #[cfg(not(unix))]
            builder.create(&directory)?;
            // A singleton owns this snapshot. Discard only an interrupted temp
            // write, never the last committed state, and never follow a temp link.
            match fs::remove_file(&temporary) {
                Ok(()) => (),
                Err(error) if error.kind() == ErrorKind::NotFound => (),
                Err(error) => return Err(error.into()),
            }
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&temporary)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            fs::rename(&temporary, &path)?;
            File::open(&directory)?.sync_all()?;
            Ok(())
        })();
        result.with_context(|| format!("commit node agent state {}", path.display()))
    }
}
