-- One open task in the case project; the case's http seed claims it for the holder session, and
-- the claimer then takes it with force. Its updated_at is the seed's clock reading, inside the
-- run window, so the forced claim's bump is ranked.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2e0903', '855652c3-36ed-553b-8210-e6b8444f07c9', 'Synthetic contested task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', now());
