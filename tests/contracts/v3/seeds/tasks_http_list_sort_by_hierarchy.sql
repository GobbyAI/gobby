-- Five tasks in the case project, where the open chore blocks the epic, so the chore sorts before
-- the epic although its priority sorts it last; listed with sort_by=hierarchy.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('b3d1e0a7-5c4f-4e2a-9f61-0c7d8e9a1001', 'abc125d0-aba0-5786-b977-baa4e39f8f66', 'Synthetic alpha epic', 1, 'epic', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-red"]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-06T00:00:00Z'),
  ('b3d1e0a7-5c4f-4e2a-9f61-0c7d8e9a1002', 'abc125d0-aba0-5786-b977-baa4e39f8f66', 'Synthetic beta child', 0, 'feature', 'pending', 'code', 0, 2, '1.2', 'b3d1e0a7-5c4f-4e2a-9f61-0c7d8e9a1001', '["synthetic-blue"]', NULL, NULL, '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z'),
  ('b3d1e0a7-5c4f-4e2a-9f61-0c7d8e9a1003', 'abc125d0-aba0-5786-b977-baa4e39f8f66', 'Synthetic gamma closed', 2, 'bug', 'pending', 'code', 0, 3, '3', NULL, '["synthetic-red"]', 'done', '2026-01-07T00:00:00Z', '2026-01-03T00:00:00Z', '2026-01-07T00:00:00Z'),
  ('b3d1e0a7-5c4f-4e2a-9f61-0c7d8e9a1004', 'abc125d0-aba0-5786-b977-baa4e39f8f66', 'Synthetic delta chore', 3, 'chore', 'pending', 'code', 0, 4, '4', NULL, '[]', NULL, NULL, '2026-01-04T00:00:00Z', '2026-01-04T00:00:00Z'),
  ('b3d1e0a7-5c4f-4e2a-9f61-0c7d8e9a1005', 'abc125d0-aba0-5786-b977-baa4e39f8f66', 'Synthetic epsilon closed', 2, 'task', 'pending', 'code', 0, 5, '5', NULL, '[]', 'done', '2026-01-05T12:00:00Z', '2026-01-05T00:00:00Z', '2026-01-05T12:00:00Z');
INSERT INTO task_dependencies (task_id, depends_on, dep_type, created_at)
VALUES
  ('b3d1e0a7-5c4f-4e2a-9f61-0c7d8e9a1001', 'b3d1e0a7-5c4f-4e2a-9f61-0c7d8e9a1004', 'blocks', '2026-01-04T00:00:00Z');
