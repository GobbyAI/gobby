-- A holder session of the case project with a fixed id (seq 2, no credential) and one open task it
-- has claimed; the seeded releaser, whose definition grants only the release of its own claims,
-- releases the holder's claim.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, had_edits, message_count, turn_count, tool_call_count)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bebf1', 'synthetic-holder', (SELECT machine_id FROM sessions WHERE external_id = 'tasks_mcp_authority_releaser_release_foreign/releaser'), 'claude', '9fb84371-4efa-5326-83e1-dcaa8f58d625', 'active', 2, FALSE, 0, 0, 0);
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, claimed_by_session_id, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3beb01', '9fb84371-4efa-5326-83e1-dcaa8f58d625', 'Synthetic foreign kept task', 2, 'task', 'pending', 'code', 0, 1, '1', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bebf1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
