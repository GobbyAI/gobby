-- One open episode; the request names another episode.
INSERT INTO attention_states (entry_id, run_id, session_id, attention_id, state, reason, kind, fingerprint, payload, since, seen_at, updated_at)
VALUES ('session:e881488d-a37d-5cea-889e-5b014698033f', NULL, NULL, '0d596ac7-ab00-5644-8e6d-08f06bab0ddb', 'blocked', 'synthetic_prompt', 'actionable', 'd0279a82cc4f1e10e2d34c470afad5f46c6abe231c3f6248ed4c5be301942389', '{"options": [{"option": 1, "label": "Yes"}, {"option": 2, "label": "No"}]}', '2100-01-01T00:00:00+00:00', NULL, '2100-01-01T00:00:00+00:00');
