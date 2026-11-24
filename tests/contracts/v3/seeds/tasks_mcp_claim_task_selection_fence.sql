-- Two open tasks in the case project: the task a pending fencing call is bound to, and the target.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b4c01', 'ce5ae4b8-65bf-50ab-a962-3304a3071413', 'Synthetic bound task', 2, 'task', 'pending', 'code', 0, 1, '1'),
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b4c02', 'ce5ae4b8-65bf-50ab-a962-3304a3071413', 'Synthetic target task', 2, 'task', 'pending', 'code', 0, 2, '2');
