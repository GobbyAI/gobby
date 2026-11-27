-- An owner session of the case project with a fixed id (seq 2, no credential), and one open
-- task it has claimed; the seeded writer asks to append a section to its description.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, had_edits, message_count, turn_count, tool_call_count)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6f05', 'synthetic-owner', (SELECT machine_id FROM sessions WHERE external_id = 'tasks_ops_append_description_section_claim_authority_required/writer'), 'claude', 'f667f5d1-b0af-531a-a797-3efd6c2cf53b', 'active', 2, FALSE, 0, 0, 0);
INSERT INTO tasks (id, project_id, title, description, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, claimed_by_session_id, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6ac1', 'f667f5d1-b0af-531a-a797-3efd6c2cf53b', 'Synthetic owned task', 'Synthetic description.', 2, 'task', 'pending', 'code', 0, 1, '1', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6f05', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
