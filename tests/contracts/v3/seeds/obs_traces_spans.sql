-- Three traces with fixed ids and nanosecond times, shared by every case of the traces
-- group: each case applies it and a later application adds nothing, so every case sees the
-- same five spans in either order. Trace A has the fixed project and session, trace B the
-- same session in another project and an ERROR root, trace C no attributes.
INSERT INTO spans (span_id, trace_id, parent_span_id, name, kind, start_time_ns, end_time_ns, status, status_message, attributes_json, events_json)
VALUES
  ('0b5e00000000da01', '0b5e0000000000000000000000000d01', NULL, 'synthetic.root.alpha', 'INTERNAL', 1763629200000000000, 1763629200050000000, 'OK', NULL, '{"project_id": "0b5e0000-0000-4000-8000-000000000d0a", "session_id": "0b5e0000-0000-4000-8000-000000000d5a"}', '[]'),
  ('0b5e00000000da02', '0b5e0000000000000000000000000d01', '0b5e00000000da01', 'synthetic.child.alpha', 'INTERNAL', 1763629200010000000, 1763629200040000000, 'OK', NULL, '{"project_id": "0b5e0000-0000-4000-8000-000000000d0a", "session_id": "0b5e0000-0000-4000-8000-000000000d5a"}', '[{"name": "synthetic.event"}]'),
  ('0b5e00000000db01', '0b5e0000000000000000000000000d02', NULL, 'synthetic.root.beta', 'SERVER', 1763629300000000000, 1763629300120000000, 'ERROR', 'synthetic failure', '{"project_id": "0b5e0000-0000-4000-8000-000000000d0b", "session_id": "0b5e0000-0000-4000-8000-000000000d5a"}', '[]'),
  ('0b5e00000000db02', '0b5e0000000000000000000000000d02', '0b5e00000000db01', 'synthetic.child.beta', 'INTERNAL', 1763629300020000000, 1763629300100000000, 'ERROR', NULL, '{"project_id": "0b5e0000-0000-4000-8000-000000000d0b"}', '[]'),
  ('0b5e00000000dc01', '0b5e0000000000000000000000000d03', NULL, 'synthetic.root.gamma', 'INTERNAL', 1763629400000000000, NULL, 'UNSET', NULL, '{}', '[]')
ON CONFLICT (span_id) DO NOTHING;
