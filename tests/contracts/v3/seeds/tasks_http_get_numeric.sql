-- Two tasks in the case project; the second is read by its bare seq number 2.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e0701', '424ffcfd-f130-52e3-9337-b01ec22b9dd7', 'Synthetic first numeric task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e0702', '424ffcfd-f130-52e3-9337-b01ec22b9dd7', 'Synthetic second numeric task', 2, 'task', 'pending', 'code', 0, 2, '2', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
