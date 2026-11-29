-- One closed task in the case project with a description; the revoked session cookie must not
-- reopen it.
INSERT INTO tasks (id, project_id, title, description, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000002901', '34beb2c3-6849-579f-a224-a6faa1813caf', 'Synthetic revoked cookie closed task', 'Synthetic description.', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', 'done', '2026-01-02T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
