-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'c3a7c88d-3792-5049-ba92-f99640e95920';
-- One open episode with no session or run.
INSERT INTO attention_states (entry_id, run_id, session_id, attention_id, state, reason, kind, fingerprint, payload, since, seen_at, updated_at)
VALUES ('session:1973a276-bbe7-5dc8-950e-5859ddfb1ff8', NULL, NULL, '714de29f-9b86-57ea-9f03-116ad9683526', 'blocked', 'synthetic_prompt', 'actionable', '8ce7752163ee13446154ced5d70313a3198553fe31e3d877e30f28e812d241dc', '{"options": [{"option": 1, "label": "Yes"}, {"option": 2, "label": "No"}]}', '2100-01-01T00:00:00+00:00', NULL, '2100-01-01T00:00:00+00:00');
