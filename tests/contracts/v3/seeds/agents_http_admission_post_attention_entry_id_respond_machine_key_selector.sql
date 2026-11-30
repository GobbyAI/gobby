-- One open actionable episode offering options 1 and 2.
INSERT INTO attention_states (entry_id, run_id, session_id, attention_id, state, reason, kind, fingerprint, payload, since, seen_at, updated_at)
VALUES ('session:2abc83a2-869b-57eb-9561-4e15985cf480', NULL, NULL, 'adfbd491-0647-5c27-aa3b-11d8a929ddab', 'blocked', 'synthetic_prompt', 'actionable', 'f01ecd8f6f66ad3027b13f49843b72eff76a1eadcbb55863ff4a49d45d4461cc', '{"options": [{"option": 1, "label": "Yes"}, {"option": 2, "label": "No"}]}', '2100-01-01T00:00:00+00:00', NULL, '2100-01-01T00:00:00+00:00');
