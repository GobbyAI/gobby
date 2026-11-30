-- One open episode with no session or run.
INSERT INTO attention_states (entry_id, run_id, session_id, attention_id, state, reason, kind, fingerprint, payload, since, seen_at, updated_at)
VALUES ('session:23c7da27-0baa-5c43-b561-82b005315dcf', NULL, NULL, '473aafed-5bcd-5a28-93ce-c70ae854df7d', 'blocked', 'synthetic_prompt', 'actionable', '1483684568502d174afcdf1c2e8e40c560458500aab75acf34c45e25e324afb7', '{"options": [{"option": 1, "label": "Yes"}, {"option": 2, "label": "No"}]}', '2100-01-01T00:00:00+00:00', NULL, '2100-01-01T00:00:00+00:00');
