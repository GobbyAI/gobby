-- One open, unclaimed task in the case project carrying the policy's protected label; the project
-- policy also names it as a protected subtree root, and the protected seat removes that label.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, labels, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bd801', 'bc6c930a-3151-5d8c-b0db-4f12c92d031a', 'Synthetic protected root task', 2, 'task', 'pending', 'code', 0, 1, '1', '["synthetic-protected-label"]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
