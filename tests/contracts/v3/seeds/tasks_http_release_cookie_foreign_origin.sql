-- One open task in the case project; the case's http seed claims it for the seeded session, and the
-- release through a signed-in session cookie, carrying a foreign Origin, targets that claim. Its
-- updated_at is the seed's clock reading, inside the run window, so a release's bump is ranked.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000006001', '389371a6-d026-50b0-ab4c-73a21f3f3e08', 'Synthetic foreign origin released task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', now());
