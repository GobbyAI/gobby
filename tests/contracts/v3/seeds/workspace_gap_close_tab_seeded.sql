-- Synthetic rows of one case, with fixed ids.
INSERT INTO workspaces (id, machine_id, ref, name, created_at, updated_at)
VALUES ('dd104ef6-06b6-57f6-9c17-f8cc7df0bf20', '21000000-0000-4000-8000-000000000002', 1013, 'gap-1013', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator, locator_key, host_epoch, title, rows, cols, project_id, attempt_started_at, created_at, updated_at)
VALUES ('7ff8de22-13ec-50ef-b293-85a18dad62a6', 'native', 'gobby', 'live', 'synthetic-spawn-7ff8de22-13ec-50ef-b293-85a18dad62a6', '21000000-0000-4000-8000-000000000002', '{"host_terminal_id": "synthetic-host-7ff8de22-13ec-50ef-b293-85a18dad62a6"}', 'synthetic-host-7ff8de22-13ec-50ef-b293-85a18dad62a6', 'synthetic-stale-epoch', NULL, 24, 80, '3c8df7df-8cda-59d9-b7b9-c2f8d5dfb636', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout, created_at, updated_at)
VALUES ('fd7a0afd-3265-5501-93c8-c2ebf33598f1', 'dd104ef6-06b6-57f6-9c17-f8cc7df0bf20', 0, 'tab-0', '3c8df7df-8cda-59d9-b7b9-c2f8d5dfb636', 0, '{"kind": "pane", "pane_id": "4671217b-1ff2-5820-81a8-690e9d603ec2"}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label, created_at, updated_at)
VALUES ('4671217b-1ff2-5820-81a8-690e9d603ec2', 'fd7a0afd-3265-5501-93c8-c2ebf33598f1', 0, '7ff8de22-13ec-50ef-b293-85a18dad62a6', false, 'p0', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator, locator_key, host_epoch, title, rows, cols, project_id, attempt_started_at, created_at, updated_at)
VALUES ('3fc99cab-5557-55fb-a9c8-e1eb201ed0de', 'native', 'gobby', 'live', 'synthetic-spawn-3fc99cab-5557-55fb-a9c8-e1eb201ed0de', '21000000-0000-4000-8000-000000000002', '{"host_terminal_id": "synthetic-host-3fc99cab-5557-55fb-a9c8-e1eb201ed0de"}', 'synthetic-host-3fc99cab-5557-55fb-a9c8-e1eb201ed0de', 'synthetic-stale-epoch', NULL, 24, 80, '3c8df7df-8cda-59d9-b7b9-c2f8d5dfb636', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout, created_at, updated_at)
VALUES ('9bcab663-1482-5a2b-9534-d077bdf69a89', 'dd104ef6-06b6-57f6-9c17-f8cc7df0bf20', 1, 'tab-1', '3c8df7df-8cda-59d9-b7b9-c2f8d5dfb636', 1, '{"kind": "pane", "pane_id": "7877de55-8483-5ae2-95d1-905572dfb7f7"}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label, created_at, updated_at)
VALUES ('7877de55-8483-5ae2-95d1-905572dfb7f7', '9bcab663-1482-5a2b-9534-d077bdf69a89', 0, '3fc99cab-5557-55fb-a9c8-e1eb201ed0de', false, 'p1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
