-- Three unmodeled observations under a source of this case only, with run-relative
-- times so the listing's count-then-recency order is fixed.
INSERT INTO unmodeled_observations (source, kind, name, server_name, tool_type, count, first_seen_at, last_seen_at, example_session_id, sample_keys, sample_hash)
VALUES
  ('obs-observations-source-kind', 'payload_key', 'synthetic_key_alpha', '', '', 5, now() - interval '3 hours', now() - interval '1 hour', '0b5e0000-0000-4000-8000-000000000e01', '["alpha", "beta"]', 'synthetic-hash-alpha'),
  ('obs-observations-source-kind', 'payload_key', 'synthetic_key_beta', '', '', 2, now() - interval '4 hours', now() - interval '2 hours', NULL, '[]', 'synthetic-hash-beta'),
  ('obs-observations-source-kind', 'tool_field', 'synthetic_field_gamma', 'synthetic-server', 'mcp', 2, now() - interval '5 hours', now() - interval '3 hours', NULL, '["gamma"]', 'synthetic-hash-gamma');
