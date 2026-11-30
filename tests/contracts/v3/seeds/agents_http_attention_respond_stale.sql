-- One open episode; the request names another episode.
INSERT INTO attention_states (entry_id, run_id, session_id, attention_id, state, reason, kind, fingerprint, payload, since, seen_at, updated_at)
VALUES ('session:ab08abd7-2465-5d82-88ba-ddeb4274f4c2', NULL, NULL, '21a14b01-22cc-517a-98cd-263ff82f844f', 'blocked', 'synthetic_prompt', 'actionable', '018955c52f9f9434ad26e0f38a495265bd483d25910a8f86a05229c918c337b7', '{"options": [{"option": 1, "label": "Yes"}, {"option": 2, "label": "No"}]}', '2100-01-01T00:00:00+00:00', NULL, '2100-01-01T00:00:00+00:00');
