-- One open task claimed by the seeded owner session, which then releases its own claim.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, claimed_by_session_id, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3be101', '6c195e1a-7ecd-5009-a960-67aa20814f57', 'Synthetic owned release task', 2, 'task', 'pending', 'code', 0, 1, '1', (SELECT id FROM sessions WHERE external_id = 'tasks_mcp_authority_owner_release/owner'), '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
