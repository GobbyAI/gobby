-- Synthetic rows of one case, with fixed ids.
INSERT INTO workspaces (id, machine_id, ref, name, created_at, updated_at)
VALUES ('c251d2cd-ebec-5bbb-89d8-360dfff77c82', '21000000-0000-4000-8000-000000000002', 1009, 'gap-1009', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator, locator_key, host_epoch, title, rows, cols, project_id, attempt_started_at, created_at, updated_at)
VALUES ('79512271-3fa3-5104-ba91-e0ded5e34d8d', 'native', 'gobby', 'live', 'synthetic-spawn-79512271-3fa3-5104-ba91-e0ded5e34d8d', '21000000-0000-4000-8000-000000000002', '{"host_terminal_id": "synthetic-host-79512271-3fa3-5104-ba91-e0ded5e34d8d"}', 'synthetic-host-79512271-3fa3-5104-ba91-e0ded5e34d8d', 'synthetic-stale-epoch', NULL, 24, 80, '8505f3f1-4928-5481-9f54-bf1660d08104', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout, created_at, updated_at)
VALUES ('e3bf0d3a-5f1c-5785-ab36-9a008412607e', 'c251d2cd-ebec-5bbb-89d8-360dfff77c82', 0, 'tab-0', '8505f3f1-4928-5481-9f54-bf1660d08104', 0, '{"kind": "pane", "pane_id": "a1fc504a-74b5-5114-b830-416fc17e7e0c"}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label, created_at, updated_at)
VALUES ('a1fc504a-74b5-5114-b830-416fc17e7e0c', 'e3bf0d3a-5f1c-5785-ab36-9a008412607e', 0, '79512271-3fa3-5104-ba91-e0ded5e34d8d', false, 'p0', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
