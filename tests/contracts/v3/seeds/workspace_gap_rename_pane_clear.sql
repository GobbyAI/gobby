-- Synthetic rows of one case, with fixed ids.
INSERT INTO workspaces (id, machine_id, ref, name, created_at, updated_at)
VALUES ('6373cf98-28bc-55de-a1c8-0646d0c586c8', '21000000-0000-4000-8000-000000000002', 1029, 'gap-1029', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator, locator_key, host_epoch, title, rows, cols, project_id, attempt_started_at, created_at, updated_at)
VALUES ('00a58755-b693-58eb-a69e-4fe5facb0f92', 'native', 'gobby', 'live', 'synthetic-spawn-00a58755-b693-58eb-a69e-4fe5facb0f92', '21000000-0000-4000-8000-000000000002', '{"host_terminal_id": "synthetic-host-00a58755-b693-58eb-a69e-4fe5facb0f92"}', 'synthetic-host-00a58755-b693-58eb-a69e-4fe5facb0f92', 'synthetic-stale-epoch', NULL, 24, 80, '226f8711-4e8c-586a-b8f0-9b98ef513937', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout, created_at, updated_at)
VALUES ('a0acac3b-e323-565c-84f3-1d1453ebbbca', '6373cf98-28bc-55de-a1c8-0646d0c586c8', 0, 'tab-0', '226f8711-4e8c-586a-b8f0-9b98ef513937', 0, '{"kind": "pane", "pane_id": "47aaf3f8-3304-56a8-9e64-2e9ca62cbfee"}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label, created_at, updated_at)
VALUES ('47aaf3f8-3304-56a8-9e64-2e9ca62cbfee', 'a0acac3b-e323-565c-84f3-1d1453ebbbca', 0, '00a58755-b693-58eb-a69e-4fe5facb0f92', false, 'p0', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
