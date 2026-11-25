-- Synthetic rows of one case, with fixed ids.
INSERT INTO workspaces (id, machine_id, ref, name, created_at, updated_at)
VALUES ('71057a08-9a37-5bc0-8796-c19bbb83dba1', '21000000-0000-4000-8000-000000000002', 1003, 'gap-named', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator, locator_key, host_epoch, title, rows, cols, project_id, attempt_started_at, created_at, updated_at)
VALUES ('a69c7b36-56cd-577c-9538-540dbaa8233c', 'native', 'gobby', 'live', 'synthetic-spawn-a69c7b36-56cd-577c-9538-540dbaa8233c', '21000000-0000-4000-8000-000000000002', '{"host_terminal_id": "synthetic-host-a69c7b36-56cd-577c-9538-540dbaa8233c"}', 'synthetic-host-a69c7b36-56cd-577c-9538-540dbaa8233c', 'synthetic-stale-epoch', NULL, 24, 80, '4af828f1-3565-56c3-9782-67c2e18ac54c', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout, created_at, updated_at)
VALUES ('e38344f9-a662-5fe4-966b-21addc6e8a08', '71057a08-9a37-5bc0-8796-c19bbb83dba1', 0, 'tab-0', '4af828f1-3565-56c3-9782-67c2e18ac54c', 0, '{"kind": "pane", "pane_id": "432bb657-55ab-5025-a5d6-0610f51fa9e9"}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label, created_at, updated_at)
VALUES ('432bb657-55ab-5025-a5d6-0610f51fa9e9', 'e38344f9-a662-5fe4-966b-21addc6e8a08', 0, 'a69c7b36-56cd-577c-9538-540dbaa8233c', false, 'p0', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
