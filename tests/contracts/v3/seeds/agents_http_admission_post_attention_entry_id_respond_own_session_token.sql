-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '2d0b34b4-985b-5a56-b287-894662f43d22';
-- One open actionable episode offering options 1 and 2.
INSERT INTO attention_states (entry_id, run_id, session_id, attention_id, state, reason, kind, fingerprint, payload, since, seen_at, updated_at)
VALUES ('session:4ab6b9c6-8d35-5c2b-83ba-1ab6b7cd8f37', NULL, NULL, 'cb371cdb-24ad-5ac3-8c6e-ba70d244d7f6', 'blocked', 'synthetic_prompt', 'actionable', '45a240bc91d023190b055dee613f777548d131fd08dd3c3a3a720551fae5d011', '{"options": [{"option": 1, "label": "Yes"}, {"option": 2, "label": "No"}]}', '2100-01-01T00:00:00+00:00', NULL, '2100-01-01T00:00:00+00:00');
