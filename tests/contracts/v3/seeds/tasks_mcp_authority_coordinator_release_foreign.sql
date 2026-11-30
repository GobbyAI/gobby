-- A holder session of the case project with a fixed id (seq 2, no credential) and one open task it
-- has claimed; the seeded coordinator, an unspawned root session, releases the holder's claim. The
-- lifecycle event id sequence is moved far above the family's own range first, so the event id in
-- the answer is the same on every run.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, had_edits, message_count, turn_count, tool_call_count)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3be6f1', 'synthetic-holder', (SELECT machine_id FROM sessions WHERE external_id = 'tasks_mcp_authority_coordinator_release_foreign/coordinator'), 'claude', '8f06c81b-a323-5621-b790-a7368c1a09c1', 'active', 2, FALSE, 0, 0, 0);
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, claimed_by_session_id, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3be601', '8f06c81b-a323-5621-b790-a7368c1a09c1', 'Synthetic foreign released task', 2, 'task', 'pending', 'code', 0, 1, '1', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3be6f1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
SELECT setval(pg_get_serial_sequence('task_lifecycle_events', 'id'), 914000);
