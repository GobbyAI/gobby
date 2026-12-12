//! Codex observations for an admitted hook session.

use gobby_core::hook_ledger::EpochScope;
use gobby_ingress::adapters::codex::{CodexObservations, CommandExecutionResult, PendingShell};
use gobby_sessions::{model::SessionRow, transcripts::raw_read::TranscriptRoots};
use serde_json::{Map, Value};
use uuid::Uuid;

pub struct SessionCodexObservations;

impl SessionCodexObservations {
    pub fn from_session(
        _scope: EpochScope,
        _local_machine_id: Uuid,
        _row: Option<&SessionRow>,
        _roots: &TranscriptRoots<'_>,
    ) -> Self {
        Self
    }
}

impl CodexObservations for SessionCodexObservations {
    fn observed_reasoning_effort(&self, _data: &Map<String, Value>) -> Option<String> {
        None
    }

    fn pending_shell_call(
        &self,
        _data: &Map<String, Value>,
        _command: &str,
    ) -> Option<PendingShell> {
        None
    }

    fn command_execution_result(
        &self,
        _data: &Map<String, Value>,
    ) -> Option<CommandExecutionResult> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::DateTime;
    use std::io::Write;
    use std::path::Path;

    const MACHINE: Uuid = Uuid::from_u128(1);

    fn session(transcript_path: &Path) -> SessionRow {
        SessionRow {
            id: Uuid::from_u128(2),
            external_id: "fixture-session".into(),
            machine_id: MACHINE,
            source: "codex".into(),
            project_id: Uuid::from_u128(3),
            status: None,
            transcript_path: Some(transcript_path.to_string_lossy().into_owned()),
            summary_path: None,
            summary_markdown: None,
            handoff_markdown: None,
            summary_source_context_hash: None,
            summary_generation_mode: None,
            summary_generated_at: None,
            git_branch: None,
            parent_session_id: None,
            transcript_processed: None,
            transcript_processing_failure_count: 0,
            transcript_processing_last_error_code: None,
            transcript_processing_last_error: None,
            transcript_processing_last_failed_at: None,
            reasoning_effort: None,
            agent_depth: None,
            spawned_by_agent_id: None,
            workflow_name: None,
            agent_run_id: None,
            context_injected: None,
            original_prompt: None,
            usage_input_tokens: None,
            usage_output_tokens: None,
            usage_cache_creation_tokens: None,
            usage_cache_read_tokens: None,
            context_window: None,
            context_used_tokens: None,
            context_usage_ratio: None,
            context_usage_source: None,
            context_usage_confidence: None,
            context_usage_updated_at: None,
            last_prompt_input_tokens: None,
            last_prompt_uncached_input_tokens: None,
            last_prompt_cache_read_tokens: None,
            last_prompt_cache_creation_tokens: None,
            last_completion_output_tokens: None,
            terminal_context: None,
            seq_num: None,
            model: None,
            is_local: true,
            had_edits: None,
            chat_mode: None,
            message_count: None,
            turn_count: None,
            tool_call_count: None,
            last_assistant_content: None,
            approved_tools_json: None,
            session_type: "terminal".into(),
            sandbox_enabled: None,
            sandbox_policy_hash: None,
            created_at: DateTime::UNIX_EPOCH,
            updated_at: DateTime::UNIX_EPOCH,
            last_activity: DateTime::UNIX_EPOCH,
            workspace_path: None,
            workspace_generation: 0,
            startup_claim_generation: 0,
            startup_claim_owner: None,
            startup_claim_state: String::new(),
            status_line: None,
            project_name: None,
        }
    }

    #[test]
    fn reads_reasoning_effort_from_admitted_rollout() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("session.jsonl");
        std::fs::write(
            &path,
            "{\"type\":\"turn_context\",\"payload\":{\"effort\":\"high\"}}\n",
        )?;
        let roots = TranscriptRoots {
            transcript_roots: &[directory.path().to_path_buf()],
            archive_dir: directory.path(),
        };
        let row = session(&path);
        let observations =
            SessionCodexObservations::from_session(EpochScope::Local, MACHINE, Some(&row), &roots);
        assert_eq!(
            observations
                .observed_reasoning_effort(&Map::new())
                .as_deref(),
            Some("high")
        );
        Ok(())
    }

    #[test]
    fn reads_matching_completed_command_from_admitted_rollout() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("session.jsonl");
        let completed = serde_json::json!({
            "type": "event_msg",
            "payload": {
                "type": "item_completed",
                "item": {
                    "id": "command-1",
                    "type": "CommandExecution",
                    "command": ["printf", "hello"],
                    "cwd": "file:///tmp/fixture",
                    "exit_code": 0,
                    "aggregated_output": "hello"
                }
            }
        });
        std::fs::write(&path, format!("{completed}\n"))?;
        let roots = TranscriptRoots {
            transcript_roots: &[directory.path().to_path_buf()],
            archive_dir: directory.path(),
        };
        let row = session(&path);
        let observations =
            SessionCodexObservations::from_session(EpochScope::Local, MACHINE, Some(&row), &roots);
        let data = Map::from_iter([("tool_use_id".into(), Value::from("command-1"))]);
        assert_eq!(
            observations.command_execution_result(&data),
            Some(CommandExecutionResult {
                command: "printf hello".into(),
                cwd: Some("/tmp/fixture".into()),
                exit_code: 0,
                success: true,
                output: "hello".into(),
            })
        );
        Ok(())
    }

    #[test]
    fn reads_workdir_for_matching_pending_call() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("session.jsonl");
        let call = serde_json::json!({
            "type": "response_item",
            "payload": {
                "type": "function_call",
                "name": "exec_command",
                "call_id": "pending-1",
                "arguments": "{\"cmd\":\"printf hello\",\"workdir\":\"/tmp/fixture\"}"
            }
        });
        std::fs::write(&path, format!("{call}\n"))?;
        let roots = TranscriptRoots {
            transcript_roots: &[directory.path().to_path_buf()],
            archive_dir: directory.path(),
        };
        let row = session(&path);
        let observations =
            SessionCodexObservations::from_session(EpochScope::Local, MACHINE, Some(&row), &roots);
        assert_eq!(
            observations.pending_shell_call(&Map::new(), "printf hello"),
            Some(PendingShell::Proven {
                workdir: "/tmp/fixture".into(),
                outer_call_id: None,
            })
        );
        Ok(())
    }

    #[test]
    fn missing_session_or_rollout_declines_observations() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let row = session(&directory.path().join("unavailable.jsonl"));
        let roots = TranscriptRoots {
            transcript_roots: &[directory.path().to_path_buf()],
            archive_dir: directory.path(),
        };
        for row in [None, Some(&row)] {
            let observations =
                SessionCodexObservations::from_session(EpochScope::Local, MACHINE, row, &roots);
            let data = Map::from_iter([("tool_use_id".into(), Value::from("command-1"))]);
            assert_eq!(observations.observed_reasoning_effort(&data), None);
            assert_eq!(observations.command_execution_result(&data), None);
            assert_eq!(observations.pending_shell_call(&data, "printf hello"), None);
        }
        Ok(())
    }

    #[test]
    fn large_rollout_keeps_completed_and_reasoning_tail_observations() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("session.jsonl");
        let mut rollout = std::io::BufWriter::new(std::fs::File::create(&path)?);
        let padding = serde_json::json!({"type": "fixture_padding", "payload": "a".repeat(16_384)});
        let padding = format!("{padding}\n");
        for _ in 0..1024 {
            rollout.write_all(padding.as_bytes())?;
        }
        writeln!(
            rollout,
            "{}",
            serde_json::json!({"type": "turn_context", "payload": {"effort": "medium"}})
        )?;
        writeln!(
            rollout,
            "{}",
            serde_json::json!({
                "type": "event_msg",
                "payload": {"type": "item_completed", "item": {
                    "id": "tail-command",
                    "type": "CommandExecution",
                    "command": ["printf", "tail"],
                    "exit_code": 0,
                    "aggregated_output": "tail"
                }}
            })
        )?;
        rollout.write_all(b"{")?;
        rollout.flush()?;
        assert!(rollout.get_ref().metadata()?.len() > 16 * 1024 * 1024);

        let roots = TranscriptRoots {
            transcript_roots: &[directory.path().to_path_buf()],
            archive_dir: directory.path(),
        };
        let row = session(&path);
        let observations =
            SessionCodexObservations::from_session(EpochScope::Local, MACHINE, Some(&row), &roots);
        let data = Map::from_iter([("tool_use_id".into(), Value::from("tail-command"))]);
        let result = observations.command_execution_result(&data);
        let effort = observations.observed_reasoning_effort(&Map::new());
        assert_eq!(
            (result, effort),
            (
                Some(CommandExecutionResult {
                    command: "printf tail".into(),
                    cwd: None,
                    exit_code: 0,
                    success: true,
                    output: "tail".into(),
                }),
                Some("medium".into()),
            )
        );
        Ok(())
    }
}
