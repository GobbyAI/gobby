-- Two open root tasks in the case project and no edge; the first is recorded as discovered from
-- the second. The new edge's identity id is the shared counter and is ranked; the dependent
-- task's updated_at is the seed's clock reading, inside the run window, so its bump is ranked.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2d1101', '11a79e8e-fb5f-5cee-b531-d33b2427cd70', 'Synthetic discovered task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', now()),
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2d1102', '11a79e8e-fb5f-5cee-b531-d33b2427cd70', 'Synthetic source task', 2, 'task', 'pending', 'docs', 0, 2, '2', NULL, '[]', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
