import { create } from 'zustand';
import { message as antdMessage } from 'antd';
import API from '../api';

export interface ThinkingMessage {
  type: 'thinking';
  content: string;
  agentName: string;
  stageName?: string;
  isStreaming?: boolean;
  isExpanded: boolean;
  timestamp: string;
}

export interface ChatMessage {
  type: string;
  content: string;
  agentName?: string;
  stageName?: string;
  level?: string;
  isStreaming?: boolean;
  isExpanded?: boolean;
  timestamp: string;
  toolName?: string;
  arguments?: Record<string, unknown>;
  result?: string;
  success?: boolean;
  actions?: PMAction[];
}

export interface UserMessage {
  type: 'user';
  content: string;
  timestamp: string;
}

export interface PMAgentMessage {
  type: 'pm_agent';
  content: string;
  actions?: PMAction[];
  timestamp: string;
}

export interface PMAction {
  action_type: 'pm_goto_stage' | 'pm_create_iteration' | 'pm_start_app' | 'pm_open_folder' | 'pm_view_knowledge' | 'pm_view_artifacts' | 'pm_view_code';
  target_stage?: string;
  iteration_id?: string;
  title?: string;
  description?: string;
  label: string;
}

export interface InputRequest {
  requestId: string;
  prompt: string;
  options: InputOption[];
  isArtifactConfirmation?: boolean;
  artifactType?: string;
  isFeedbackMode?: boolean;
  feedbackPrompt?: string;
  /** Metadata carried by the structured `input_request` event (C03). */
  iterationId?: string | null;
  stageName?: string | null;
  createdAt?: string;
  expiresAt?: string;
  timeoutSeconds?: number;
  timeoutAction?: string;
  timeoutHint?: string;
  recoveryHint?: string;
  /** Workspace-relative path of the artifact produced by this stage. */
  artifactUrl?: string;
  /** pending | answered | timeout | cancelled | orphaned | dismissed */
  status?: string;
}

export interface InputOption {
  id: string;
  label: string;
  description?: string;
}

export type ChatMode = 'disabled' | 'pipeline' | 'pm_agent';

/** 排队是设计取舍：同一时刻只有一个迭代执行，界面据此分派事件。 */
export interface ExecutionScope {
  /** 正在执行的迭代 id；null 表示空闲。 */
  activeIterationId: string | null;
  /** 最近一次「本次请求需等待」的提示；null 表示无待提示。 */
  busy: {
    requestedIterationId: string | null;
    busyIterationId: string | null;
    holder: string | null;
  } | null;
}

/** Stage-level progress reported by `ProgressInfo` (C01). */
export interface ProgressState {
  current: number;
  total: number;
  message: string;
  stageId?: string | null;
  stageLabel?: string | null;
}

interface AgentState {
  messages: ChatMessage[];
  pmMessages: (UserMessage | PMAgentMessage)[];
  isProcessing: boolean;
  currentAgent: string | null;
  currentStage: string | null;
  inputRequest: InputRequest | null;
  chatMode: ChatMode;
  pmProcessing: boolean;
  pendingPMActions: PMAction[] | null;
  /** Number of early messages omitted when the transcript was persisted (C02). */
  omittedCount: number;
  /** Event names whose emit/listen binding failed (C01). */
  eventHealth: { failed: string[] };
  /** Latest stage-level progress tick (C01). */
  progress: ProgressState | null;
  /** Execution scope for queueing semantics. */
  executionScope: ExecutionScope;

  setOmittedCount: (count: number) => void;
  recordEventFailure: (name: string) => void;
  clearEventFailures: () => void;
  setProgress: (progress: ProgressState | null) => void;
  setActiveExecution: (iterationId: string | null) => void;
  setExecutionBusy: (busy: ExecutionScope['busy']) => void;
  clearExecutionBusy: () => void;

  addMessage: (message: ChatMessage) => void;
  setMessages: (messages: ChatMessage[] | ((prev: ChatMessage[]) => ChatMessage[])) => void;
  /** 流式高效 patch：直接修改末尾消息的 content，避免 O(n) 数组拷贝 */
  appendLastMessageContent: (chunk: string, opts?: { isLast?: boolean; agentName?: string; msgType?: string }) => void;
  clearMessages: () => void;

  addPMMessage: (message: UserMessage | PMAgentMessage) => void;
  setPMMessages: (messages: (UserMessage | PMAgentMessage)[] | ((prev: (UserMessage | PMAgentMessage)[]) => (UserMessage | PMAgentMessage)[])) => void;
  /** 流式高效 patch：直接修改末尾 PM 消息的 content */
  appendLastPMMessageContent: (chunk: string, opts?: { isLast?: boolean }) => void;
  clearPMMessages: () => void;

  setProcessing: (isProcessing: boolean) => void;
  setCurrentAgent: (agent: string | null) => void;
  setCurrentStage: (stage: string | null) => void;
  setInputRequest: (request: InputRequest | null) => void;
  setChatMode: (mode: ChatMode) => void;
  setPmProcessing: (processing: boolean) => void;
  setPendingPMActions: (actions: PMAction[] | null) => void;
  /** 将 pending 的 PM actions 附加到最后一条 pm_agent 消息 */
  flushPendingPMActions: () => void;

  /** Resolves to `true` only when the response was actually delivered. */
  submitInput: (response: string, responseType: string) => Promise<boolean>;
  sendPMMessage: (iterationId: string, message: string) => Promise<void>;
  loadPMWelcomeMessage: (iterationId: string) => Promise<void>;
}

export const useAgentStore = create<AgentState>((set, get) => ({
  messages: [],
  pmMessages: [],
  isProcessing: false,
  currentAgent: null,
  currentStage: null,
  inputRequest: null,
  chatMode: 'disabled',
  pmProcessing: false,
  pendingPMActions: null,
  omittedCount: 0,
  eventHealth: { failed: [] },
  progress: null,
  executionScope: { activeIterationId: null, busy: null },

  setOmittedCount: (count) => {
    set({ omittedCount: count });
  },

  recordEventFailure: (name) => {
    set((state) => {
      if (state.eventHealth.failed.includes(name)) return state;
      return { eventHealth: { failed: [...state.eventHealth.failed, name] } };
    });
  },

  clearEventFailures: () => {
    set({ eventHealth: { failed: [] } });
  },

  setProgress: (progress) => {
    set({ progress });
  },

  setActiveExecution: (iterationId) => {
    set((state) => ({ executionScope: { ...state.executionScope, activeIterationId: iterationId } }));
  },

  setExecutionBusy: (busy) => {
    set((state) => ({ executionScope: { ...state.executionScope, busy } }));
  },

  clearExecutionBusy: () => {
    set((state) => ({ executionScope: { ...state.executionScope, busy: null } }));
  },

  addMessage: (message) => {
    set((state) => ({ messages: [...state.messages, message] }));
  },

  setMessages: (messagesOrUpdater) => {
    if (typeof messagesOrUpdater === 'function') {
      set((state) => ({ messages: messagesOrUpdater(state.messages) }));
    } else {
      set({ messages: messagesOrUpdater });
    }
  },

  /**
   * 流式高效 patch：直接修改末尾消息的 content。
   * 比函数式 setState + slice+spread 更快：
   * - 复用同一数组外壳（仅替换末尾元素）
   * - 末尾消息也只新建一个对象，content 字符串拼接
   * 配合 useAppEvents 的 raf 节流使用，每帧只触发一次渲染。
   */
  appendLastMessageContent: (chunk, opts = {}) => {
    const { isLast, agentName, msgType } = opts;
    set((state) => {
      const prev = state.messages;
      if (prev.length === 0) {
        // 没有上一条，新建一条
        return {
          messages: [{
            type: msgType || 'agent',
            content: chunk,
            agentName: agentName || 'AI Agent',
            isStreaming: !isLast,
            isExpanded: false,
            timestamp: new Date().toISOString(),
          } as ChatMessage],
        };
      }
      const last = prev[prev.length - 1];
      const lastType = (last as { type?: string }).type;
      const lastAgent = (last as { agentName?: string }).agentName;
      // 末尾不是同类型同 agent 的流式消息，需要 push 新条目
      const sameKind = lastType === (msgType || 'agent') && lastAgent === (agentName || 'AI Agent') && (last as { isStreaming?: boolean }).isStreaming;
      if (!sameKind) {
        return {
          messages: [...prev, {
            type: msgType || 'agent',
            content: chunk,
            agentName: agentName || 'AI Agent',
            isStreaming: !isLast,
            isExpanded: false,
            timestamp: new Date().toISOString(),
          } as ChatMessage],
        };
      }
      // 同条流式：替换末尾元素（数组外壳仍新建以触发 React 重新渲染，但避免 O(n) slice）
      const next = prev.slice();
      next[next.length - 1] = {
        ...last,
        content: (last as { content: string }).content + chunk,
        isStreaming: !isLast,
      } as ChatMessage;
      return { messages: next };
    });
  },

  clearMessages: () => {
    set({ messages: [] });
  },

  addPMMessage: (message) => {
    set((state) => ({ pmMessages: [...state.pmMessages, message] }));
  },

  setPMMessages: (messagesOrUpdater) => {
    if (typeof messagesOrUpdater === 'function') {
      set((state) => ({ pmMessages: messagesOrUpdater(state.pmMessages) }));
    } else {
      set({ pmMessages: messagesOrUpdater });
    }
  },

  appendLastPMMessageContent: (chunk, opts = {}) => {
    const { isLast } = opts;
    set((state) => {
      const prev = state.pmMessages;
      if (prev.length === 0) {
        return {
          pmMessages: [{
            type: 'pm_agent' as const,
            content: chunk,
            isStreaming: !isLast,
            timestamp: new Date().toISOString(),
          } as PMAgentMessage & { isStreaming?: boolean }],
        };
      }
      const last = prev[prev.length - 1] as PMAgentMessage & { isStreaming?: boolean };
      if (last.type !== 'pm_agent' || !last.isStreaming) {
        return {
          pmMessages: [...prev, {
            type: 'pm_agent' as const,
            content: chunk,
            isStreaming: !isLast,
            timestamp: new Date().toISOString(),
          } as PMAgentMessage & { isStreaming?: boolean }],
        };
      }
      const next = prev.slice();
      next[next.length - 1] = {
        ...last,
        content: last.content + chunk,
        isStreaming: !isLast,
      } as PMAgentMessage & { isStreaming?: boolean };
      return { pmMessages: next };
    });
  },

  clearPMMessages: () => {
    set({ pmMessages: [] });
  },

  setProcessing: (isProcessing) => {
    set({ isProcessing });
  },

  setCurrentAgent: (agent) => {
    set({ currentAgent: agent });
  },

  setCurrentStage: (stage) => {
    set({ currentStage: stage });
  },

  setInputRequest: (request) => {
    set({ inputRequest: request });
  },

  setChatMode: (mode) => {
    set({ chatMode: mode });
  },

  setPmProcessing: (processing) => {
    set({ pmProcessing: processing });
  },

  setPendingPMActions: (actions) => {
    set({ pendingPMActions: actions });
    // pm_actions 事件可能在 is_last flush 或 sendMessage resolve 之后才到达，
    // 必须在此处立即 flush，否则按钮永远不会挂到消息上。
    if (actions && actions.length > 0) {
      get().flushPendingPMActions();
    }
  },

  flushPendingPMActions: () => {
    const { pendingPMActions, pmMessages } = get();
    if (!pendingPMActions || pendingPMActions.length === 0) return;

    const msgs = [...pmMessages];
    let attached = false;
    for (let i = msgs.length - 1; i >= 0; i--) {
      if (msgs[i].type === 'pm_agent') {
        const existing = (msgs[i] as PMAgentMessage).actions || [];
        msgs[i] = {
          ...msgs[i],
          actions: [...existing, ...pendingPMActions],
          isStreaming: false,
        } as PMAgentMessage & { isStreaming?: boolean };
        attached = true;
        break;
      }
    }
    // 流式消息尚未创建时不要丢弃 pending，等 is_last 或后续 flush 再挂
    if (attached) {
      set({ pmMessages: msgs, pendingPMActions: null });
    }
  },

  submitInput: async (response, responseType) => {
    const { inputRequest } = get();
    if (!inputRequest) return false;

    const result = await API.input.submit(inputRequest.requestId, response, responseType);
    if (result.delivered) {
      // Only a genuinely delivered response closes the confirmation gate.
      set({ inputRequest: null });
      return true;
    }
    // Stale / duplicate / timed-out request: keep the gate and the user's
    // text intact, and explain what to do instead of showing a phantom bubble.
    antdMessage.warning(result.message || 'This request is no longer active.');
    return false;
  },

  sendPMMessage: async (iterationId, message) => {
    const { pmMessages } = get();

    const userMsg: UserMessage = {
      type: 'user',
      content: message,
      timestamp: new Date().toISOString(),
    };

    // Add user message and set processing state
    set({ pmProcessing: true, pmMessages: [...pmMessages, userMsg] });

    try {
      // Call API - the response will be streamed via agent_streaming events
      const response = await API.pm.sendMessage(
        iterationId,
        message,
        [...pmMessages, userMsg]
      ) as { agent_message?: string; actions?: PMAction[] };

      // PM actions 由 `pm_actions` Tauri 事件统一附加，不要在这里用 response.actions 直接附加：
      // sendMessage 的 await 可能在流式事件全部到达前 resolve，导致 actions 被错误挂到较早的消息上。
      // 统一收尾：把末尾 PM 消息的 isStreaming 关掉
      set((state) => {
        const msgs = [...state.pmMessages];
        for (let i = msgs.length - 1; i >= 0; i--) {
          if (msgs[i].type === 'pm_agent') {
            const last = msgs[i] as PMAgentMessage & { isStreaming?: boolean };
            if (last.isStreaming) {
              msgs[i] = { ...last, isStreaming: false } as PMAgentMessage;
            }
            break;
          }
        }
        return { pmMessages: msgs, pmProcessing: false };
      });
      // API 收尾后再尝试 flush 一次 pending actions（防御 pm_actions 在 is_last 之后到达）
      get().flushPendingPMActions();
    } catch (error) {
      set({ pmProcessing: false });
      throw error;
    }
  },

  loadPMWelcomeMessage: async (iterationId: string) => {
    try {
      const response = await API.pm.getWelcome(iterationId);

      if (response) {
        const agentMsg: PMAgentMessage = {
          type: 'pm_agent',
          content: response.agent_message,
          actions: response.actions,
          timestamp: new Date().toISOString(),
        };

        set({ pmMessages: [agentMsg] });
      }
    } catch (error) {
      // 静默失败，不打扰用户
    }
  },
}));
