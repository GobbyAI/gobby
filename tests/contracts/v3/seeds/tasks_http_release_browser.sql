-- One open task in the case project; the case's http seed claims it for the seeded session, and the
-- confined browser cookie must not clear that claim. Its updated_at is the seed's clock reading,
-- inside the run window, so the seed claim's bump is ranked.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000004401', '585e167e-3640-5f69-97e4-f8fee9cd5046', 'Synthetic browser held task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', now());
