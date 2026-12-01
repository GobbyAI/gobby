-- One open episode with no session or run.
INSERT INTO attention_states (entry_id, run_id, session_id, attention_id, state, reason, kind, fingerprint, payload, since, seen_at, updated_at)
VALUES ('session:3abb8b56-a939-5592-8bce-d0fa993d4b3b', NULL, NULL, '4c21c37e-5942-54ef-adf8-2e2af50172ab', 'blocked', 'synthetic_prompt', 'actionable', 'c0add74c5e6d0ea58221077a564c6559ddbc156fcee44ade296dc40592bb0d73', '{"options": [{"option": 1, "label": "Yes"}, {"option": 2, "label": "No"}]}', '2100-01-01T00:00:00+00:00', NULL, '2100-01-01T00:00:00+00:00');
