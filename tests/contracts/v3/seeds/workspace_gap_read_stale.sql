-- Synthetic rows of one case, with fixed ids.
INSERT INTO workspaces (id, machine_id, ref, name, created_at, updated_at)
VALUES ('05d3d7b4-7197-529f-8f68-cd9c233ac92b', '21000000-0000-4000-8000-000000000002', 1033, 'gap-1033', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator, locator_key, host_epoch, title, rows, cols, project_id, attempt_started_at, created_at, updated_at)
VALUES ('0d4c4ae0-adf7-5e9d-b7c0-2ea552887672', 'native', 'gobby', 'live', 'synthetic-spawn-0d4c4ae0-adf7-5e9d-b7c0-2ea552887672', '21000000-0000-4000-8000-000000000002', '{"host_terminal_id": "synthetic-host-0d4c4ae0-adf7-5e9d-b7c0-2ea552887672"}', 'synthetic-host-0d4c4ae0-adf7-5e9d-b7c0-2ea552887672', 'synthetic-stale-epoch', NULL, 24, 80, '2c265203-b56e-5d67-9232-e61503b8f58e', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout, created_at, updated_at)
VALUES ('5a5ad241-41e1-5ff9-9b20-707c0e3ae2f7', '05d3d7b4-7197-529f-8f68-cd9c233ac92b', 0, 'tab-0', '2c265203-b56e-5d67-9232-e61503b8f58e', 0, '{"kind": "pane", "pane_id": "941ebf10-cddc-5a33-b5b4-7820a4e4f49d"}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label, created_at, updated_at)
VALUES ('941ebf10-cddc-5a33-b5b4-7820a4e4f49d', '5a5ad241-41e1-5ff9-9b20-707c0e3ae2f7', 0, '0d4c4ae0-adf7-5e9d-b7c0-2ea552887672', false, 'p0', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
