-- One open episode with no session or run.
INSERT INTO attention_states (entry_id, run_id, session_id, attention_id, state, reason, kind, fingerprint, payload, since, seen_at, updated_at)
VALUES ('session:0523d579-58dc-5aa4-a25a-c0469f7af134', NULL, NULL, '1704305e-fd1e-59c1-a0f3-463174b503f7', 'blocked', 'synthetic_prompt', 'actionable', '4e316a837ade99890d91a4935d47bac6f10b3cfdc6c0a144518d2c6474ed409f', '{"options": [{"option": 1, "label": "Yes"}, {"option": 2, "label": "No"}]}', '2100-01-01T00:00:00+00:00', NULL, '2100-01-01T00:00:00+00:00');
