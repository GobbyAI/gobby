//! What the Claude chat host needs from the daemon: the inputs of its process, the queue of
//! waiting context, the transcript path and the model's window.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_chat::hosts::claude::ports::{ClaudePort, ClaudeProcess, Paged, StagedContext};
use gobby_chat::hosts::launch::{LaunchHistory, ProviderLaunch};
use gobby_chat::ws_turn::TurnIdentity;
use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_core::route_family::BoxFut;
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::owner::ContextOverridesRead;
use gobby_sessions::transcript_processing::ModelWindows;
use serde_json::Value;
use uuid::Uuid;

pub const NO_CLI: &str = "The Claude CLI was not found";
pub const NO_GMCP: &str = "The managed gmcp helper was not found";
pub const NO_FOLDER: &str = "The chat's working directory is not an existing absolute folder";
pub const LOCAL_MODEL: &str = "Model 'local' has been removed; replace it with 'endpoint:<name>'";
pub const ENDPOINT_MODEL: &str = "Claude chats cannot use a generation endpoint yet";
pub const SANDBOX: &str = "Claude chats cannot start with an enabled sandbox yet";
pub const NO_LEASE: &str = "The daemon does not hold its write lease";
pub const QUEUE_UNREADABLE: &str = "The chat's waiting context could not be read";
pub const QUEUE_CHANGED: &str = "The chat's waiting context changed meanwhile";
pub const QUEUE_NOT_STORED: &str = "The chat's waiting context could not be stored";
pub const TRANSCRIPT_REFUSED: &str = "The transcript path was refused";

pub struct ClaudeChatPort {
    pub pool: Arc<Pool>,
    pub status: StatusSink,
    pub machine_id: Uuid,
    /// The daemon's own Gobby home. It holds the managed gmcp helper.
    pub gobby_home: PathBuf,
    /// The daemon's environment. Only listed names reach the CLI.
    pub ambient: BTreeMap<String, String>,
    pub windows: Arc<dyn ModelWindows>,
    pub overrides: Arc<dyn ContextOverridesRead>,
}

const NOT_WRITTEN: &str = "not written yet";

impl ClaudePort for ClaudeChatPort {
    fn process<'a>(
        &'a self,
        _target: &'a TurnIdentity,
        _launch: &'a ProviderLaunch,
    ) -> BoxFut<'a, Result<ClaudeProcess, String>> {
        Box::pin(async { Err(NOT_WRITTEN.into()) })
    }

    fn history<'a>(
        &'a self,
        _target: &'a TurnIdentity,
        _source_session_id: Option<&'a str>,
    ) -> BoxFut<'a, LaunchHistory> {
        Box::pin(async { LaunchHistory::Unreadable })
    }

    fn lease(&self) -> Result<FenceCapture, String> {
        Ok(self.pool.capture_fence())
    }

    fn page<'a>(
        &'a self,
        _target: &'a TurnIdentity,
        _staged: Option<&'a StagedContext>,
        _owed: &'a [Value],
        _parts: Vec<String>,
    ) -> BoxFut<'a, Result<Paged, String>> {
        Box::pin(async { Err(NOT_WRITTEN.into()) })
    }

    fn commit<'a>(
        &'a self,
        _target: &'a TurnIdentity,
        _lease: &'a FenceCapture,
        _staged: &'a StagedContext,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Err(NOT_WRITTEN.into()) })
    }

    fn transcript<'a>(
        &'a self,
        _target: &'a TurnIdentity,
        _provider_session_id: &'a str,
        _path: &'a Path,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Err(NOT_WRITTEN.into()) })
    }

    fn accepts_model(&self, _model: &str) -> bool {
        true
    }

    fn same_endpoint(&self, _from: Option<&str>, _to: &str) -> bool {
        true
    }

    fn context_window<'a>(&'a self, _model: &'a str) -> BoxFut<'a, Option<u64>> {
        Box::pin(async { None })
    }
}
