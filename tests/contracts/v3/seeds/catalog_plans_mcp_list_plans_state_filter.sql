-- Root tasks in the case project.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('9933027b-ad02-5632-8c3f-e55d45e58069', '8cb6f1fc-627c-5dee-b43d-aef743c62808', 'Synthetic plan root', 2, 'epic', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('05a4b99e-edea-5740-8ebf-d5713bf47fcc', '8cb6f1fc-627c-5dee-b43d-aef743c62808', 'Synthetic archived root', 2, 'epic', 'pending', 'code', 0, 2, '2', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
-- Registered plan rows of the case project.
INSERT INTO plans (id, project_id, plan_id, plan_path, plan_hash, plan_kind, state, root_task_ref, created_at, updated_at, archived_at) VALUES ('f2802ff1-c473-581e-9ba8-0bc307d3f50c', '8cb6f1fc-627c-5dee-b43d-aef743c62808', 'task-1-synthetic', '.gobby/plans/task-1-synthetic.md', '0000000000000000000000000000000000000000000000000000000000000000', 'implementation', 'active', '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', NULL);
INSERT INTO plans (id, project_id, plan_id, plan_path, plan_hash, plan_kind, state, root_task_ref, created_at, updated_at, archived_at) VALUES ('73c5299c-a415-5ae7-a162-24681fe1b924', '8cb6f1fc-627c-5dee-b43d-aef743c62808', 'task-2-synthetic-archived', '.gobby/plans/task-2-synthetic-archived.md', '0000000000000000000000000000000000000000000000000000000000000000', 'implementation', 'archived', '2', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z');
