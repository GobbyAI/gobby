import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import { renderHook, act } from "@testing-library/react";
import {
  cleanupUseChatTestContext,
  createUseChatTestContext,
  loadUseChatModule,
  type UseChatTestContext,
} from "./useChat.setup";

let context: UseChatTestContext;
let mockWs: UseChatTestContext["mockWs"];
let useChat: Awaited<ReturnType<typeof loadUseChatModule>>;

beforeEach(() => {
  context = createUseChatTestContext();
  mockWs = context.mockWs;
});

afterEach(() => {
  cleanupUseChatTestContext(context);
});

async function loadModule() {
  useChat = await loadUseChatModule();
}

describe("useChat proxy session messaging", () => {
  it("shows a queued proxy notice when CLI delivery falls back to hook piggyback", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());
    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    act(() => {
      result.current.observeSession?.("sess-proxy", "proxy");
    });

    act(() => {
      ws.simulateMessage({
        type: "attach_to_session_result",
        session_id: "sess-proxy",
        external_id: "proxy-ext",
        source: "claude",
        status: "active",
        model: "sonnet",
        ref: "#2312",
        session_type: "terminal",
        messages: [],
        total_count: 0,
      });
    });

    act(() => {
      result.current.sendMessage("/plan");
    });

    const sentMsg = JSON.parse(
      ws.send.mock.calls[ws.send.mock.calls.length - 1][0],
    );
    expect(sentMsg.type).toBe("send_to_cli_session");
    expect(sentMsg.content).toBe("/plan");

    act(() => {
      ws.simulateMessage({
        type: "send_to_cli_session_result",
        session_id: "sess-proxy",
        delivered: false,
        delivery_method: "hook_piggyback",
      });
    });

    expect(result.current.proxyDeliveryNotice).toBe(
      "Message queued until the session yields.",
    );
  });

  it("keeps optimistic proxy mapping when the ack has no message id", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());
    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    act(() => {
      result.current.observeSession?.("sess-proxy", "proxy");
    });

    act(() => {
      ws.simulateMessage({
        type: "attach_to_session_result",
        session_id: "sess-proxy",
        external_id: "proxy-ext",
        source: "claude",
        status: "active",
        model: "sonnet",
        ref: "#2312",
        session_type: "terminal",
        messages: [],
        total_count: 0,
      });
    });

    act(() => {
      result.current.sendMessage("queued message");
    });

    const sentMsg = JSON.parse(
      ws.send.mock.calls[ws.send.mock.calls.length - 1][0],
    );

    act(() => {
      ws.simulateMessage({
        type: "send_to_cli_session_result",
        session_id: "sess-proxy",
        delivered: false,
        delivery_method: "hook_piggyback",
        client_message_id: sentMsg.client_message_id,
      });
    });

    expect(result.current.messages).toHaveLength(1);
    expect(result.current.messages[0].id).toBe(
      `user-${sentMsg.client_message_id}`,
    );

    act(() => {
      ws.simulateMessage({
        type: "session_message",
        session_id: "sess-proxy",
        message: {
          id: "db-msg-later",
          role: "user",
          content: "queued message",
          timestamp: "2026-04-17T20:01:00Z",
        },
      });
    });

    expect(result.current.messages).toHaveLength(1);
    expect(result.current.messages[0].id).toBe("db-msg-later");
  });

  it("keeps a queued delivery notice when an unrelated send result arrives", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());
    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    act(() => result.current.observeSession?.("sess-proxy", "proxy"));
    act(() => {
      ws.simulateMessage({
        type: "attach_to_session_result",
        session_id: "sess-proxy",
        external_id: "proxy-ext",
        source: "claude",
        status: "active",
        session_type: "terminal",
        messages: [],
      });
      result.current.sendMessage("queued message");
    });
    const sentMsg = JSON.parse(
      ws.send.mock.calls[ws.send.mock.calls.length - 1][0],
    );

    act(() => {
      ws.simulateMessage({
        type: "send_to_cli_session_result",
        client_message_id: sentMsg.client_message_id,
        delivered: false,
      });
      ws.simulateMessage({
        type: "send_to_cli_session_result",
        client_message_id: "unrelated-message",
        delivered: true,
      });
    });

    expect(result.current.proxyDeliveryNotice).toBe(
      "Message queued until the session yields.",
    );
  });

  it("restores attached terminal chat mode from attach metadata", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());
    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    const modeChanged = vi.fn();
    act(() => result.current.setOnModeChanged(modeChanged));

    act(() => {
      result.current.observeSession?.("sess-proxy", "proxy");
    });

    act(() => {
      ws.simulateMessage({
        type: "attach_to_session_result",
        session_id: "sess-proxy",
        external_id: "proxy-ext",
        source: "codex",
        status: "active",
        model: "gpt-5.4",
        reasoning_effort: "high",
        chat_mode: "accept_edits",
        ref: "#2312",
        session_type: "terminal",
        messages: [],
        total_count: 0,
      });
    });

    expect(result.current.sessionInteractionMode).toBe("proxy");
    expect(result.current.attachedSessionMeta?.reasoningEffort).toBe("high");
    expect(modeChanged).toHaveBeenCalledWith("normal");
  });

  it("reconciles optimistic proxy messages when the session broadcast arrives before the ack", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());
    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    act(() => {
      result.current.observeSession?.("sess-proxy", "proxy");
    });

    act(() => {
      ws.simulateMessage({
        type: "attach_to_session_result",
        session_id: "sess-proxy",
        external_id: "proxy-ext",
        source: "claude",
        status: "active",
        model: "sonnet",
        ref: "#2312",
        session_type: "terminal",
        messages: [],
        total_count: 0,
      });
    });

    act(() => {
      result.current.sendMessage("hello world");
    });

    const sentMsg = JSON.parse(
      ws.send.mock.calls[ws.send.mock.calls.length - 1][0],
    );
    expect(sentMsg.type).toBe("send_to_cli_session");
    expect(sentMsg.client_message_id).toEqual(expect.any(String));
    expect(result.current.messages).toHaveLength(1);
    expect(result.current.messages[0].id).toBe(
      `user-${sentMsg.client_message_id}`,
    );

    act(() => {
      ws.simulateMessage({
        type: "session_message",
        session_id: "sess-proxy",
        message: {
          id: "db-msg-1",
          role: "user",
          content: "hello world",
          timestamp: "2026-04-17T20:00:00Z",
        },
      });
    });

    expect(result.current.messages).toHaveLength(1);
    expect(result.current.messages[0].id).toBe("db-msg-1");
    expect(result.current.messages[0].content).toBe("hello world");

    act(() => {
      ws.simulateMessage({
        type: "send_to_cli_session_result",
        session_id: "sess-proxy",
        delivered: true,
        delivery_method: "hook_piggyback",
        message_id: "db-msg-1",
        client_message_id: sentMsg.client_message_id,
      });
    });

    expect(result.current.messages).toHaveLength(1);
    expect(result.current.messages[0].id).toBe("db-msg-1");
  });

  it("reconciles duplicate proxy messages by FIFO session order instead of matching on content", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());
    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    act(() => {
      result.current.observeSession?.("sess-proxy", "proxy");
    });

    act(() => {
      ws.simulateMessage({
        type: "attach_to_session_result",
        session_id: "sess-proxy",
        external_id: "proxy-ext",
        source: "claude",
        status: "active",
        model: "sonnet",
        ref: "#2312",
        session_type: "terminal",
        messages: [],
        total_count: 0,
      });
    });

    act(() => {
      result.current.sendMessage("repeat me");
      result.current.sendMessage("repeat me");
    });

    expect(result.current.messages).toHaveLength(2);
    const firstPendingId = result.current.messages[0].id;
    const secondPendingId = result.current.messages[1].id;

    act(() => {
      ws.simulateMessage({
        type: "session_message",
        session_id: "sess-proxy",
        message: {
          id: "db-msg-1",
          role: "user",
          content: "repeat me",
          timestamp: "2026-04-17T20:00:00Z",
        },
      });
    });

    expect(result.current.messages[0].id).toBe("db-msg-1");
    expect(result.current.messages[1].id).toBe(secondPendingId);
    expect(result.current.messages[1].id).not.toBe(firstPendingId);
  });

  it("keeps paused terminal sessions view-only instead of enabling proxy send mode", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());
    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    act(() => {
      result.current.observeSession?.("sess-paused", "proxy");
    });

    act(() => {
      ws.simulateMessage({
        type: "attach_to_session_result",
        session_id: "sess-paused",
        external_id: "paused-ext",
        source: "codex",
        status: "paused",
        model: "gpt-5.4",
        ref: "#2313",
        session_type: "terminal",
        messages: [],
        total_count: 0,
      });
    });

    expect(result.current.sessionInteractionMode).toBe("none");
    expect(result.current.proxyDeliveryNotice).toBe(
      "This terminal session is paused. Use Resume Session to continue it in web chat.",
    );
  });

  it("shows a resume-only notice for non-attachable handoff terminals", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());
    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    act(() => {
      result.current.observeSession?.("sess-handoff", "proxy");
    });

    act(() => {
      ws.simulateMessage({
        type: "attach_to_session_result",
        session_id: "sess-handoff",
        external_id: "handoff-ext",
        source: "codex",
        status: "awaiting_handoff",
        can_proxy_attach: false,
        model: "gpt-5.4",
        ref: "#2314",
        session_type: "terminal",
        messages: [],
        total_count: 0,
      });
    });

    expect(result.current.sessionInteractionMode).toBe("none");
    expect(result.current.proxyDeliveryNotice).toBe(
      "This terminal session can only be resumed in web chat right now.",
    );
  });

  it("hydrates context usage from attach_to_session_result without changing the main chat id", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());
    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    act(() => {
      result.current.observeSession?.("sess-proxy", "proxy");
    });

    act(() => {
      ws.simulateMessage({
        type: "attach_to_session_result",
        session_id: "sess-proxy",
        external_id: "proxy-ext",
        source: "codex",
        status: "active",
        model: "gpt-5.4",
        ref: "#300",
        session_type: "terminal",
        context_window: "258400",
        context_used_tokens: "53535",
        context_usage_ratio: "0.2072",
        context_usage_source: "codex_token_event",
        context_usage_confidence: "reported",
        last_prompt_input_tokens: "53535",
        last_prompt_uncached_input_tokens: "1234",
        last_prompt_cache_read_tokens: "50000",
        last_prompt_cache_creation_tokens: "2301",
        last_completion_output_tokens: "456",
        usage_input_tokens: 6111865,
        usage_output_tokens: 30,
        usage_cache_read_tokens: 90,
        usage_cache_creation_tokens: 20,
        messages: [],
        total_count: 0,
      });
    });

    expect(result.current.dbSessionId).toBe("test-conversation-id");
    expect(result.current.viewingSessionId).toBe("sess-proxy");
    expect(result.current.attachedSessionId).toBe("sess-proxy");
    expect(result.current.contextUsage).toMatchObject({
      totalInputTokens: 53535,
      outputTokens: 456,
      cacheReadTokens: 50000,
      cacheCreationTokens: 2301,
      uncachedInputTokens: 1234,
      contextWindow: 258400,
      contextUsageSource: "codex_token_event",
      contextUsageConfidence: "reported",
    });
    expect(result.current.contextUsage.contextUsageRatio).toBeCloseTo(0.2072);
  });

  it("sends queued attachment payloads to attached terminal sessions", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());
    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    act(() => {
      result.current.observeSession?.("sess-proxy", "proxy");
    });

    act(() => {
      ws.simulateMessage({
        type: "attach_to_session_result",
        session_id: "sess-proxy",
        external_id: "proxy-ext",
        source: "codex",
        status: "active",
        model: "gpt-5.4",
        ref: "#300",
        session_type: "terminal",
        messages: [],
        total_count: 0,
      });
    });

    const file = new File(["hello"], "note.txt", { type: "text/plain" });
    act(() => {
      result.current.sendMessage("inspect this", undefined, [
        {
          id: "file-1",
          file,
          previewUrl: null,
          status: "uploaded",
          progress: 1,
          attachment: {
            id: "att-1",
            project_id: "proj-1",
            filename: "note.txt",
            mime_type: "text/plain",
            size_bytes: 5,
            content_url: "/api/hub/chat/attachments/att-1/content",
          },
          error: null,
          uploadAbort: null,
        },
      ]);
    });

    const sentMsg = JSON.parse(
      ws.send.mock.calls[ws.send.mock.calls.length - 1][0],
    );
    expect(sentMsg).toMatchObject({
      type: "send_to_cli_session",
      session_id: "sess-proxy",
      content: "inspect this",
      attachments: [
        {
          id: "att-1",
        },
      ],
    });

    act(() => {
      ws.simulateMessage({
        type: "send_to_cli_session_result",
        session_id: "sess-proxy",
        client_message_id: sentMsg.client_message_id,
        delivered: false,
        delivery_method: "hook_piggyback",
      });
    });

    expect(result.current.messages[0].contentBlocks).toContainEqual({
      type: "attachment",
      attachment: {
        id: "att-1",
        project_id: "proj-1",
        filename: "note.txt",
        mime_type: "text/plain",
        size_bytes: 5,
        content_url: "/api/hub/chat/attachments/att-1/content",
      },
    });
  });

  it("routes agent changes to the attached terminal session", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());
    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    act(() => {
      result.current.observeSession?.("sess-proxy", "proxy");
    });

    act(() => {
      ws.simulateMessage({
        type: "attach_to_session_result",
        session_id: "sess-proxy",
        external_id: "proxy-ext",
        source: "codex",
        status: "active",
        model: "gpt-5.4",
        ref: "#300",
        session_type: "terminal",
        messages: [],
        total_count: 0,
      });
    });

    act(() => {
      result.current.sendAgentChange("persona-agent");
    });

    const sentMsg = JSON.parse(
      ws.send.mock.calls[ws.send.mock.calls.length - 1][0],
    );
    expect(sentMsg).toEqual({
      type: "set_agent",
      agent_name: "persona-agent",
      target_session_id: "sess-proxy",
    });
  });

  it("routes plan approval to the attached terminal session via target_session_id", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());
    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    act(() => {
      result.current.observeSession?.("sess-proxy", "proxy");
    });

    act(() => {
      ws.simulateMessage({
        type: "attach_to_session_result",
        session_id: "sess-proxy",
        external_id: "proxy-ext",
        source: "codex",
        status: "active",
        model: "gpt-5.4",
        ref: "#300",
        session_type: "terminal",
        messages: [],
        total_count: 0,
      });
    });

    act(() => {
      result.current.approvePlan({
        id: "approve_yolo",
        label: "Approve (YOLO)",
      });
    });

    const sentMsg = JSON.parse(
      ws.send.mock.calls[ws.send.mock.calls.length - 1][0],
    );
    expect(sentMsg).toEqual({
      type: "plan_approval_response",
      target_session_id: "sess-proxy",
      decision: "approve",
      option_id: "approve_yolo",
    });
    expect(sentMsg.conversation_id).toBeUndefined();
  });

  it("routes plan change requests to the attached terminal session", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());
    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    act(() => {
      result.current.observeSession?.("sess-proxy", "proxy");
    });

    act(() => {
      ws.simulateMessage({
        type: "attach_to_session_result",
        session_id: "sess-proxy",
        external_id: "proxy-ext",
        source: "codex",
        status: "active",
        model: "gpt-5.4",
        ref: "#300",
        session_type: "terminal",
        messages: [],
        total_count: 0,
      });
    });

    act(() => {
      result.current.requestPlanChanges("tighten step 2");
    });

    const sentMsg = JSON.parse(
      ws.send.mock.calls[ws.send.mock.calls.length - 1][0],
    );
    expect(sentMsg).toEqual({
      type: "plan_approval_response",
      target_session_id: "sess-proxy",
      decision: "request_changes",
      feedback: "tighten step 2",
    });
    expect(sentMsg.conversation_id).toBeUndefined();
  });

  it("keeps attached voice transcriptions out of main chat streaming state", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());
    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    act(() => {
      result.current.observeSession?.("sess-proxy", "proxy");
    });

    act(() => {
      ws.simulateMessage({
        type: "attach_to_session_result",
        session_id: "sess-proxy",
        external_id: "proxy-ext",
        source: "codex",
        status: "active",
        model: "gpt-5.4",
        ref: "#300",
        session_type: "terminal",
        messages: [],
        total_count: 0,
      });
    });

    act(() => {
      ws.simulateMessage({
        type: "voice_transcription",
        conversation_id: "sess-proxy",
        request_id: "voice-1",
        text: "run tests",
      });
    });

    const lastMessage =
      result.current.messages[result.current.messages.length - 1];
    expect(lastMessage).toMatchObject({
      id: "user-voice-voice-1",
      role: "user",
      content: "run tests",
    });
    expect(result.current.isStreaming).toBe(false);
    expect(result.current.isThinking).toBe(false);
  });
});
