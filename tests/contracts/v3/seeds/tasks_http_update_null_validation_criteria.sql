-- One open task with validation criteria; the update sets validation_criteria to null.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, validation_criteria, created_at, updated_at)
VALUES
  ('08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b1801', 'eea54337-137c-5025-a0a4-ba6618c6e24f', 'Synthetic criteria task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', 'Synthetic seeded criteria', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
