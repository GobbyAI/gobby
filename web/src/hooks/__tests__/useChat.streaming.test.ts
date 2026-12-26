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

describe("useChat streaming and event handling", () => {
  it("routes chat_stream messages and logs only their type", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());

    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    // Send a user message first to establish a request ID
    act(() => result.current.sendMessage("Hello"));

    // Get the request_id from the sent WS message
    const sentMsg = JSON.parse(
      ws.send.mock.calls[ws.send.mock.calls.length - 1][0],
    );
    const requestId = sentMsg.request_id;

    // Simulate streaming response
    act(() => {
      ws.simulateMessage({
        type: "chat_stream",
        message_id: "msg-1",
        request_id: requestId,
        content: "Hello ",
        done: false,
        prompt: "fixture-private-prompt",
        cwd: "/fixture/private/path",
        tool_input: { text: "fixture-private-tool-input" },
        credentials: "fixture-private-credential",
        injected_context: "fixture-private-injected-context",
      });
    });

    // Should have an assistant message
    const assistantMsgs = result.current.messages.filter(
      (m) => m.role === "assistant",
    );
    expect(assistantMsgs).toHaveLength(1);
    expect(assistantMsgs[0].content).toContain("Hello");
    const debugCalls: unknown[][] = context.consoleSpy.debug.mock.calls;
    const streamLogs = debugCalls.filter(
      ([label, type]) =>
        label === "WebSocket message:" && type === "chat_stream",
    );
    expect(streamLogs.map((args) => args.length)).toEqual([2]);
  });

  it.each([
    "Blocked by the approval policy",
    "Prompt blocked by workflow",
    "Failed to start chat session. Please try again.",
  ])("ends only the matching request with the chat error %s", async (error) => {
    const info = vi.spyOn(console, "info").mockImplementation(() => {});
    const trace = vi.spyOn(console, "trace").mockImplementation(() => {});
    const consoleSpies = [...Object.values(context.consoleSpy), info, trace];
    await loadModule();
    const { result } = renderHook(() => useChat());
    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());
    act(() => result.current.sendMessage("Hello"));
    const { request_id }: { request_id: string } = JSON.parse(
      ws.send.mock.calls[ws.send.mock.calls.length - 1][0],
    );
    const message_id = "chat-error-fixture-message";
    const errorDetail = "fixture-private-provider-error";
    const frame = {
      type: "chat_error",
      message_id,
      code: "INTERNAL_ERROR",
      error,
      error_detail: errorDetail,
    };

    act(() =>
      ws.simulateMessage({
        type: "chat_stream",
        request_id,
        message_id,
        content: "Partial reply",
        done: false,
      }),
    );
    const runningMessages = result.current.messages;
    act(() => ws.simulateMessage({ ...frame, request_id: "previous-request" }));
    expect(result.current.isStreaming).toBe(true);
    expect(result.current.messages).toBe(runningMessages);

    act(() => ws.simulateMessage({ ...frame, request_id }));
    expect(result.current.isStreaming).toBe(false);
    const systemMessages = result.current.messages.filter(
      ({ role }) => role === "system",
    );
    expect(systemMessages.map(({ content }) => content)).toEqual([
      `Error: ${error}`,
    ]);
    expect(
      result.current.messages.find(({ id }) => id === message_id)?.content,
    ).toBe("Partial reply");
    expect(
      consoleSpies.some((spy) =>
        spy.mock.calls.some((args: unknown[]) =>
          JSON.stringify(args).includes(errorDetail),
        ),
      ),
    ).toBe(false);
  });

  it("continues the same reply after the chat history notice", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());
    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());
    act(() => result.current.sendMessage("Hello"));
    const { request_id }: { request_id: string } = JSON.parse(
      ws.send.mock.calls[ws.send.mock.calls.length - 1][0],
    );
    const stream = {
      type: "chat_stream",
      request_id,
      message_id: "history-notice-reply",
    };

    act(() =>
      ws.simulateMessage({ ...stream, content: "First ", done: false }),
    );
    const notice =
      "Your message could not be saved to chat history. The turn will continue.";
    act(() =>
      ws.simulateMessage({
        type: "error",
        request_id,
        code: "CHAT_HISTORY_UNAVAILABLE",
        message: notice,
      }),
    );
    expect(
      result.current.messages.find(({ role }) => role === "system")?.content,
    ).toBe(notice);
    expect(result.current.isStreaming).toBe(true);

    act(() => ws.simulateMessage({ ...stream, content: "second", done: true }));
    const assistant = result.current.messages.filter(
      ({ role }) => role === "assistant",
    );
    expect(assistant).toHaveLength(1);
    expect(assistant[0]).toMatchObject({
      id: stream.message_id,
      content: "First second",
    });
    expect(result.current.isStreaming).toBe(false);
  });

  it("shows a request validation error as a system notice", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());
    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());
    act(() => result.current.sendMessage("Hello"));
    const { request_id }: { request_id: string } = JSON.parse(
      ws.send.mock.calls[ws.send.mock.calls.length - 1][0],
    );

    act(() =>
      ws.simulateMessage({
        type: "error",
        request_id,
        code: "ERROR",
        message: "Invalid chat content or attachments",
      }),
    );
    const notices = result.current.messages.filter(
      ({ role }) => role === "system",
    );
    expect(notices.map(({ content }) => content)).toEqual([
      "Invalid chat content or attachments",
    ]);
    expect(
      result.current.messages.some(({ role }) => role === "assistant"),
    ).toBe(false);
  });

  it("ignores stream frames from a stale socket after reconnect", async () => {
    vi.useFakeTimers();
    try {
      await loadModule();
      const { result } = renderHook(() => useChat());

      const staleWs = mockWs.instances[0];
      act(() => staleWs.simulateOpen());
      act(() => staleWs.simulateClose());
      act(() => {
        vi.advanceTimersByTime(2000);
      });

      expect(mockWs.instances).toHaveLength(2);
      const currentWs = mockWs.instances[1];
      act(() => currentWs.simulateOpen());
      act(() => result.current.sendMessage("Hello"));

      const sentMsg = JSON.parse(
        currentWs.send.mock.calls[currentWs.send.mock.calls.length - 1][0],
      );
      const requestId = sentMsg.request_id;
      const chunk = {
        type: "chat_stream",
        message_id: "msg-1",
        request_id: requestId,
        content: "Hello ",
        done: false,
      };

      act(() => staleWs.simulateMessage(chunk));
      expect(
        result.current.messages.filter((m) => m.role === "assistant"),
      ).toHaveLength(0);

      act(() => currentWs.simulateMessage(chunk));
      const assistantMsgs = result.current.messages.filter(
        (m) => m.role === "assistant",
      );
      expect(assistantMsgs).toHaveLength(1);
      expect(assistantMsgs[0].content).toBe("Hello ");
    } finally {
      vi.useRealTimers();
    }
  });

  it("handles chat_stream done=true", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());

    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    act(() => result.current.sendMessage("Hello"));
    const sentMsg = JSON.parse(
      ws.send.mock.calls[ws.send.mock.calls.length - 1][0],
    );
    const requestId = sentMsg.request_id;

    act(() => {
      ws.simulateMessage({
        type: "chat_stream",
        message_id: "msg-1",
        request_id: requestId,
        content: "Response",
        done: true,
      });
    });

    expect(result.current.isStreaming).toBe(false);
  });

  it("gives chat errors a distinct id from streamed assistant content", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());

    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    act(() => result.current.sendMessage("Hello"));
    const sentMsg = JSON.parse(
      ws.send.mock.calls[ws.send.mock.calls.length - 1][0],
    );
    const requestId = sentMsg.request_id;

    act(() => {
      ws.simulateMessage({
        type: "chat_stream",
        message_id: "msg-1",
        request_id: requestId,
        content: "Partial response",
        done: false,
      });
      ws.simulateMessage({
        type: "chat_error",
        message_id: "msg-1",
        request_id: requestId,
        error: "Something went wrong",
      });
    });

    expect(result.current.isStreaming).toBe(false);
    const assistant = result.current.messages.find(
      (m) => m.role === "assistant",
    );
    const error = result.current.messages.find((m) => m.role === "system");
    expect(assistant).toMatchObject({
      id: "msg-1",
      content: "Partial response",
    });
    expect(error).toMatchObject({ content: "Error: Something went wrong" });
    expect(error?.id).toMatch(/^error-/);
    expect(error?.id).not.toBe(assistant?.id);
    expect(new Set(result.current.messages.map((m) => m.id))).toHaveLength(
      result.current.messages.length,
    );
  });

  it("handles tool_status messages", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());

    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    act(() => result.current.sendMessage("Hello"));
    const sentMsg = JSON.parse(
      ws.send.mock.calls[ws.send.mock.calls.length - 1][0],
    );
    const requestId = sentMsg.request_id;

    // First stream some text
    act(() => {
      ws.simulateMessage({
        type: "chat_stream",
        message_id: "msg-1",
        request_id: requestId,
        content: "",
        content_blocks: [
          {
            type: "resource_link",
            uri: "file:///src/app.py",
            name: "src/app.py",
          },
        ],
        done: false,
      });
    });

    // Then a tool status
    act(() => {
      ws.simulateMessage({
        type: "tool_status",
        message_id: "msg-1",
        request_id: requestId,
        tool_call_id: "tc-1",
        status: "calling",
        tool_name: "read_file",
        server_name: "gobby",
        tool_kind: "read",
        locations: [{ uri: "file:///tmp/test", line: 1 }],
        content_blocks: [{ type: "terminal", terminal_id: "term-1" }],
        raw_output: { progress: "starting" },
      });
    });

    const assistantMsgs = result.current.messages.filter(
      (m) => m.role === "assistant",
    );
    expect(assistantMsgs).toHaveLength(1);
    // The message should have tool calls
    const msg = assistantMsgs[0];
    expect(msg.toolCalls?.length).toBeGreaterThanOrEqual(1);
    expect(msg.toolCalls?.[0].tool_name).toBe("read_file");
    expect(msg.toolCalls?.[0].tool_type).toBe("read");
    expect(msg.toolCalls?.[0].arguments).toBeUndefined();
    expect(msg.toolCalls?.[0].tool_kind).toBe("read");
    expect(msg.toolCalls?.[0].locations).toEqual([
      { uri: "file:///tmp/test", line: 1 },
    ]);
    expect(msg.toolCalls?.[0].content_blocks).toEqual([
      { type: "terminal", terminal_id: "term-1" },
    ]);
    expect(msg.toolCalls?.[0].raw_output).toEqual({ progress: "starting" });
    expect(msg.contentBlocks?.[0]).toEqual({
      type: "resource_link",
      uri: "file:///src/app.py",
      name: "src/app.py",
    });

    act(() => {
      ws.simulateMessage({
        type: "tool_status",
        message_id: "msg-1",
        request_id: requestId,
        tool_call_id: "tc-1",
        status: "completed",
        tool_name: "write_file",
        server_name: "filesystem",
        arguments: { path: "/tmp/test" },
        content_blocks: [
          {
            type: "diff",
            path: "/tmp/test",
            old_text: "old",
            new_text: "new",
          },
        ],
        raw_output: { stdout: "ok" },
      });
    });

    const updated = result.current.messages.filter(
      (m) => m.role === "assistant",
    )[0];
    expect(updated.toolCalls?.[0].content_blocks).toEqual([
      { type: "terminal", terminal_id: "term-1" },
      {
        type: "diff",
        path: "/tmp/test",
        old_text: "old",
        new_text: "new",
      },
    ]);
    expect(updated.toolCalls?.[0].raw_output).toEqual({ stdout: "ok" });
    expect(updated.toolCalls?.[0].arguments).toEqual({ path: "/tmp/test" });
    expect(updated.toolCalls?.[0].tool_name).toBe("write_file");
    expect(updated.toolCalls?.[0].server_name).toBe("filesystem");
    expect(updated.toolCalls?.[0].tool_type).toBe("unknown");
    expect(
      updated.contentBlocks?.[1].type === "tool_chain"
        ? updated.contentBlocks[1].tool_calls[0].arguments
        : undefined,
    ).toEqual({ path: "/tmp/test" });

    act(() => {
      ws.simulateMessage({
        type: "tool_status",
        message_id: "msg-1",
        request_id: requestId,
        tool_call_id: "tc-1",
        status: "completed",
        result: "final",
      });
    });

    const final = result.current.messages.filter(
      (m) => m.role === "assistant",
    )[0];
    expect(final.toolCalls?.[0].arguments).toEqual({ path: "/tmp/test" });
  });

  it("stopStreaming stops streaming", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());

    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    act(() => result.current.sendMessage("Hello"));
    expect(result.current.isStreaming).toBe(true);

    act(() => result.current.stopStreaming());
    expect(result.current.isStreaming).toBe(false);
  });

  it("handles voice_transcription messages", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());

    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    act(() => {
      ws.simulateMessage({
        type: "voice_transcription",
        text: "Hello from voice",
        request_id: "voice-req-1",
      });
    });

    // Should add a user message from voice
    expect(result.current.messages).toHaveLength(1);
    expect(result.current.messages[0].role).toBe("user");
    expect(result.current.messages[0].content).toBe("Hello from voice");
    expect(result.current.isStreaming).toBe(true);
  });

  it("handles session_info messages", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());

    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    act(() => {
      ws.simulateMessage({
        type: "session_info",
        session_ref: "other-project#42",
        current_branch: "feature/test",
        agent_name: "test-agent",
      });
    });

    expect(result.current.sessionRef).toBe("other-project#42");
    expect(result.current.currentBranch).toBe("feature/test");
    expect(result.current.activeAgent).toBe("test-agent");
  });

  it("reconciles the mode radio to session_info chat_mode (#15709)", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());

    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    const modeChanged = vi.fn();
    act(() => result.current.setOnModeChanged(modeChanged));

    // A session that restored a persisted permissive mode (bypass) must flip the
    // UI radio off the optimistic Plan default — no silent read-only-Plan desync.
    act(() => {
      ws.simulateMessage({
        type: "session_info",
        session_ref: "gobby#43",
        chat_mode: "bypass",
      });
    });

    expect(modeChanged).toHaveBeenCalledWith("bypass");
  });

  it("handles mode_changed messages", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());

    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    const modeChanged = vi.fn();
    act(() => result.current.setOnModeChanged(modeChanged));

    act(() => {
      ws.simulateMessage({
        type: "mode_changed",
        mode: "bypass",
        conversation_id: result.current.conversationId,
      });
    });

    expect(modeChanged).toHaveBeenCalledWith("bypass");
  });

  it("keeps plan approval UI visible until plan_approved arrives", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());

    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    act(() => {
      ws.simulateMessage({
        type: "plan_pending_approval",
        conversation_id: result.current.conversationId,
        plan_content: "# My Plan\n\nStep 1...",
      });
    });

    act(() => {
      result.current.approvePlan();
    });

    expect(result.current.planPendingApproval).toBe(true);

    act(() => {
      ws.simulateMessage({
        type: "mode_changed",
        mode: "normal",
        reason: "plan_approved",
        conversation_id: result.current.conversationId,
      });
    });

    expect(result.current.planPendingApproval).toBe(false);
  });

  it("handles plan_pending_approval messages", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());

    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    act(() => {
      ws.simulateMessage({
        type: "plan_pending_approval",
        conversation_id: result.current.conversationId,
        plan_content: "# My Plan\n\nStep 1...",
      });
    });

    expect(result.current.planPendingApproval).toBe(true);
  });

  it("does not replay existing plan content when registering the plan callback", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());

    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    act(() => {
      ws.simulateMessage({
        type: "plan_pending_approval",
        conversation_id: result.current.conversationId,
        plan_content: "# My Plan\n\nStep 1...",
      });
    });

    const onPlanReady = vi.fn();
    act(() => result.current.setOnPlanReady(onPlanReady));

    expect(result.current.planPendingApproval).toBe(true);
    expect(onPlanReady).not.toHaveBeenCalled();
  });

  it("deduplicates repeated identical plan_pending_approval callbacks", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());

    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());
    const onPlanReady = vi.fn();
    act(() => result.current.setOnPlanReady(onPlanReady));

    act(() => {
      ws.simulateMessage({
        type: "plan_pending_approval",
        conversation_id: result.current.conversationId,
        plan_content: "# My Plan\n\nStep 1...",
      });
      ws.simulateMessage({
        type: "plan_pending_approval",
        conversation_id: result.current.conversationId,
        plan_content: "# My Plan\n\nStep 1...",
      });
      ws.simulateMessage({
        type: "plan_pending_approval",
        conversation_id: result.current.conversationId,
        plan_content: "# My Plan\n\nStep 2...",
      });
    });

    expect(result.current.planPendingApproval).toBe(true);
    expect(onPlanReady).toHaveBeenCalledTimes(2);
    expect(onPlanReady).toHaveBeenNthCalledWith(1, "# My Plan\n\nStep 1...");
    expect(onPlanReady).toHaveBeenNthCalledWith(2, "# My Plan\n\nStep 2...");
  });

  it("contextUsage tracks token usage from chat_stream", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());

    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    act(() => result.current.sendMessage("Hello"));
    const sentMsg = JSON.parse(
      ws.send.mock.calls[ws.send.mock.calls.length - 1][0],
    );
    const requestId = sentMsg.request_id;

    act(() => {
      ws.simulateMessage({
        type: "chat_stream",
        message_id: "msg-1",
        request_id: requestId,
        content: "Done",
        done: true,
        usage: {
          input_tokens: 100,
          output_tokens: 50,
          cache_read_input_tokens: 20,
          cache_creation_input_tokens: 10,
          total_input_tokens: 130,
        },
        context_window: 200000,
      });
    });

    expect(result.current.contextUsage.totalInputTokens).toBeGreaterThan(0);
    expect(result.current.contextUsage.contextWindow).toBe(200000);
  });

  it("updates context usage from session_usage_updated for the active session", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());

    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    act(() => {
      ws.simulateMessage({
        type: "session_usage_updated",
        session_id: "test-conversation-id",
        usage_input_tokens: 420,
        usage_output_tokens: 33,
        usage_cache_read_tokens: 120,
        usage_cache_creation_tokens: 10,
        context_window: 200000,
      });
    });

    expect(result.current.contextUsage).toMatchObject({
      totalInputTokens: 420,
      outputTokens: 33,
      cacheReadTokens: 120,
      cacheCreationTokens: 10,
      uncachedInputTokens: 290,
      contextWindow: 200000,
    });
    expect(result.current.contextUsageUpdatedAt).not.toBeNull();
  });

  it("preserves existing totals when session_usage_updated omits fields", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());

    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    act(() => {
      ws.simulateMessage({
        type: "session_usage_updated",
        session_id: "test-conversation-id",
        usage_input_tokens: 420,
        usage_output_tokens: 33,
        usage_cache_read_tokens: 120,
        usage_cache_creation_tokens: 10,
        context_window: 200000,
      });
    });

    act(() => {
      ws.simulateMessage({
        type: "session_usage_updated",
        session_id: "test-conversation-id",
        usage_output_tokens: 44,
      });
    });

    expect(result.current.contextUsage).toMatchObject({
      totalInputTokens: 420,
      outputTokens: 44,
      cacheReadTokens: 120,
      cacheCreationTokens: 10,
      uncachedInputTokens: 290,
      contextWindow: 200000,
    });
  });

  it("clears fields when session_usage_updated sends explicit null", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());

    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    act(() => {
      ws.simulateMessage({
        type: "session_usage_updated",
        session_id: "test-conversation-id",
        usage_input_tokens: 420,
        usage_output_tokens: 33,
        usage_cache_read_tokens: 120,
        usage_cache_creation_tokens: 10,
        context_window: 200000,
      });
    });

    act(() => {
      ws.simulateMessage({
        type: "session_usage_updated",
        session_id: "test-conversation-id",
        usage_input_tokens: null,
        usage_output_tokens: 44,
        context_window: null,
        context_usage_ratio: null,
      });
    });

    expect(result.current.contextUsage).toMatchObject({
      totalInputTokens: 0,
      outputTokens: 44,
      cacheReadTokens: 120,
      cacheCreationTokens: 10,
      uncachedInputTokens: 0,
      contextWindow: null,
      contextUsageRatio: null,
    });
  });

  it("does not replace a normalized snapshot with cumulative usage totals", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());

    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    act(() => {
      ws.simulateMessage({
        type: "session_usage_updated",
        session_id: "test-conversation-id",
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
        usage_output_tokens: 999,
      });
    });

    act(() => {
      ws.simulateMessage({
        type: "session_usage_updated",
        session_id: "test-conversation-id",
        usage_input_tokens: 6112000,
        usage_output_tokens: 1000,
        usage_cache_read_tokens: 6000000,
        usage_cache_creation_tokens: 11000,
        context_window: "258400",
      });
    });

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

  it("does not preserve token_event snapshots across usage merges", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());

    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    act(() => {
      ws.simulateMessage({
        type: "session_usage_updated",
        session_id: "test-conversation-id",
        context_window: 200000,
        context_used_tokens: 9999,
        context_usage_ratio: 0.05,
        context_usage_source: "token_event",
        context_usage_confidence: "reported",
      });
    });

    act(() => {
      ws.simulateMessage({
        type: "session_usage_updated",
        session_id: "test-conversation-id",
        usage_input_tokens: 10042,
        context_window: 200000,
      });
    });

    expect(result.current.contextUsage).toMatchObject({
      totalInputTokens: 10042,
      contextUsageSource: null,
    });
    expect(result.current.contextUsage.contextUsageRatio).toBeCloseTo(0.05021);
  });

  it("ignores cumulative token_event session totals for context occupancy", async () => {
    await loadModule();
    const { result } = renderHook(() => useChat());

    const ws = mockWs.instances[0];
    act(() => ws.simulateOpen());

    act(() => {
      ws.simulateMessage({
        type: "session_usage_updated",
        session_id: "test-conversation-id",
        context_used_tokens: 420,
        context_usage_ratio: 0.0021,
        context_usage_source: "codex_token_event",
        context_usage_confidence: "reported",
        last_prompt_input_tokens: 420,
        last_prompt_uncached_input_tokens: 290,
        last_prompt_cache_read_tokens: 120,
        last_prompt_cache_creation_tokens: 10,
        last_completion_output_tokens: 33,
        context_window: 200000,
      });
    });

    act(() => {
      ws.simulateMessage({
        type: "token_event",
        session_id: "test-conversation-id",
        event_at: "2026-04-08T12:00:00Z",
        input_tokens: "128",
        output_tokens: "11",
        cache_read_tokens: "20",
        cache_creation_tokens: "8",
        context_window: "1000",
        session_totals: {
          input_tokens: 9999,
          output_tokens: 44,
          cache_read_tokens: 777,
          cache_creation_tokens: 666,
          context_window: 2000,
        },
      });
    });

    act(() => {
      ws.simulateMessage({
        type: "session_usage_updated",
        session_id: "test-conversation-id",
        usage_input_tokens: 10042,
        usage_output_tokens: 77,
        usage_cache_read_tokens: 897,
        usage_cache_creation_tokens: 676,
        context_window: 200000,
      });
    });

    expect(result.current.contextUsage).toMatchObject({
      totalInputTokens: 420,
      outputTokens: 33,
      cacheReadTokens: 120,
      cacheCreationTokens: 10,
      uncachedInputTokens: 290,
      contextWindow: 200000,
      contextUsageSource: "codex_token_event",
      contextUsageConfidence: "reported",
    });
    expect(result.current.contextUsage.contextUsageRatio).toBeCloseTo(0.0021);
  });
});
