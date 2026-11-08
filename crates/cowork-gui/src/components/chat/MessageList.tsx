import React, { memo, useMemo, useRef, useState, useEffect, useLayoutEffect, useCallback } from 'react';
import { VariableSizeList as List } from 'react-window';
import { Spin } from 'antd';
import { RobotOutlined } from '@ant-design/icons';
import { MarkdownMessage } from '../common';
import type { ChatMessage, ThinkingMessage, PMAction } from '../../stores';

import avatarPm from '../../assets/avatars/avatar_role_pm.png';
import avatarDesigner from '../../assets/avatars/avatar_role_designer.png';
import avatarRd from '../../assets/avatars/avatar_role_rd.png';
import avatarQa from '../../assets/avatars/avatar_role_qa.png';
import avatarController from '../../assets/avatars/avatar_role_controller.png';

// Map agent name / stage name to avatar image
const getAgentAvatar = (agentName?: string, stageName?: string): string => {
  const stage = (stageName || '').toLowerCase();
  if (stage === 'idea' || stage === 'prd') return avatarPm;
  if (stage === 'design') return avatarDesigner;
  if (stage === 'plan' || stage === 'coding') return avatarRd;
  if (stage === 'check' || stage === 'delivery') return avatarQa;

  const name = (agentName || '').toLowerCase();
  if (name.includes('idea') || name.includes('prd') || name.includes('product manager') || name.includes('pm agent')) return avatarPm;
  if (name.includes('design') || name.includes('architect')) return avatarDesigner;
  if (name.includes('plan') || name.includes('project manager') || name.includes('engineer') || name.includes('coding') || name.includes('developer')) return avatarRd;
  if (name.includes('check') || name.includes('qa') || name.includes('delivery') || name.includes('reviewer')) return avatarQa;

  return avatarController;
};

interface ToolCallMessage extends ChatMessage {
  toolName: string;
  arguments: Record<string, unknown>;
  agentName: string;
}

interface ToolResultMessage extends ChatMessage {
  toolName: string;
  result: string;
  success: boolean;
  agentName: string;
}

interface PMAgentMessage extends ChatMessage {
  actions?: PMAction[];
}

interface MessageListProps {
  messages: ChatMessage[];
  pmMessages?: (ChatMessage & { type: 'user' | 'pm_agent' })[];
  mode: 'pipeline' | 'pm_agent';
  isProcessing: boolean;
  currentAgent: string | null;
  onToggleThinking: (index: number) => void;
  onActionClick?: (action: PMAction) => void;
}

// 工具结果此前只显示工具名与成功/失败，用户无法判断工具到底返回了什么。
// 做单行化 + 240 字符截断，摘要展示与首帧行高估算共用同一算法，避免
// 估算值与 ResizeObserver 实测值偏差过大导致列表跳动。
const summarizeToolResult = (result: string, max = 240): string => {
  const flat = (result || '').replace(/\s+/g, ' ').trim();
  return flat.length > max ? `${flat.slice(0, max)}…` : flat;
};

// 估算每条消息行高 —— 仅在真实高度尚未测得时作为占位值。
// 注意：Markdown 渲染后的真实高度无法靠字数推算（代码块、表格、列表换行都会影响），
// 所以这个估算只用于首帧；真实高度由 ResizeObserver 实测后回写给 itemSize（见 RowSlot）。
const estimateItemSize = (msg: ChatMessage | undefined, containerWidth: number): number => {
  if (!msg) return 60;
  switch (msg.type) {
    case 'user': {
      const content = (msg as { content: string }).content || '';
      // 用户气泡 max-width 75% + padding 10/16，行 padding 12/24
      // 每行 ~50 字符（14px font, ~7-8px/char, 可用宽度 ~container * 0.75 - 32）
      const charsPerLine = Math.max(Math.floor((containerWidth * 0.75 - 32) / 8), 20);
      const lines = Math.ceil(content.length / charsPerLine) + (content.includes('\n') ? content.split('\n').length - 1 : 0);
      // 行 padding 24 + 气泡 padding 20 + 内容行高 24
      return Math.max(68, lines * 24 + 44);
    }
    case 'tool_call': {
      const args = (msg as { arguments?: Record<string, unknown> }).arguments;
      const argText = args && Object.keys(args).length > 0 ? JSON.stringify(args, null, 2) : '';
      const argLines = argText ? argText.split('\n').length : 0;
      // 行 padding 20 + 工具条 20 + 参数块（margin 6 + padding 16 + 行高 18）
      const argsHeight = argLines > 0 ? Math.min(96, 16 + argLines * 18) : 0;
      return 46 + argsHeight;
    }
    case 'tool_result': {
      const result = (msg as { result?: string }).result || '';
      const summary = summarizeToolResult(result);
      const lines = summary ? Math.ceil(summary.length / 80) : 0;
      // 行 padding 16 + 条目行高 18 + 摘要区（padding 16 + 行高 18，最多 96px）
      return 34 + (lines > 0 ? Math.min(96, 16 + lines * 18) : 0);
    }
    case 'thinking':
      return (msg as ThinkingMessage).isExpanded ? 248 : 48;
    case 'error':
      return 52;
    case 'pm_agent': {
      const content = (msg as { content: string }).content || '';
      const charsPerLine = Math.max(Math.floor((containerWidth - 80) / 8), 30);
      const explicitLines = content.split('\n').length;
      const wrappedLines = Math.ceil(content.length / charsPerLine);
      const lines = Math.max(explicitLines, wrappedLines);
      // 留出 actions 按钮区域 (~50px)
      const actions = (msg as { actions?: unknown[] }).actions;
      const actionsHeight = actions && actions.length > 0 ? 50 : 0;
      return Math.max(94, lines * 24 + 54 + actionsHeight);
    }
    case 'agent':
    default: {
      const content = (msg as { content: string }).content || '';
      const charsPerLine = Math.max(Math.floor((containerWidth - 80) / 8), 30);
      const explicitLines = content.split('\n').length;
      const wrappedLines = Math.ceil(content.length / charsPerLine);
      const lines = Math.max(explicitLines, wrappedLines);
      // 行 padding 24 + 头像行 24 + 标题间距 6 + 内容行高 24
      return Math.max(78, lines * 24 + 54);
    }
  }
};

// 消息的稳定身份：同一位置上的消息被替换后 key 会变，之前实测的高度自动失效
const rowKeyOf = (msg: ChatMessage | undefined, index: number): string =>
  msg ? `${msg.type}:${(msg as { timestamp?: string }).timestamp ?? ''}:${index}` : `empty:${index}`;

// 内容签名：内容变了就要重新实测高度
// 注意不能只看长度 —— 等长替换（例如换行位置变化）同样会改变渲染高度，
// 所以这里用「长度 + 末尾片段」做指纹，兼顾准确与计算开销。
const contentSignature = (msg: ChatMessage): string => {
  switch (msg.type) {
    case 'agent':
    case 'pm_agent':
    case 'user': {
      const c = (msg as { content: string }).content ?? '';
      return `${c.length}:${c.slice(-24)}`;
    }
    case 'tool_call': {
      const args = (msg as ToolCallMessage).arguments || {};
      const text = JSON.stringify(args);
      return `${text.length}:${text.slice(-24)}`;
    }
    case 'tool_result': {
      const r = (msg as { result?: string }).result ?? '';
      return `${r.length}:${r.slice(-24)}`;
    }
    case 'thinking': {
      const c = (msg as { content: string }).content ?? '';
      return `${(msg as ThinkingMessage).isExpanded ? 1 : 0}:${c.length}:${c.slice(-16)}`;
    }
    default:
      return '';
  }
};

// 工具调用 / 工具结果是上一条 agent 消息的子产物，视觉上不单独起一行分隔
const isSubordinate = (type: string): boolean =>
  type === 'tool_call' || type === 'tool_result';

// ---- 行高实测 ----
// react-window 的行槽位高度只能来自 itemSize()，而虚拟列表无法预知 Markdown 渲染后的真实高度。
// 用 ResizeObserver 量出每一行渲染后的实际高度并回写给 itemSize，
// 让槽位高度与内容严格一致 —— 否则估算偏大会留下大片空白，估算偏小会让内容互相重叠。
interface RowSlotProps {
  index: number;
  style: React.CSSProperties;
  rowKey: string;
  separated: boolean;
  subordinate: boolean;
  contentKey: string;
  onMeasure: (index: number, rowKey: string, height: number) => void;
  children: React.ReactNode;
}

const RowSlot: React.FC<RowSlotProps> = ({
  index, style, rowKey, separated, subordinate, contentKey, onMeasure, children,
}) => {
  const innerRef = useRef<HTMLDivElement>(null);

  useLayoutEffect(() => {
    const el = innerRef.current;
    if (!el) return;

    const report = () => {
      const h = el.getBoundingClientRect().height;
      if (h > 0) onMeasure(index, rowKey, h);
    };

    // 先同步测一次（内容变化时立即拿到真实高度，避免一帧错位）
    report();

    // 再持续观察（图片加载完 / 代码高亮渲染完 / 容器宽度变化等）
    const ro = new ResizeObserver(report);
    ro.observe(el);
    return () => ro.disconnect();
  }, [index, rowKey, contentKey, onMeasure]);

  const cls = [
    'chat-msg-inner',
    separated ? 'chat-msg-inner--sep' : '',
    subordinate ? 'chat-msg-inner--sub' : '',
  ].filter(Boolean).join(' ');

  return (
    <div style={style} className="chat-msg-slot">
      <div ref={innerRef} className={cls}>
        {children}
      </div>
    </div>
  );
};

// ---- Thinking Message ----
const ThinkingMessageItem = memo<{ message: ThinkingMessage; onToggle: () => void }>(
  ({ message, onToggle }) => {
    const avatarSrc = getAgentAvatar(message.agentName, (message as { stageName?: string }).stageName);
    return (
      <div className={`chat-msg-row chat-msg-thinking ${message.isExpanded ? 'chat-thinking-expanded' : ''}`}>
        <div className="chat-thinking-toggle" onClick={onToggle}>
          <img className="chat-agent-avatar" src={avatarSrc} alt={message.agentName || 'Agent'} />
          <span className="chat-thinking-label">{message.agentName} thinking...</span>
          <span className="chat-thinking-chevron">▶</span>
        </div>
        {message.isExpanded && (
          <div className="chat-thinking-body">{message.content}</div>
        )}
      </div>
    );
  }
);

// ---- Tool Call Message ----
const ToolCallMessageItem = memo<{ message: ToolCallMessage }>(({ message }) => (
  <div className="chat-msg-row chat-msg-tool-call">
    <div className="chat-tool-bar">
      <span className="chat-tool-icon">⚡</span>
      <span className="chat-tool-name">{message.toolName}</span>
    </div>
    {message.arguments && Object.keys(message.arguments).length > 0 && (
      <div className="chat-tool-args">
        {JSON.stringify(message.arguments, null, 2)}
      </div>
    )}
  </div>
));

// ---- Tool Result Message ----
const ToolResultMessageItem = memo<{ message: ToolResultMessage }>(({ message }) => {
  const summary = summarizeToolResult(message.result);
  return (
    <div className={`chat-msg-row chat-msg-tool-result ${message.success ? 'chat-tool-success' : 'chat-tool-fail'}`}>
      <div className="chat-tool-result-bar">
        <span className="chat-tool-result-icon">{message.success ? '✓' : '✗'}</span>
        <span className="chat-tool-result-name">{message.toolName}</span>
      </div>
      {summary && (
        <div
          className="chat-tool-result-summary"
          title={message.result || ''}
          style={{
            margin: '4px 0 0 22px',
            padding: '4px 8px',
            fontSize: '12px',
            lineHeight: '18px',
            color: 'var(--text-muted, #888)',
            background: 'var(--bg-subtle, rgba(127, 127, 127, 0.08))',
            borderRadius: 4,
            whiteSpace: 'pre-wrap',
            wordBreak: 'break-word',
          }}
        >
          {summary}
        </div>
      )}
    </div>
  );
});

// ---- Agent Message ----
const AgentMessageItem = memo<{ message: ChatMessage }>(({ message }) => {
  const agentName = (message as { agentName?: string }).agentName || 'AI Agent';
  const stageName = (message as { stageName?: string }).stageName;
  const content = (message as { content: string }).content;
  const avatarSrc = getAgentAvatar(agentName, stageName);
  const isStreaming = (message as { isStreaming?: boolean }).isStreaming;

  return (
    <div className="chat-msg-row chat-msg-agent">
      <div className="chat-msg-header">
        <img className="chat-agent-avatar" src={avatarSrc} alt={agentName} />
        <span className="chat-agent-name">{agentName}</span>
        {stageName && <span className="chat-agent-stage">{stageName}</span>}
      </div>
      <div className="chat-msg-content">
        <MarkdownMessage content={content} streaming={isStreaming} />
      </div>
    </div>
  );
});

// ---- User Message ----
const UserMessageItem = memo<{ content: string }>(({ content }) => (
  <div className="chat-msg-row chat-msg-user">
    <div className="chat-msg-content">
      <div className="chat-user-bubble">{content}</div>
    </div>
  </div>
));

// ---- PM Agent Message ----
const PMAgentMessageItem = memo<{ message: PMAgentMessage; onActionClick?: (action: PMAction) => void }>(
  ({ message, onActionClick }) => {
    const isStreaming = (message as { isStreaming?: boolean }).isStreaming;
    return (
      <div className="chat-msg-row chat-msg-pm-agent">
        <div className="chat-pm-header">
          <img className="chat-agent-avatar" src={avatarPm} alt="Project Manager" />
          <span className="chat-pm-name">Project Manager</span>
        </div>
        <div className="chat-msg-content">
          <MarkdownMessage content={message.content} streaming={isStreaming} />
        </div>
        {!isStreaming && message.actions && message.actions.length > 0 && (
          <div className="chat-pm-actions">
            {message.actions.map((action, idx) => (
              <span
                key={idx}
                className="chat-pm-action"
                onClick={() => onActionClick?.(action)}
              >
                {action.label || action.description || action.action_type}
              </span>
            ))}
          </div>
        )}
      </div>
    );
  }
);

// ---- Error Message ----
const ErrorMessageItem = memo<{ content: string }>(({ content }) => (
  <div className="chat-msg-row chat-msg-error">
    <div className="chat-error-content">{content}</div>
  </div>
));

// ---- PM Welcome State ----
const PMWelcome: React.FC = () => (
  <div className="chat-pm-welcome">
    <div className="chat-pm-welcome-icon">👋</div>
    <h3>Project Manager Chat</h3>
    <p>Ask me anything about this project, request changes, or discuss next steps.</p>
    <ul>
      <li>Fix bugs by returning to earlier stages</li>
      <li>Add new features through new iterations</li>
      <li>Answer questions about the project</li>
    </ul>
  </div>
);

// ---- Empty State ----
const EmptyState: React.FC<{ isProcessing: boolean }> = ({ isProcessing }) => (
  <div className="chat-empty-state">
    {isProcessing ? (
      <>
        <Spin size="large" />
        <h3>Waiting for agent response...</h3>
      </>
    ) : (
      <>
        <RobotOutlined style={{ fontSize: '40px', color: 'var(--text-muted)' }} />
        <h3>No messages yet</h3>
        <p>Start the iteration to begin collaborating with AI agents.</p>
      </>
    )}
  </div>
);

// ---- Virtualized List Row ----
interface RowData {
  messages: ChatMessage[];
  onToggleThinking: (index: number) => void;
  onActionClick?: (action: PMAction) => void;
  onMeasure: (index: number, rowKey: string, height: number) => void;
}

const PipelineRow: React.FC<{ index: number; style: React.CSSProperties; data: RowData }> = ({ index, style, data }) => {
  const msg = data.messages[index];
  const separated = index > 0 && !isSubordinate(msg.type);
  const subordinate = isSubordinate(msg.type);
  const rowKey = rowKeyOf(msg, index);
  const sig = contentSignature(msg);

  switch (msg.type) {
    case 'user':
      return (
        <RowSlot index={index} style={style} rowKey={rowKey} separated={separated} subordinate={subordinate} contentKey={sig} onMeasure={data.onMeasure}>
          <UserMessageItem content={(msg as { content: string }).content} />
        </RowSlot>
      );
    case 'thinking':
      return (
        <RowSlot index={index} style={style} rowKey={rowKey} separated={separated} subordinate={subordinate} contentKey={sig} onMeasure={data.onMeasure}>
          <ThinkingMessageItem
            message={msg as ThinkingMessage}
            onToggle={() => data.onToggleThinking(index)}
          />
        </RowSlot>
      );
    case 'tool_call':
      return (
        <RowSlot index={index} style={style} rowKey={rowKey} separated={separated} subordinate={subordinate} contentKey={sig} onMeasure={data.onMeasure}>
          <ToolCallMessageItem message={msg as ToolCallMessage} />
        </RowSlot>
      );
    case 'tool_result':
      return (
        <RowSlot index={index} style={style} rowKey={rowKey} separated={separated} subordinate={subordinate} contentKey={sig} onMeasure={data.onMeasure}>
          <ToolResultMessageItem message={msg as ToolResultMessage} />
        </RowSlot>
      );
    case 'error':
      return (
        <RowSlot index={index} style={style} rowKey={rowKey} separated={separated} subordinate={subordinate} contentKey={sig} onMeasure={data.onMeasure}>
          <ErrorMessageItem content={(msg as { content: string }).content} />
        </RowSlot>
      );
    default:
      return (
        <RowSlot index={index} style={style} rowKey={rowKey} separated={separated} subordinate={subordinate} contentKey={sig} onMeasure={data.onMeasure}>
          <AgentMessageItem message={msg} />
        </RowSlot>
      );
  }
};

const PMRow: React.FC<{ index: number; style: React.CSSProperties; data: RowData }> = ({ index, style, data }) => {
  const msg = data.messages[index];
  const separated = index > 0 && !isSubordinate(msg.type);
  const subordinate = isSubordinate(msg.type);
  const rowKey = rowKeyOf(msg, index);
  const sig = contentSignature(msg);

  if (msg.type === 'user') {
    return (
      <RowSlot index={index} style={style} rowKey={rowKey} separated={separated} subordinate={subordinate} contentKey={sig} onMeasure={data.onMeasure}>
        <UserMessageItem content={(msg as { content: string }).content} />
      </RowSlot>
    );
  }
  if (msg.type === 'pm_agent') {
    return (
      <RowSlot index={index} style={style} rowKey={rowKey} separated={separated} subordinate={subordinate} contentKey={sig} onMeasure={data.onMeasure}>
        <PMAgentMessageItem
          message={msg as PMAgentMessage}
          onActionClick={data.onActionClick}
        />
      </RowSlot>
    );
  }
  return (
    <RowSlot index={index} style={style} rowKey={rowKey} separated={separated} subordinate={subordinate} contentKey={sig} onMeasure={data.onMeasure}>
      <ErrorMessageItem content={(msg as { content: string }).content} />
    </RowSlot>
  );
};

// ---- Main Message List ----
const MessageListInner: React.FC<MessageListProps> = ({
  messages = [],
  pmMessages = [],
  mode,
  isProcessing,
  currentAgent,
  onToggleThinking,
  onActionClick,
}) => {
  const safeMessages = Array.isArray(messages) ? messages : [];
  const safePmMessages = Array.isArray(pmMessages) ? pmMessages : [];

  // 测量容器宽高，用于 react-window 尺寸与高度估算
  const containerRef = useRef<HTMLDivElement>(null);
  const [containerWidth, setContainerWidth] = useState(800);
  const [containerHeight, setContainerHeight] = useState(600);
  useEffect(() => {
    const el = containerRef.current;
    if (!el) return;
    const observer = new ResizeObserver(entries => {
      for (const entry of entries) {
        setContainerWidth(entry.contentRect.width);
        setContainerHeight(entry.contentRect.height);
      }
    });
    observer.observe(el);
    return () => observer.disconnect();
  }, []);

  // react-window 的滚动容器
  const listRef = useRef<List>(null);
  const outerRef = useRef<HTMLDivElement | null>(null);
  const lastCountRef = useRef(0);

  // ---- 实测行高 ----
  // measuredRef: rowKey -> 已实测高度（未测得的行退回估算值）
  const measuredRef = useRef(new Map<string, number>());
  // pendingRef: 本次待写回的高度变化 index -> { prev, next }
  const pendingRef = useRef(new Map<number, { prev: number; next: number }>());
  // 当前视口的首行（用于判断高度变化是否发生在视口之上）
  const visibleStartRef = useRef(0);
  // 用户是否停在列表底部（决定新内容要不要自动跟随）
  const atBottomRef = useRef(true);

  const activeMessages = mode === 'pm_agent' ? safePmMessages : safeMessages;

  // 用 ref 持有最新值，保证下面几个回调的引用稳定
  const activeMessagesRef = useRef(activeMessages);
  activeMessagesRef.current = activeMessages;
  const containerWidthRef = useRef(containerWidth);
  containerWidthRef.current = containerWidth;

  const itemSize = useCallback((index: number) => {
    const msg = activeMessagesRef.current[index];
    const key = rowKeyOf(msg, index);
    const measured = measuredRef.current.get(key);
    if (measured !== undefined) return measured;
    return estimateItemSize(msg, containerWidthRef.current);
  }, []);

  // 行高变化 → 记录差值，等本帧布局结束后统一写回列表
  const handleMeasure = useCallback((index: number, rowKey: string, height: number) => {
    const map = measuredRef.current;
    const prevMeasured = map.get(rowKey);
    if (prevMeasured !== undefined && Math.abs(prevMeasured - height) < 0.5) return;

    // 之前实际占用的高度：测过就用实测值，没测过就用估算值
    // 若本帧内已记录过该行，必须沿用最初那个 prev ——
    // 否则第二次测量的 delta 会被算成「相对上一次测量」而非「相对实际占用高度」，
    // 视口上方的行变矮时就会少补偿一段距离，滚动位置出现跳动。
    const pending = pendingRef.current;
    const existing = pending.get(index);
    const prevApplied =
      existing?.prev ??
      prevMeasured ??
      estimateItemSize(activeMessagesRef.current[index], containerWidthRef.current);

    map.set(rowKey, height);
    pending.set(index, { prev: prevApplied, next: height });
  }, []);

  // 把实测高度写回 react-window（resetAfterIndex 会让它重算行偏移）
  useLayoutEffect(() => {
    const pending = pendingRef.current;
    if (pending.size === 0) return;
    pendingRef.current = new Map();

    const list = listRef.current;
    if (!list) return;

    const visibleStart = visibleStartRef.current;
    let minIndex = Infinity;
    let deltaAbove = 0;
    pending.forEach((change, index) => {
      if (index < minIndex) minIndex = index;
      // 视口之上的行变高/变矮时需要补偿滚动距离，否则内容会跳动
      if (index < visibleStart) deltaAbove += change.next - change.prev;
    });
    if (!Number.isFinite(minIndex)) return;

    // 从最小的变化行开始重算偏移（其后的行位置都会随之改变）
    list.resetAfterIndex(minIndex);

    // 高度变化会改变总高度，需要在重排后修正滚动位置
    const followTail = atBottomRef.current;
    requestAnimationFrame(() => {
      const l = listRef.current;
      const outer = outerRef.current;
      if (!l || !outer) return;
      const lastIndex = activeMessagesRef.current.length - 1;
      if (followTail && lastIndex >= 0) {
        l.scrollToItem(lastIndex, 'end');
      } else if (deltaAbove !== 0) {
        l.scrollTo(Math.max(0, outer.scrollTop + deltaAbove));
      }
    });
  });

  const handleItemsRendered = useCallback(({ visibleStartIndex }: { visibleStartIndex: number }) => {
    visibleStartRef.current = visibleStartIndex;
  }, []);

  const handleScroll = useCallback(() => {
    const outer = outerRef.current;
    if (!outer) return;
    atBottomRef.current = outer.scrollHeight - outer.scrollTop - outer.clientHeight <= 24;
  }, []);

  const rowData: RowData = useMemo(() => ({
    messages: activeMessages as ChatMessage[],
    onToggleThinking,
    onActionClick,
    onMeasure: handleMeasure,
  }), [activeMessages, onToggleThinking, onActionClick, handleMeasure]);

  // 新消息到达 → 跟随到底部
  useEffect(() => {
    if (activeMessages.length === 0) return;
    if (activeMessages.length === lastCountRef.current) return;
    lastCountRef.current = activeMessages.length;
    atBottomRef.current = true;
    const list = listRef.current;
    if (!list) return;
    requestAnimationFrame(() => {
      listRef.current?.scrollToItem(activeMessages.length - 1, 'end');
    });
  }, [activeMessages.length]);

  // 空状态
  if (mode === 'pm_agent' && safePmMessages.length === 0) {
    return <PMWelcome />;
  }
  if (mode !== 'pm_agent' && safeMessages.length === 0) {
    return <EmptyState isProcessing={isProcessing} />;
  }

  const RowComponent = mode === 'pm_agent' ? PMRow : PipelineRow;

  return (
    <div ref={containerRef} style={{ height: '100%', width: '100%' }}>
      <List
        ref={listRef}
        outerRef={outerRef}
        height={containerHeight}
        itemCount={activeMessages.length}
        itemSize={itemSize}
        estimatedItemSize={120}
        width="100%"
        itemData={rowData}
        overscanCount={4}
        style={{ overflowAnchor: 'none' }}
        onItemsRendered={handleItemsRendered}
        onScroll={handleScroll}
      >
        {RowComponent}
      </List>
    </div>
  );
};

export const MessageList = memo(MessageListInner);
