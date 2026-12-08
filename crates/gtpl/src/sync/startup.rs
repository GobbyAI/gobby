use gobby_core::postgres_pool::Pool;

use super::agents::AgentFile;
use super::detection::DetectionFile;
use super::prompts::PromptFile;

/// A missing directory was not scanned. A present empty slice is a complete scan.
#[derive(Default)]
pub struct StartupFiles<'a> {
    pub agents: Option<&'a [AgentFile<'a>]>,
    pub detection: Option<&'a [DetectionFile<'a>]>,
    pub prompts: Option<&'a [PromptFile<'a>]>,
}

/// Publish the bundled template kinds owned by native startup.
pub async fn sync_startup_content(_pool: &Pool, _files: StartupFiles<'_>) {}
