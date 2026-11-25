-- One closed task in the case project; the seeded claimer asks for it.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2e0904', 'fc514f41-2725-5915-90ce-2a09d3aff0b2', 'Synthetic finished task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', 'done', '2026-01-02T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z');
