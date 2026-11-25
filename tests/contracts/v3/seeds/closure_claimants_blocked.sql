-- An open task carrying the claimants label, claimed by the closer and by a second session of the case
-- project (fixed id, seq 2). The claimants fact reads every claimed link of the task itself.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, had_edits, message_count, turn_count, tool_call_count)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b5e01', 'synthetic-other-claimant', (SELECT machine_id FROM sessions WHERE external_id = 'closure_claimants_blocked/closer'), 'claude', '5d20a5db-18bf-5701-98c0-3d78078bc772', 'active', 2, FALSE, 0, 0, 0);
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0036', '5d20a5db-18bf-5701-98c0-3d78078bc772', 'Synthetic closure vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-claimants"]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO session_tasks (id, session_id, task_id, action, created_at)
OVERRIDING SYSTEM VALUE
VALUES
  (905101, (SELECT id FROM sessions WHERE external_id = 'closure_claimants_blocked/closer'), 'c1050a01-1d2e-4b6a-8c90-5e1f2a3b0036', 'claimed', '2026-01-01T00:00:00Z'),
  (905102, 'c1050a01-1d2e-4b6a-8c90-5e1f2a3b5e01', 'c1050a01-1d2e-4b6a-8c90-5e1f2a3b0036', 'claimed', '2026-01-02T00:00:00Z');
