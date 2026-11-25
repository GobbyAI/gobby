-- One task #1 already claimed by the seat's fixed session (8dce8d10-...,
-- recorder_v3_seeds.fixed_session_id), as the claim_task call the envelope reports left it;
-- the seat's session variables do not hold the claim yet.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, claimed_by_session_id, created_at, updated_at)
VALUES
  ('1085d699-97d0-5877-a4a1-b46a8e559a09', '3f6674df-544a-5b36-8ed9-ed1070cc99ec', 'Synthetic claimed task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '8dce8d10-8087-55ef-8b9b-f025741d67d6', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
