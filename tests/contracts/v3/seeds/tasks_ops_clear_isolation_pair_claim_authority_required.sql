-- An owner session of the case project with a fixed id (seq 2, no credential), and one open
-- task it has claimed whose artifact row holds a worktree pair; the seeded writer asks to clear it.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, had_edits, message_count, turn_count, tool_call_count)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6f04', 'synthetic-owner', (SELECT machine_id FROM sessions WHERE external_id = 'tasks_ops_clear_isolation_pair_claim_authority_required/writer'), 'claude', 'a9ccf2ef-b0b7-541f-bd81-b6af4cb2bba9', 'active', 2, FALSE, 0, 0, 0);
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, claimed_by_session_id, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6aa1', 'a9ccf2ef-b0b7-541f-bd81-b6af4cb2bba9', 'Synthetic owned task', 2, 'task', 'pending', 'code', 0, 1, '1', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6f04', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO task_artifacts (task_id, worktree_path, worktree_id, base_commit_sha, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6aa1', 'worktrees/synthetic-isolated', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6d04', '370f771a3f7ab6bab858639c83ba753c408b9a05', '2026-01-01T00:00:00Z');
