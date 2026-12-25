import type { Dispatch, MutableRefObject, SetStateAction } from "react";
import type { SocketBackoff } from "../socketBackoff";
import type {
  AcpAvailableCommand,
  ApprovalOption,
  ChatMessage,
  ChatMode,
  ContextUsage,
  QueuedFile,
  SessionInteractionMode,
  SessionObservationMeta,
} from "../../types/chat";
import type { ContinuationRollbackSnapshot } from "./sessionRecords";
import type { PreAttachContextUsageSnapshot } from "./contextUsageState";
import type { PendingProxyMessage } from "./pendingProxyMessages";
import type {
  ChatError,
  ChatStreamChunk,
  ChatThinkingMessage,
  ModelSwitchedMessage,
  ToolStatusMessage,
} from "./transportEventTypes";

export type Setter<T> = Dispatch<SetStateAction<T>>;

export interface QueuedTransportMessage {
  messageId: string;
  content: string;
  model?: string | null;
  files?: QueuedFile[];
  projectId?: string | null;
  injectContext?: string;
  reasoningEffort?: string | null;
  ttsEnabled?: boolean;
}

export type SendMessage = (
  content: string,
  model?: string | null,
  files?: QueuedFile[],
  projectId?: string | null,
  injectContext?: string,
  reasoningEffort?: string | null,
  ttsEnabled?: boolean,
  optimisticMessageId?: string,
) => boolean;

export interface SessionRefs {
  activeRequestIdRef: MutableRefObject<string | null>;
  attachedSessionIdRef: MutableRefObject<string | null>;
  attachedSessionMetaRef: MutableRefObject<SessionObservationMeta | null>;
  conversationIdRef: MutableRefObject<string>;
  continuingSessionIdRef: MutableRefObject<string | null>;
  continuationRollbackRef: MutableRefObject<ContinuationRollbackSnapshot | null>;
  currentModeRef: MutableRefObject<ChatMode>;
  dbSessionIdRef: MutableRefObject<string | null>;
  lastSeqRef: MutableRefObject<number>;
  lastServerModeTimestampRef: MutableRefObject<number>;
  messagesRef: MutableRefObject<ChatMessage[]>;
  observedSessionIdRef: MutableRefObject<string | null>;
  observedSessionMetaRef: MutableRefObject<SessionObservationMeta | null>;
  planContentRef: MutableRefObject<string | null>;
  planToolCallIdRef: MutableRefObject<string | null>;
  preAttachContextUsageRef: MutableRefObject<PreAttachContextUsageSnapshot | null>;
  sessionInteractionModeRef: MutableRefObject<SessionInteractionMode>;
  sessionRefRef: MutableRefObject<string | null>;
  viewingSessionIdRef: MutableRefObject<string | null>;
  viewingSessionMetaRef: MutableRefObject<SessionObservationMeta | null>;
}

export interface HandlerCallbacks {
  applyMainSessionMeta: (session: Record<string, unknown> | null) => void;
  clearContinuationRollback: () => void;
  clearContinuingSession: () => void;
  handleBinaryMessageRef: MutableRefObject<(data: ArrayBuffer) => void>;
  handleChatErrorRef: MutableRefObject<(error: ChatError) => void>;
  handleChatStreamRef: MutableRefObject<(chunk: ChatStreamChunk) => void>;
  handleChatThinkingRef: MutableRefObject<(msg: ChatThinkingMessage) => void>;
  handleModelSwitchedRef: MutableRefObject<(msg: ModelSwitchedMessage) => void>;
  handleToolStatusRef: MutableRefObject<(status: ToolStatusMessage) => void>;
  handleVoiceMessageRef: MutableRefObject<
    (data: Record<string, unknown>) => void
  >;
  markSessionUsageFresh: (sessionId: string, rawTimestamp?: string) => void;
  onChatClearedRef: MutableRefObject<((conversationId: string) => void) | null>;
  onChatDeletedRef: MutableRefObject<((conversationId: string) => void) | null>;
  onModeChangedRef: MutableRefObject<((mode: ChatMode) => void) | null>;
  onPlanReadyRef: MutableRefObject<((content: string | null) => void) | null>;
  reportTransportError: (message: string) => void;
  resolveAgentName: (agentRunId: string) => Promise<string | null>;
  restoreContinuationState: (snapshot: ContinuationRollbackSnapshot) => void;
  sendMessageRef: MutableRefObject<SendMessage | null>;
}

export interface StateSetters {
  setActiveAgent: Setter<string>;
  setAcpAvailableCommands: Setter<AcpAvailableCommand[]>;
  setAttachedSessionId: Setter<string | null>;
  setAttachedSessionMeta: Setter<SessionObservationMeta | null>;
  setCheckoutRequired: Setter<boolean>;
  setContextUsage: Setter<ContextUsage>;
  setConversationId: Setter<string>;
  setCurrentBranch: Setter<string | null>;
  setDbSessionId: Setter<string | null>;
  setIsConnected: Setter<boolean>;
  setIsReconnecting: Setter<boolean>;
  setIsStreaming: Setter<boolean>;
  setIsThinking: Setter<boolean>;
  setMainSessionMeta: Setter<SessionObservationMeta | null>;
  setMessages: Setter<ChatMessage[]>;
  setObservedSessionId: Setter<string | null>;
  setPlanApprovalOptions: Setter<ApprovalOption[]>;
  setPlanApproved: Setter<boolean>;
  setPlanPendingApproval: Setter<boolean>;
  setProxyDeliveryNotice: Setter<string | null>;
  setSelectedProvider: Setter<string | null>;
  setSessionInteractionMode: Setter<SessionInteractionMode>;
  setSessionRef: Setter<string | null>;
  setViewingSessionId: Setter<string | null>;
  setViewingSessionMeta: Setter<SessionObservationMeta | null>;
  setWorktreePath: Setter<string | null>;
}

export interface StreamExpiry {
  requestId: string | null;
  // An elapsed deadline stays pending while the socket is provisionally open.
  timer: number | null;
}

export interface ConnectionRefs {
  backoff: SocketBackoff;
  streamExpiryRef: MutableRefObject<StreamExpiry | null>;
  wsRef: MutableRefObject<WebSocket | null>;
}

export interface PendingRefs {
  pendingMessagesRef: MutableRefObject<QueuedTransportMessage[]>;
  pendingPlanFeedbackRef: MutableRefObject<string | null>;
  pendingProxyMessagesRef: MutableRefObject<Map<string, PendingProxyMessage>>;
  pendingProxySessionQueuesRef: MutableRefObject<Map<string, string[]>>;
  pendingAttachSessionIdRef: MutableRefObject<string | null>;
  pendingSessionInteractionModeRef: MutableRefObject<"observe" | "proxy">;
}

export interface UseChatTransportParams
  extends
    SessionRefs,
    HandlerCallbacks,
    StateSetters,
    ConnectionRefs,
    PendingRefs {}

export type TransportConnectRef = MutableRefObject<(() => void) | null>;
