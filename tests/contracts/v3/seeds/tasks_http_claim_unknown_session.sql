-- One open task in the case project and no session in it; the claim names a session number the
-- project does not have.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2e0905', 'a2b60723-8df4-5590-8572-c2f6d30a3b37', 'Synthetic unowned task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
