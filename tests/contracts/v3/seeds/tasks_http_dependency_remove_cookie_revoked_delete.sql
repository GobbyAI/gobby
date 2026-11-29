-- Two open root tasks in the case project, the first blocked by the second; the revoked session cookie
-- must not remove that edge.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000001901', '0461dc39-33ef-5f70-94f1-e528c69c393e', 'Synthetic revoked cookie dependent task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c0c0e512-4a1b-4c2d-8e3f-000000001902', '0461dc39-33ef-5f70-94f1-e528c69c393e', 'Synthetic revoked cookie blocker task', 2, 'task', 'pending', 'docs', 0, 2, '2', NULL, '[]', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
INSERT INTO task_dependencies (task_id, depends_on, dep_type, created_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000001901', 'c0c0e512-4a1b-4c2d-8e3f-000000001902', 'blocks', '2026-01-03T00:00:00Z');
