-- A holder session of the case project with a fixed id (seq 2, no credential) and one open task of
-- type task it has claimed; the seeded claimer, whose claim scope admits only type bug, claims that
-- task without force.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, had_edits, message_count, turn_count, tool_call_count)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3be9f1', 'synthetic-holder', (SELECT machine_id FROM sessions WHERE external_id = 'tasks_mcp_authority_claim_scope_out_claim_foreign/claimer'), 'claude', '8835d144-59c9-594a-964c-d96e147d3d01', 'active', 2, FALSE, 0, 0, 0);
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, claimed_by_session_id, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3be901', '8835d144-59c9-594a-964c-d96e147d3d01', 'Synthetic out of scope held task', 2, 'task', 'pending', 'code', 0, 1, '1', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3be9f1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
