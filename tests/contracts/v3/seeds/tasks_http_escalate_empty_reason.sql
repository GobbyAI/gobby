-- One open, unclaimed task in the case project; the escalation gives an empty reason. Its
-- updated_at is the seed's clock reading, inside the run window, so the escalation's bump is ranked.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2e0914', 'cc7fbc60-0bff-56f3-b8f3-7e060a160918', 'Synthetic unexplained task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', now());
