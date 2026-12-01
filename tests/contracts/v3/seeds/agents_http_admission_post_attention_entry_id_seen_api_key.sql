-- One open episode with no session or run.
INSERT INTO attention_states (entry_id, run_id, session_id, attention_id, state, reason, kind, fingerprint, payload, since, seen_at, updated_at)
VALUES ('session:86d8a549-95c3-5030-9bb4-fef7cc4e80a2', NULL, NULL, 'ddc8d9a0-f437-59b3-a328-a24ccaafdb48', 'blocked', 'synthetic_prompt', 'actionable', '5eaa25f27dd9348479ce76b5f916adb7139e93ed61920d8002cb3ba4dca9953b', '{"options": [{"option": 1, "label": "Yes"}, {"option": 2, "label": "No"}]}', '2100-01-01T00:00:00+00:00', NULL, '2100-01-01T00:00:00+00:00');
