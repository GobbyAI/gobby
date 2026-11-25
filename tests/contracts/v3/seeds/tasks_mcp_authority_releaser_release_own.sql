-- One open task claimed by the seeded releaser session, which then releases its own claim. The
-- lifecycle event id sequence is moved far above the family's own range first, so the event id in
-- the answer is the same on every run.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, claimed_by_session_id, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bea01', '8b688198-b5bd-5921-b9c4-fa6e5fd0c673', 'Synthetic own release task', 2, 'task', 'pending', 'code', 0, 1, '1', (SELECT id FROM sessions WHERE external_id = 'tasks_mcp_authority_releaser_release_own/releaser'), '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
SELECT setval(pg_get_serial_sequence('task_lifecycle_events', 'id'), 915000);
