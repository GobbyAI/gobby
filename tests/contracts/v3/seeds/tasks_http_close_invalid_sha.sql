-- One open, unclaimed code task in the case project; the close names a well-formed SHA that the
-- base history does not hold. Its creation time is fixed so the recorded task carries no
-- run-dependent created_at.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('b4d1e7a0-2c3f-4e5a-8b6c-11a0c0de0001', '254c0139-f839-5754-ab55-3e193076e759', 'Synthetic close task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
