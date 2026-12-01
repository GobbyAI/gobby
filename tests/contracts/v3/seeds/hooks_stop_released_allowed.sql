-- One open task #1 in the case project; the case's http seeds claim it for the seat and then
-- release that claim through the operator's release-claim route, so the stop finds no claim.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('06ba5edd-29bd-5666-a891-ffcc1d659765', '04b4f5ff-708d-53fa-8a6c-9b20b9b8f23f', 'Synthetic released task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
