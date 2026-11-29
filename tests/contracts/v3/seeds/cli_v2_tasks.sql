-- The cli_v2 family project's task fixture. Every case that reads or writes tasks starts from it,
-- so no case sees another case's writes: the project's expansion runs, plans and tasks are
-- removed first (dependencies go with their tasks), then six synthetic tasks are seeded.
-- The plan fixture project's code index row, which cli_v2_code_index.sql adds for the isolated
-- daemon's machine, is removed too; that machine's own checkouts stay. So are the tasks of the
-- project with no checkout, which cli_v2_tasks_no_checkout.sql moves #4 into. The synthetic
-- expansion prompts that cli_v2_expansion_prompts.sql adds go as well, so a case that renders an
-- expansion prompt sees them only when its own seeds add them.
-- #1 is an epic with the child #2; #3 blocks #2; #4 is closed with the git fixture's commit
-- linked; #5 is escalated; #6 stands alone.
DELETE FROM code_indexed_project_states
WHERE machine_id = '21000000-0000-4000-8000-000000000002'
  AND project_id = '5a4db0c5-0000-4000-8000-00000000c11b';
DELETE FROM expansion_runs WHERE project_id = '00000000-0000-0000-0000-000000000e2e';
DELETE FROM plans WHERE project_id = '00000000-0000-0000-0000-000000000e2e';
DELETE FROM prompts
WHERE id IN ('c2000000-0000-4000-8000-00000000c121', 'c2000000-0000-4000-8000-00000000c122');
DELETE FROM tasks
WHERE project_id IN ('00000000-0000-0000-0000-000000000e2e', 'c2000000-0000-4000-8000-0000000000f0');
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, commits, closed_reason, closed_at, escalated_at, escalation_reason, is_escalated, created_at, updated_at)
VALUES
  ('c2000000-0000-4000-8000-000000000001', '00000000-0000-0000-0000-000000000e2e', 'Synthetic parent epic', 1, 'epic', 'pending', 'code', 0, 1, '1', NULL, '[]', NULL, NULL, NULL, NULL, NULL, FALSE, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c2000000-0000-4000-8000-000000000002', '00000000-0000-0000-0000-000000000e2e', 'Synthetic child task', 2, 'task', 'pending', 'code', 0, 2, '1.2', 'c2000000-0000-4000-8000-000000000001', '["synthetic-label"]', NULL, NULL, NULL, NULL, NULL, FALSE, '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z'),
  ('c2000000-0000-4000-8000-000000000003', '00000000-0000-0000-0000-000000000e2e', 'Synthetic blocker task', 2, 'bug', 'pending', 'code', 0, 3, '3', NULL, '[]', NULL, NULL, NULL, NULL, NULL, FALSE, '2026-01-03T00:00:00Z', '2026-01-03T00:00:00Z'),
  ('c2000000-0000-4000-8000-000000000004', '00000000-0000-0000-0000-000000000e2e', 'Synthetic closed task', 3, 'chore', 'pending', 'code', 0, 4, '4', NULL, '[]', '["26ef6873dd35f86efbc5cd66a5849f88ba4f2d73"]', 'completed', '2026-01-04T12:00:00Z', NULL, NULL, FALSE, '2026-01-04T00:00:00Z', '2026-01-04T12:00:00Z'),
  ('c2000000-0000-4000-8000-000000000005', '00000000-0000-0000-0000-000000000e2e', 'Synthetic escalated task', 2, 'feature', 'pending', 'code', 0, 5, '5', NULL, '[]', NULL, NULL, NULL, '2026-01-05T12:00:00Z', 'Synthetic escalation reason.', TRUE, '2026-01-05T00:00:00Z', '2026-01-05T12:00:00Z'),
  ('c2000000-0000-4000-8000-000000000006', '00000000-0000-0000-0000-000000000e2e', 'Synthetic standalone task', 3, 'task', 'pending', 'code', 0, 6, '6', NULL, '[]', NULL, NULL, NULL, NULL, NULL, FALSE, '2026-01-06T00:00:00Z', '2026-01-06T00:00:00Z');
INSERT INTO task_dependencies (task_id, depends_on, dep_type, created_at)
VALUES
  ('c2000000-0000-4000-8000-000000000002', 'c2000000-0000-4000-8000-000000000003', 'blocks', '2026-01-07T00:00:00Z');
