-- One open, unclaimed code task in the case project, closed with the base history's commit.
-- Its creation time is fixed so the recorded task carries no run-dependent created_at.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b4c51', 'faa41cdb-0b8b-5c3a-8ab5-aa23c8740bca', 'Synthetic close task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
