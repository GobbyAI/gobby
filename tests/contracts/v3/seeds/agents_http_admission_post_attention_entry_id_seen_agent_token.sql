-- Pin the runner principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '67f33267-cf1d-5298-b3c9-dbfd72c697b1';
-- One open episode with no session or run.
INSERT INTO attention_states (entry_id, run_id, session_id, attention_id, state, reason, kind, fingerprint, payload, since, seen_at, updated_at)
VALUES ('session:54923e78-ecee-5663-b436-c49b34ff7536', NULL, NULL, '717bdefe-7e11-53d4-a9fe-e249e8601219', 'blocked', 'synthetic_prompt', 'actionable', '87a02f2efa406a7a3cedb8603f2b6286dd05b3e0bc9c0935f6af9efe13544fad', '{"options": [{"option": 1, "label": "Yes"}, {"option": 2, "label": "No"}]}', '2100-01-01T00:00:00+00:00', NULL, '2100-01-01T00:00:00+00:00');
