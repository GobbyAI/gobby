-- One open episode with no session or run.
INSERT INTO attention_states (entry_id, run_id, session_id, attention_id, state, reason, kind, fingerprint, payload, since, seen_at, updated_at)
VALUES ('session:7c37855c-4c56-5966-b0e2-c6ddc50c8671', NULL, NULL, 'abf51629-1476-5c8c-9cc3-cb3f51c0c998', 'blocked', 'synthetic_prompt', 'actionable', '232eb0ea97d4e334ab7be3e8dfe6c0138f8d852c663a2e8f1d99af04c330f9bd', '{"options": [{"option": 1, "label": "Yes"}, {"option": 2, "label": "No"}]}', '2100-01-01T00:00:00+00:00', NULL, '2100-01-01T00:00:00+00:00');
