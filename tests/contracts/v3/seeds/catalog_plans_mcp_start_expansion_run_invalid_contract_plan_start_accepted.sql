-- Tasks of the case project.
INSERT INTO tasks (id, project_id, parent_task_id, title, description, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at) VALUES ('9fb630bb-522f-5464-b18c-c8db2fa1c1c7', '5e9be233-3e68-5efe-bc45-921fed22f339', NULL, 'Synthetic expansion root', NULL, 2, 'epic', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
-- Registered plan rows of the case project.
INSERT INTO plans (id, project_id, plan_id, plan_path, plan_hash, plan_kind, state, root_task_ref, created_at, updated_at, archived_at) VALUES ('4e9b2b80-70f7-5829-862d-3cc841265ebe', '5e9be233-3e68-5efe-bc45-921fed22f339', 'task-1-synthetic', '.gobby/plans/task-1-synthetic.md', '0000000000000000000000000000000000000000000000000000000000000000', 'implementation', 'active', '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', NULL);
-- The case checkout has an empty code index.
INSERT INTO code_indexed_projects (id) VALUES ('5e9be233-3e68-5efe-bc45-921fed22f339');
INSERT INTO code_indexed_project_states (machine_id, project_id, root_path, total_files, total_symbols, last_indexed_at, index_duration_ms) SELECT machine_id, project_id, root_path, 0, 0, '2026-01-01T00:00:00Z', 0 FROM project_checkouts WHERE project_id = '5e9be233-3e68-5efe-bc45-921fed22f339';
