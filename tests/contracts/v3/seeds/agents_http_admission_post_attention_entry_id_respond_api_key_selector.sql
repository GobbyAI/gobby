-- One open actionable episode offering options 1 and 2.
INSERT INTO attention_states (entry_id, run_id, session_id, attention_id, state, reason, kind, fingerprint, payload, since, seen_at, updated_at)
VALUES ('session:200be8c6-e18f-5828-8e6f-13d92f466326', NULL, NULL, '0bbc8dbe-c011-564c-b724-31627885301a', 'blocked', 'synthetic_prompt', 'actionable', 'e4b0557711cfe01b7aac7d939c08a9317458ef8a81ccb99afcc641787dbf9e1f', '{"options": [{"option": 1, "label": "Yes"}, {"option": 2, "label": "No"}]}', '2100-01-01T00:00:00+00:00', NULL, '2100-01-01T00:00:00+00:00');
