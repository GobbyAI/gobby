-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '8fd9f1ca-24ba-539f-81c1-d1140dbd6cc0';
-- One open actionable episode offering options 1 and 2.
INSERT INTO attention_states (entry_id, run_id, session_id, attention_id, state, reason, kind, fingerprint, payload, since, seen_at, updated_at)
VALUES ('session:7ca4ff6d-1dcf-5342-bd7d-78828d2b27dd', NULL, NULL, 'bac6bb94-2334-51b4-a193-7ecc7260039f', 'blocked', 'synthetic_prompt', 'actionable', '16fe056303b6e571e8446c03814045e472474eec30856d364888aa729b5e1d38', '{"options": [{"option": 1, "label": "Yes"}, {"option": 2, "label": "No"}]}', '2100-01-01T00:00:00+00:00', NULL, '2100-01-01T00:00:00+00:00');
