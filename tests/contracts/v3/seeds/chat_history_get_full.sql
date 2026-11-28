-- Three messages of the read conversation, the second with tool calls, content blocks and
-- metadata, and one message of another conversation that the read must leave out.
INSERT INTO chat_messages (id, conversation_id, role, content, tool_calls_json, content_blocks_json, metadata_json, seq, created_at)
VALUES
  ('c4a7e2d1-5b3f-4e8a-9c61-0c0a0c0a1001', 'corpus-chat-read', 'user', 'corpus question', NULL, NULL, NULL, 1, '2026-01-01T00:00:01Z'),
  ('c4a7e2d1-5b3f-4e8a-9c61-0c0a0c0a1002', 'corpus-chat-read', 'agent', 'corpus answer', '[{"name": "corpus_tool"}]', '[{"type": "text", "text": "corpus answer"}]', '{"model": "corpus-model"}', 2, '2026-01-01T00:00:02Z'),
  ('c4a7e2d1-5b3f-4e8a-9c61-0c0a0c0a1003', 'corpus-chat-read', 'user', 'corpus follow-up', NULL, NULL, NULL, 3, '2026-01-01T00:00:03Z'),
  ('c4a7e2d1-5b3f-4e8a-9c61-0c0a0c0a1009', 'corpus-chat-other', 'user', 'corpus other line', NULL, NULL, NULL, 1, '2026-01-01T00:00:04Z');
