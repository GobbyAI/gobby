-- One open actionable episode with no session or run, so no pane resolves
-- and the answer is refused before the episode is claimed.
INSERT INTO attention_states (entry_id, run_id, session_id, attention_id, state, reason, kind, fingerprint, payload, since, seen_at, updated_at)
VALUES ('session:2e516ad7-3d69-5378-b65d-7ad13c85ac88', NULL, NULL, '794ac688-5679-5835-8ab7-cbd5478e2df9', 'blocked', 'synthetic_prompt', 'actionable', '997d3972f86b010c9b9884b49e6984aaa0881e563f69d5dabd4c17066dbf546c', '{"options": [{"option": 1, "label": "Yes"}, {"option": 2, "label": "No"}]}', '2100-01-01T00:00:00+00:00', NULL, '2100-01-01T00:00:00+00:00');
