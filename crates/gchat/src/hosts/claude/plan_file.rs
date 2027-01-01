//! The plan file this chat wrote, for a model that leaves plan mode without the plan's text.
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

use gobby_sessions::approval_policy::{AdmittedWrite, resolved_write_targets};
use serde_json::Value;

use super::Chat;
use super::hooks::Turn;
use crate::ws_config::ChatMode;

/// The user has to read the plan, so a longer file is none.
const PLAN_FILE_LIMIT: u64 = 1024 * 1024;

impl Chat {
    /// Remember the plan file a finished tool wrote. Python takes the newest plan it finds
    /// instead, which another chat can have written.
    pub(super) async fn note_plan_file(
        &self,
        turn: &Turn,
        tool: &str,
        input: &Value,
        admitted: Option<AdmittedWrite>,
    ) {
        let mode = turn.callbacks.permission_state(&turn.request_id);
        let (Ok((ChatMode::Plan, _)), "Write" | "Edit") = (mode, tool) else {
            return;
        };
        let admitted = admitted.filter(|write| write.is_plan);
        let (Some(fields), Some(admitted)) = (input.as_object(), admitted) else {
            return;
        };
        let root = self.launch.lock().await.plan.cwd.clone();
        let written = resolved_write_targets(tool, fields, &root);
        let Some([path]) = written.as_deref() else {
            return;
        };
        if !admitted.targets.contains(path) || path.extension().is_none_or(|suffix| suffix != "md")
        {
            return;
        }
        // Plan mode also admits writes in temporary directories. No plan is taken from there,
        // unless the project itself lies in one.
        let below = |folder: &Path| {
            folder
                .canonicalize()
                .is_ok_and(|folder| path.starts_with(folder))
        };
        if below(&root) || !(below(&std::env::temp_dir()) || below(Path::new("/tmp"))) {
            self.state().plan_file = Some(path.clone());
        }
    }
}

/// What is in a noted plan file now. None when it became a link, or cannot be shown as a plan.
pub(super) fn read_plan(path: &Path) -> Option<String> {
    if path.canonicalize().ok()? != path || !fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    let file = File::open(path).ok()?;
    file.take(PLAN_FILE_LIMIT + 1)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() as u64 <= PLAN_FILE_LIMIT && !text.trim().is_empty()).then_some(text)
}
