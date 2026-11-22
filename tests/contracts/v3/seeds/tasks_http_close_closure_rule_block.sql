-- One open code task in the case project carrying the gated label and no implementation attestation.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, labels)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b4c61', 'c4efd7a8-989a-5444-8890-6c65bc3eba37', 'Synthetic gated task', 2, 'task', 'pending', 'code', 0, 1, '1', '["synthetic-gated"]');
