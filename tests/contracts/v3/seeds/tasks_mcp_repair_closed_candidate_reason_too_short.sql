-- The same repairable closure as the preview case: a closer session of the case project with a
-- fixed id (seq 2, no credential), one task it closed as valid with the trunk base as its closed
-- marker and the candidate commit linked, and its completed close history row; the seeded worker asks
-- for the repair with a reason shorter than the audit floor.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, had_edits, message_count, turn_count, tool_call_count)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b8f02', 'synthetic-closer', (SELECT machine_id FROM sessions WHERE external_id = 'tasks_mcp_repair_closed_candidate_reason_too_short/worker'), 'claude', '28394c96-1fce-5df3-a2f0-fdd52e7bd519', 'active', 2, FALSE, 0, 0, 0);
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, commits, closed_reason, closed_at, closed_in_session_id, closed_commit_sha, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b8a21', '28394c96-1fce-5df3-a2f0-fdd52e7bd519', 'Synthetic repaired marker task', 2, 'task', 'valid', 'code', 0, 1, '1', '["427e27558468"]', 'done', '2026-01-01T00:05:00Z', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b8f02', '370f771a3f7ab6bab858639c83ba753c408b9a05', '2026-01-01T00:00:00Z', '2026-01-01T00:05:00Z');
INSERT INTO task_close_review_history (id, task_id, task_ref, caller_session_id, close_arguments, review_fingerprint, evidence_fingerprint, status, result_payload, error, completed_at, created_at, updated_at, stable_facts)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b8c21', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b8a21', '#1', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b8f02', '{"commit_sha": "427e27558468e475b080b5455c10a46e38c1733b", "reason": "done"}', 'synthetic-close-fingerprint', 'synthetic-evidence-fingerprint', 'closed', '{"closed": true, "validation_status": "valid", "status": "closed", "event": "task_close_review_completed", "review_id": "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b8c21", "task_id": "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b8a21"}', NULL, '2026-01-01T00:10:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:10:00Z', '{"commit_shas": ["427e27558468"]}');
