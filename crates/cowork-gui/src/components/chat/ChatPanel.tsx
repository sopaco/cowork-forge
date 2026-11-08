import React, { useMemo, memo, useCallback } from 'react';
import { Spin, Tag, message } from 'antd';
import { MessageList } from './MessageList';
import { InputArea } from './InputArea';
import type { ChatMessage, InputRequest, InputOption, PMAction } from '../../stores';
import { useAgentStore, useProjectStore } from '../../stores';
import { useConfigStore } from '../../stores/configStore';
import avatarPm from '../../assets/avatars/avatar_role_pm.png';

const STATUS_BAR_STYLE: React.CSSProperties = {
  display: 'flex',
  alignItems: 'center',
  gap: 8,
  padding: '4px 12px',
  fontSize: 12,
  lineHeight: '18px',
  borderBottom: '1px solid var(--border-color, rgba(127, 127, 127, 0.2))',
};

interface ChatPanelProps {
  messages: ChatMessage[];
  pmMessages: (ChatMessage & { type: 'user' | 'pm_agent' })[];
  mode: 'pipeline' | 'pm_agent' | 'disabled';
  isProcessing: boolean;
  pmProcessing: boolean;
  currentAgent: string | null;
  iterationTitle: string;
  iterationDescription?: string;
  currentStage?: string | null;
  inputRequest?: InputRequest | null;
  userInput: string;
  messagesContainerRef: React.RefObject<HTMLDivElement>;
  pmMessagesContainerRef: React.RefObject<HTMLDivElement>;
  onUserInputChange: (value: string) => void;
  onSend: () => void;
  onSelectOption: (option: InputOption) => void;
  onSubmitFeedback: () => void;
  onCancelFeedback: () => void;
  onToggleThinking: (index: number) => void;
  onActionClick?: (action: PMAction) => void;
}

const ChatPanelInner: React.FC<ChatPanelProps> = ({
  messages = [],
  pmMessages = [],
  mode,
  isProcessing,
  pmProcessing,
  currentAgent,
  iterationTitle,
  iterationDescription,
  currentStage,
  inputRequest,
  userInput,
  messagesContainerRef,
  pmMessagesContainerRef,
  onUserInputChange,
  onSend,
  onSelectOption,
  onSubmitFeedback,
  onCancelFeedback,
  onToggleThinking,
  onActionClick,
}) => {
  const { flows, default_flow_id } = useConfigStore();
  // C01/C02 visibility: stage progress, failed event bindings and the number
  // of early messages dropped from the persisted transcript were all silent
  // before. Surface them in the chat header instead of swallowing them.
  const omittedCount = useAgentStore(s => s.omittedCount);
  const progress = useAgentStore(s => s.progress);
  const failedEvents = useAgentStore(s => s.eventHealth.failed);
  const clearEventFailures = useAgentStore(s => s.clearEventFailures);
  const executionScope = useAgentStore(s => s.executionScope);
  const clearExecutionBusy = useAgentStore(s => s.clearExecutionBusy);
  const currentIterationId = useProjectStore(s => s.currentIteration?.id);

  const stageDisplayName = useMemo(() => {
    if (!currentStage) return null;
    if (default_flow_id && flows[default_flow_id]) {
      const flow = flows[default_flow_id];
      const stage = flow.stages.find(s => s.stage_id === currentStage);
      if (stage?.alias) return stage.alias;
    }
    return currentStage.charAt(0).toUpperCase() + currentStage.slice(1);
  }, [currentStage, flows, default_flow_id]);

  const handleDumpChat = useCallback(() => {
    const currentMessages = mode === 'pm_agent' ? pmMessages : messages;
    
    if (currentMessages.length === 0) {
      message.info('No messages to copy');
      return;
    }

    const formatMessage = (msg: ChatMessage): string => {
      const timestamp = msg.timestamp ? new Date(msg.timestamp).toLocaleString() : '';
      const timePrefix = timestamp ? `[${timestamp}] ` : '';
      
      switch (msg.type) {
        case 'user':
          return `${timePrefix}User: ${msg.content || ''}`;
        case 'agent':
          return `${timePrefix}${msg.agentName || 'Agent'}: ${msg.content || ''}`;
        case 'thinking':
          return `${timePrefix}[Thinking] ${msg.agentName || 'Agent'}: ${msg.content || ''}`;
        case 'tool_call':
          return `${timePrefix}[Tool Call] ${msg.toolName || 'unknown'}: ${JSON.stringify(msg.arguments || {}, null, 2)}`;
        case 'tool_result':
          return `${timePrefix}[Tool Result] ${msg.toolName || 'unknown'}: ${msg.result || ''}`;
        case 'pm_agent':
          return `${timePrefix}PM Agent: ${msg.content || ''}`;
        case 'error':
          return `${timePrefix}[Error] ${msg.content || ''}`;
        default:
          return `${timePrefix}${JSON.stringify(msg)}`;
      }
    };

    const header = `=== Chat Export ===\nIteration: ${iterationTitle}\nMode: ${mode}\nExported at: ${new Date().toLocaleString()}\n\n`;
    const content = currentMessages.map(formatMessage).join('\n\n');
    
    navigator.clipboard.writeText(header + content)
      .then(() => message.success('Chat copied to clipboard'))
      .catch(() => message.error('Failed to copy to clipboard'));
  }, [mode, pmMessages, messages, iterationTitle]);

  if (mode === 'disabled') {
    return (
      <div style={{ padding: '16px', color: '#888', textAlign: 'center' }}>
        Select an iteration to view chat
      </div>
    );
  }

  return (
    <div style={{ height: '100%', display: 'flex', flexDirection: 'column', background: 'var(--bg-base)' }}>
      {/* Chat Header */}
      <div className="chat-header">
        {mode === 'pm_agent' ? (
          <>
            <div style={{ display: 'flex', alignItems: 'center', gap: '8px' }}>
              <img src={avatarPm} alt="PM" style={{ width: 20, height: 20, borderRadius: 2 }} />
              <h3 className="chat-header-title">Project Manager</h3>
              <Tag color="green" style={{ marginLeft: '4px', fontSize: '11px' }}>Post-Delivery</Tag>
            </div>
            <p className="chat-header-desc">{iterationTitle}</p>
          </>
        ) : (
          <>
            <h3 className="chat-header-title">{iterationTitle}</h3>
            {iterationDescription && (
              <p className="chat-header-desc">{iterationDescription}</p>
            )}
          </>
        )}
      </div>

      {/* C01/C02 状态可见性条：阶段进度、事件投递失败、历史裁剪告知。
          这三类信息此前只在日志里，用户在界面上完全无从得知。 */}
      {executionScope.busy && (
        <div style={{ ...STATUS_BAR_STYLE, background: 'var(--warning-light, rgba(250, 173, 20, 0.12))', color: 'var(--warning, #d48806)' }}>
          <span>
            迭代 {executionScope.busy.busyIterationId ?? '?'} 正在执行（{executionScope.busy.holder ?? 'pipeline'}），
            本次对 {executionScope.busy.requestedIterationId ?? '当前迭代'} 的启动未生效。状态未改变，等它结束后重新点击开始即可。
          </span>
          <button
            type="button"
            onClick={clearExecutionBusy}
            style={{ marginLeft: 'auto', border: 'none', background: 'transparent', color: 'inherit', cursor: 'pointer', fontSize: 12 }}
          >
            知道了
          </button>
        </div>
      )}
      {executionScope.activeIterationId && executionScope.activeIterationId !== currentIterationId && (
        <div style={{ ...STATUS_BAR_STYLE, color: 'var(--text-muted, #888)' }}>
          迭代 {executionScope.activeIterationId} 正在后台执行；当前面板的消息与进度不会被它改写。
        </div>
      )}
      {progress && (
        <div style={{ ...STATUS_BAR_STYLE, color: 'var(--text-muted, #888)' }}>
          <span>阶段进度 {progress.current}/{progress.total}</span>
          {(progress.stageLabel || progress.stageId) && (
            <span>· {progress.stageLabel || progress.stageId}</span>
          )}
          {progress.message && <span>· {progress.message}</span>}
        </div>
      )}
      {failedEvents.length > 0 && (
        <div style={{ ...STATUS_BAR_STYLE, background: 'var(--warning-light, rgba(250, 173, 20, 0.12))', color: 'var(--warning, #d48806)' }}>
          <span>⚠ {failedEvents.length} 个事件订阅失败：{failedEvents.join(', ')}，请刷新页面重试</span>
          <button
            type="button"
            onClick={clearEventFailures}
            style={{ marginLeft: 'auto', border: 'none', background: 'transparent', color: 'inherit', cursor: 'pointer', fontSize: 12 }}
          >
            忽略
          </button>
        </div>
      )}
      {omittedCount > 0 && (
        <div style={{ ...STATUS_BAR_STYLE, color: 'var(--text-muted, #888)' }}>
          已省略 {omittedCount} 条早期消息（聊天记录最多保留 2000 条）；完整上下文见 artifacts/ 产物与会话 transcript
        </div>
      )}

      {/* Processing Indicator (hidden when a confirmation dialog is pending,
          so the user clearly sees the Input Required block instead of the
          "Code Agent (External) Stage: Coding" spinner that caused reports of
          the pipeline appearing "stuck" after the agent had finished) */}
      {mode === 'pm_agent' ? (
        pmProcessing && (
          <div className="chat-processing-bar" style={{ background: 'var(--success-light)', color: 'var(--success)', borderBottomColor: 'var(--success)' }}>
            <Spin size="small" />
            <span>Project Manager is thinking...</span>
          </div>
        )
      ) : (
        isProcessing && currentAgent && !inputRequest && (
          <div className="chat-processing-bar">
            <Spin size="small" />
            <span>{currentAgent}</span>
            {stageDisplayName && (
              <span className="chat-processing-stage">Stage: {stageDisplayName}</span>
            )}
          </div>
        )
      )}

      {/* Messages Area */}
      <div
        ref={mode === 'pm_agent' ? pmMessagesContainerRef : messagesContainerRef}
        className="chat-messages"
        style={{ flex: 1, overflow: 'auto' }}
      >
        <MessageList
          messages={messages}
          pmMessages={pmMessages}
          mode={mode}
          isProcessing={isProcessing}
          currentAgent={currentAgent}
          onToggleThinking={onToggleThinking}
          onActionClick={onActionClick}
        />
      </div>

      {/* Input Area */}
      <InputArea
        userInput={userInput}
        onUserInputChange={onUserInputChange}
        onSend={onSend}
        onDumpChat={handleDumpChat}
        inputRequest={inputRequest}
        onSelectOption={onSelectOption}
        onSubmitFeedback={onSubmitFeedback}
        onCancelFeedback={onCancelFeedback}
        disabled={mode === 'pipeline' ? isProcessing && !inputRequest : pmProcessing}
        mode={mode}
      />
    </div>
  );
};

export const ChatPanel = memo(ChatPanelInner);
