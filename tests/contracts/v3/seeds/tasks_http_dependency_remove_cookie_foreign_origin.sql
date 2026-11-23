-- Two open root tasks in the case project, the first blocked by the second; the delete through a
-- signed-in session cookie, carrying a foreign Origin, targets that edge. The dependent task's
-- updated_at is the seed's clock reading, inside the run window, so its bump is ranked.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000005801', '41faa2d2-d157-58e9-b366-89a1f0947b60', 'Synthetic foreign origin dependent task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', now()),
  ('c0c0e512-4a1b-4c2d-8e3f-000000005802', '41faa2d2-d157-58e9-b366-89a1f0947b60', 'Synthetic foreign origin blocker task', 2, 'task', 'pending', 'docs', 0, 2, '2', NULL, '[]', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
INSERT INTO task_dependencies (task_id, depends_on, dep_type, created_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000005801', 'c0c0e512-4a1b-4c2d-8e3f-000000005802', 'blocks', '2026-01-03T00:00:00Z');
