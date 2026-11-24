-- One open task with a manual, an expansion and two observed file rows; the update declares one
-- new path and one path that is already observed.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b0401', 'cc3ee520-ecb8-527e-863c-5912d7033041', 'Synthetic scoped task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO task_affected_files (task_id, file_path, annotation_source)
VALUES
  ('08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b0401', 'docs/synthetic/manual.md', 'manual'),
  ('08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b0401', 'docs/synthetic/expansion.md', 'expansion'),
  ('08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b0401', 'docs/synthetic/observed.md', 'observed'),
  ('08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b0401', 'docs/synthetic/overlap.md', 'observed');
