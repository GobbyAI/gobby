-- One labelled task with a description and validation criteria in the case project, read by its UUID.
INSERT INTO tasks (id, project_id, title, description, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, labels, validation_criteria, created_at, updated_at)
VALUES
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e0501', '0d1ba09c-adbb-5592-a7b5-53e7534b6ebc', 'Synthetic uuid read task', 'Synthetic description text.', 1, 'feature', 'pending', 'code', 0, 1, '1', '["synthetic-red"]', 'Synthetic criteria text.', '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z');
