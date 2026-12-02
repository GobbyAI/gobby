INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout)
VALUES ('a3110000-0000-4000-8000-000000000012', 'a3110000-0000-4000-8000-000000000011',
        1, 'Synthetic tab', '00000000-0000-0000-0000-000000000e2e', 0,
        '{"kind":"split","axis":"vertical","ratio":0.2,"children":[
            {"kind":"pane","pane_id":"a3110000-0000-4000-8000-000000000013"},
            {"kind":"pane","pane_id":"a3110000-0000-4000-8000-000000000014"}
        ]}'::jsonb);

INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, project_id)
VALUES ('a3110000-0000-4000-8000-000000000016', 'native', 'gobby', 'pending', 'synthetic-pane-one',
        '21000000-0000-4000-8000-000000000002', '00000000-0000-0000-0000-000000000e2e'),
       ('a3110000-0000-4000-8000-000000000017', 'native', 'gobby', 'pending', 'synthetic-pane-two',
        '21000000-0000-4000-8000-000000000002', '00000000-0000-0000-0000-000000000e2e')
ON CONFLICT (id) DO NOTHING;

INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal)
VALUES ('a3110000-0000-4000-8000-000000000013', 'a3110000-0000-4000-8000-000000000012',
        1, 'a3110000-0000-4000-8000-000000000016', false),
       ('a3110000-0000-4000-8000-000000000014', 'a3110000-0000-4000-8000-000000000012',
        2, 'a3110000-0000-4000-8000-000000000017', false);
