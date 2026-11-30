-- One open episode with no session or run.
INSERT INTO attention_states (entry_id, run_id, session_id, attention_id, state, reason, kind, fingerprint, payload, since, seen_at, updated_at)
VALUES ('session:6eb11823-57c3-5cef-ae2b-d12d96f38288', NULL, NULL, '773b35f1-9737-54e8-8a4f-c7c26d1a654a', 'blocked', 'synthetic_prompt', 'actionable', '26ed66a5c0e9cc70466358eeb04fafcb6a52fee961eac7cb0feddc5f8a4d15a4', '{"options": [{"option": 1, "label": "Yes"}, {"option": 2, "label": "No"}]}', '2100-01-01T00:00:00+00:00', NULL, '2100-01-01T00:00:00+00:00');
