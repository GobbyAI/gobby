-- One open episode with no session or run.
INSERT INTO attention_states (entry_id, run_id, session_id, attention_id, state, reason, kind, fingerprint, payload, since, seen_at, updated_at)
VALUES ('session:2be0c312-5104-5154-9114-39eef7ebba2c', NULL, NULL, 'e2905d4d-b444-5263-b651-60f352a703b7', 'blocked', 'synthetic_prompt', 'actionable', 'dd9300a7aad7a3c4c87b3c28c6e417d7c2e02fecf78c49d212fa3121c8df0e6a', '{"options": [{"option": 1, "label": "Yes"}, {"option": 2, "label": "No"}]}', '2100-01-01T00:00:00+00:00', NULL, '2100-01-01T00:00:00+00:00');
