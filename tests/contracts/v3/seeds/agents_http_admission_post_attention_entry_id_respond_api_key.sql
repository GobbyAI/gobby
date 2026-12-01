-- One open actionable episode offering options 1 and 2.
INSERT INTO attention_states (entry_id, run_id, session_id, attention_id, state, reason, kind, fingerprint, payload, since, seen_at, updated_at)
VALUES ('session:1b7d5399-059d-525c-923e-2091f3cfbe30', NULL, NULL, 'aaa599b1-dd67-5795-b077-d68164639280', 'blocked', 'synthetic_prompt', 'actionable', '8053c453977a7bee65cb39ead28c15eb76017998f863643266d9d228e90386bd', '{"options": [{"option": 1, "label": "Yes"}, {"option": 2, "label": "No"}]}', '2100-01-01T00:00:00+00:00', NULL, '2100-01-01T00:00:00+00:00');
