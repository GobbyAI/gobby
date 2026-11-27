-- Synthetic rows of one case, with fixed ids.
INSERT INTO workspaces (id, machine_id, ref, name, created_at, updated_at)
VALUES ('2dc7e403-d52d-5ada-b294-6370906d358d', '21000000-0000-4000-8000-000000000002', 1034, 'gap-1034', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator, locator_key, host_epoch, title, rows, cols, project_id, attempt_started_at, created_at, updated_at)
VALUES ('bbbbe7c7-5d02-59c9-8339-e1e7590a69ca', 'native', 'gobby', 'orphaned','synthetic-spawn-bbbbe7c7-5d02-59c9-8339-e1e7590a69ca', '21000000-0000-4000-8000-000000000002', '{"host_terminal_id": "synthetic-host-bbbbe7c7-5d02-59c9-8339-e1e7590a69ca"}', 'synthetic-host-bbbbe7c7-5d02-59c9-8339-e1e7590a69ca', 'synthetic-stale-epoch', NULL, 24, 80, '9deff9e9-ecb6-51bd-b978-403f0f13d9c4', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout, created_at, updated_at)
VALUES ('74267e09-c8ce-5549-a295-96a03dbeee93', '2dc7e403-d52d-5ada-b294-6370906d358d', 0, 'tab-0', '9deff9e9-ecb6-51bd-b978-403f0f13d9c4', 0, '{"kind": "pane", "pane_id": "fbb3c429-f3a5-5bf1-9f8f-266f746cab7e"}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label, created_at, updated_at)
VALUES ('fbb3c429-f3a5-5bf1-9f8f-266f746cab7e', '74267e09-c8ce-5549-a295-96a03dbeee93', 0, 'bbbbe7c7-5d02-59c9-8339-e1e7590a69ca', false, 'p0', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
