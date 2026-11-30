-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'b287459d-c5dc-567a-a9fd-c225559bbf5a';
-- One open episode with no session or run.
INSERT INTO attention_states (entry_id, run_id, session_id, attention_id, state, reason, kind, fingerprint, payload, since, seen_at, updated_at)
VALUES ('session:487f311b-31db-5b5a-9e7c-0176eb2c9dae', NULL, NULL, '02a64fcd-8d49-513a-85e5-c7b052541060', 'blocked', 'synthetic_prompt', 'actionable', '0b39427f7951e16b660b0690788865f0ada3a90e65534884222c5ddd64ca70c1', '{"options": [{"option": 1, "label": "Yes"}, {"option": 2, "label": "No"}]}', '2100-01-01T00:00:00+00:00', NULL, '2100-01-01T00:00:00+00:00');
