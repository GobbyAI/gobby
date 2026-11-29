-- One open task in the case project carrying the repository label. The project's checkout row is
-- pointed at a directory that does not exist, so the close resolves no repository for the task.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0011', 'b5a93b3b-1393-5ddf-8a2f-7e4c07dac53f', 'Synthetic closure vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-repository_available"]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
UPDATE project_checkouts SET root_path = root_path || '-missing' WHERE project_id = 'b5a93b3b-1393-5ddf-8a2f-7e4c07dac53f';
