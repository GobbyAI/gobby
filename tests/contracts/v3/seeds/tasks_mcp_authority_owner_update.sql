-- One open, unlabelled task claimed by the seeded owner session, which then sets its labels.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, claimed_by_session_id, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3be301', 'fccad953-1b0b-5416-8948-3acf82ba548d', 'Synthetic owned update task', 2, 'task', 'pending', 'code', 0, 1, '1', (SELECT id FROM sessions WHERE external_id = 'tasks_mcp_authority_owner_update/owner'), '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
