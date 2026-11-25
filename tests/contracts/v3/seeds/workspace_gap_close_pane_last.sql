-- Synthetic rows of one case, with fixed ids.
INSERT INTO workspaces (id, machine_id, ref, name, created_at, updated_at)
VALUES ('be864b6b-12e8-5816-ad28-b07dca7a6411', '21000000-0000-4000-8000-000000000002', 1020, 'gap-1020', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator, locator_key, host_epoch, title, rows, cols, project_id, attempt_started_at, created_at, updated_at)
VALUES ('ccaa7e57-9152-5410-a860-e1aa3c7ca347', 'native', 'gobby', 'live', 'synthetic-spawn-ccaa7e57-9152-5410-a860-e1aa3c7ca347', '21000000-0000-4000-8000-000000000002', '{"host_terminal_id": "synthetic-host-ccaa7e57-9152-5410-a860-e1aa3c7ca347"}', 'synthetic-host-ccaa7e57-9152-5410-a860-e1aa3c7ca347', 'synthetic-stale-epoch', NULL, 24, 80, 'c66202d7-9f80-5756-9369-c99818e1fb9a', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout, created_at, updated_at)
VALUES ('9d0a4836-f0e2-5ebf-99ff-9dff3e8ff296', 'be864b6b-12e8-5816-ad28-b07dca7a6411', 0, 'tab-0', 'c66202d7-9f80-5756-9369-c99818e1fb9a', 0, '{"kind": "pane", "pane_id": "31caf34f-2273-5028-a3a2-16aa2e0ba0c2"}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label, created_at, updated_at)
VALUES ('31caf34f-2273-5028-a3a2-16aa2e0ba0c2', '9d0a4836-f0e2-5ebf-99ff-9dff3e8ff296', 0, 'ccaa7e57-9152-5410-a860-e1aa3c7ca347', false, 'p0', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator, locator_key, host_epoch, title, rows, cols, project_id, attempt_started_at, created_at, updated_at)
VALUES ('1458eb76-7325-5b58-b757-05bfe3e7c32c', 'native', 'gobby', 'live', 'synthetic-spawn-1458eb76-7325-5b58-b757-05bfe3e7c32c', '21000000-0000-4000-8000-000000000002', '{"host_terminal_id": "synthetic-host-1458eb76-7325-5b58-b757-05bfe3e7c32c"}', 'synthetic-host-1458eb76-7325-5b58-b757-05bfe3e7c32c', 'synthetic-stale-epoch', NULL, 24, 80, 'c66202d7-9f80-5756-9369-c99818e1fb9a', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout, created_at, updated_at)
VALUES ('787fd156-b54b-5191-aa2f-c966d33c3e51', 'be864b6b-12e8-5816-ad28-b07dca7a6411', 1, 'tab-1', 'c66202d7-9f80-5756-9369-c99818e1fb9a', 1, '{"kind": "pane", "pane_id": "d7368470-be39-5d67-9fc0-b3507221c288"}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label, created_at, updated_at)
VALUES ('d7368470-be39-5d67-9fc0-b3507221c288', '787fd156-b54b-5191-aa2f-c966d33c3e51', 0, '1458eb76-7325-5b58-b757-05bfe3e7c32c', false, 'p1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
