-- Five tasks in the case project, two of them closed, the later-created one closed last; listed
-- with closed=true and no sort, which orders the closures newest first rather than by hierarchy.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('b3d1e0a7-5c4f-4e2a-9f61-0c7d8e9a0301', '4074c8db-80af-58b5-86ea-20782fd7ba2c', 'Synthetic alpha epic', 1, 'epic', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-red"]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-06T00:00:00Z'),
  ('b3d1e0a7-5c4f-4e2a-9f61-0c7d8e9a0302', '4074c8db-80af-58b5-86ea-20782fd7ba2c', 'Synthetic beta child', 0, 'feature', 'pending', 'code', 0, 2, '1.2', 'b3d1e0a7-5c4f-4e2a-9f61-0c7d8e9a0301', '["synthetic-blue"]', NULL, NULL, '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z'),
  ('b3d1e0a7-5c4f-4e2a-9f61-0c7d8e9a0303', '4074c8db-80af-58b5-86ea-20782fd7ba2c', 'Synthetic gamma closed', 2, 'bug', 'pending', 'code', 0, 3, '3', NULL, '["synthetic-red"]', 'done', '2026-01-07T00:00:00Z', '2026-01-03T00:00:00Z', '2026-01-07T00:00:00Z'),
  ('b3d1e0a7-5c4f-4e2a-9f61-0c7d8e9a0304', '4074c8db-80af-58b5-86ea-20782fd7ba2c', 'Synthetic delta chore', 3, 'chore', 'pending', 'code', 0, 4, '4', NULL, '[]', NULL, NULL, '2026-01-04T00:00:00Z', '2026-01-04T00:00:00Z'),
  ('b3d1e0a7-5c4f-4e2a-9f61-0c7d8e9a0305', '4074c8db-80af-58b5-86ea-20782fd7ba2c', 'Synthetic epsilon closed', 2, 'task', 'pending', 'code', 0, 5, '5', NULL, '[]', 'done', '2026-01-08T00:00:00Z', '2026-01-05T00:00:00Z', '2026-01-08T00:00:00Z');
