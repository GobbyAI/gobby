-- One closed task in the case project with a description; the reopen through a signed-in session
-- cookie, carrying a foreign Origin, names a reason. Its updated_at is the seed's clock reading,
-- inside the run window, so a reopen's bump is ranked.
INSERT INTO tasks (id, project_id, title, description, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000006301', 'be0c9e65-5d05-5381-894c-af78b3f29750', 'Synthetic foreign origin closed task', 'Synthetic description.', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', 'done', '2026-01-02T00:00:00Z', '2026-01-01T00:00:00Z', now());
