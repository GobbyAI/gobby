-- Two messages of the deleted conversation and one of another conversation, which the delete
-- keeps.
INSERT INTO chat_messages (id, conversation_id, role, content, seq, created_at)
VALUES
  ('c4a7e2d1-5b3f-4e8a-9c61-0c0a0c0a1201', 'corpus-chat-delete', 'user', 'corpus delete one', 1, '2026-01-01T00:00:01Z'),
  ('c4a7e2d1-5b3f-4e8a-9c61-0c0a0c0a1202', 'corpus-chat-delete', 'agent', 'corpus delete two', 2, '2026-01-01T00:00:02Z'),
  ('c4a7e2d1-5b3f-4e8a-9c61-0c0a0c0a1209', 'corpus-chat-kept', 'user', 'corpus kept line', 1, '2026-01-01T00:00:03Z');
