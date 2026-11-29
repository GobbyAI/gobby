-- Synthetic rows of one case, with fixed ids.
INSERT INTO workspaces (id, machine_id, ref, name, created_at, updated_at)
VALUES ('a83b7b43-2e30-587f-85a4-bf1ac24589c6', '21000000-0000-4000-8000-000000000002', 1010, 'gap-1010', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator, locator_key, host_epoch, title, rows, cols, project_id, attempt_started_at, created_at, updated_at)
VALUES ('c48d2584-e395-58f2-9963-fc21e32d617d', 'native', 'gobby', 'live', 'synthetic-spawn-c48d2584-e395-58f2-9963-fc21e32d617d', '21000000-0000-4000-8000-000000000002', '{"host_terminal_id": "synthetic-host-c48d2584-e395-58f2-9963-fc21e32d617d"}', 'synthetic-host-c48d2584-e395-58f2-9963-fc21e32d617d', 'synthetic-stale-epoch', NULL, 24, 80, 'e3344fff-b1d5-5959-b6ea-1ca8dd31d97d', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout, created_at, updated_at)
VALUES ('75914e83-a49c-5d42-992c-ac7adf0eca8c', 'a83b7b43-2e30-587f-85a4-bf1ac24589c6', 0, 'tab-0', 'e3344fff-b1d5-5959-b6ea-1ca8dd31d97d', 0, '{"kind": "pane", "pane_id": "acb68315-b5a4-59fd-a602-52a518a7433d"}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label, created_at, updated_at)
VALUES ('acb68315-b5a4-59fd-a602-52a518a7433d', '75914e83-a49c-5d42-992c-ac7adf0eca8c', 0, 'c48d2584-e395-58f2-9963-fc21e32d617d', false, 'p0', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
