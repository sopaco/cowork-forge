import React, { memo, useCallback, useState, useRef, useEffect } from 'react';
import { Button, Space, Input, Modal } from 'antd';
import { CopyOutlined, ExpandOutlined, CompressOutlined } from '@ant-design/icons';
import type { InputRequest, InputOption } from '../../stores';

const { TextArea } = Input;

// antd v6 不再从根导出 TextAreaRef，用 ComponentRef 推导
type TextAreaRef = React.ComponentRef<typeof TextArea>;

interface InputAreaProps {
  userInput: string;
  onUserInputChange: (value: string) => void;
  onSend: () => void;
  onDumpChat: () => void;
  inputRequest?: InputRequest | null;
  onSelectOption: (option: InputOption) => void;
  onSubmitFeedback: () => void;
  onCancelFeedback: () => void;
  disabled?: boolean;
  mode: 'pipeline' | 'pm_agent';
}

/** Remaining time as mm:ss; `--:--` when no usable expiry is available. */
function formatRemaining(expiresAt?: string): string {
  if (!expiresAt) return '--:--';
  const target = new Date(expiresAt).getTime();
  if (Number.isNaN(target)) return '--:--';
  const seconds = Math.max(0, Math.floor((target - Date.now()) / 1000));
  const mm = Math.floor(seconds / 60);
  const ss = seconds % 60;
  return `${String(mm).padStart(2, '0')}:${String(ss).padStart(2, '0')}`;
}

const InputAreaInner: React.FC<InputAreaProps> = ({
  userInput,
  onUserInputChange,
  onSend,
  onDumpChat,
  inputRequest,
  onSelectOption,
  onSubmitFeedback,
  onCancelFeedback,
  disabled,
  mode,
}) => {
  const [expanded, setExpanded] = useState(false);
  const [remaining, setRemaining] = useState<string>('--:--');
  const textAreaRef = useRef<TextAreaRef>(null);
  const modalTextAreaRef = useRef<TextAreaRef>(null);
  const isComposingRef = useRef(false);
  const compositionEndTimeRef = useRef(0);

  // In pipeline mode the text box stays editable even while the iteration is
  // processing: the user can draft a reply to a confirmation gate that has not
  // opened yet, and must never lose what they typed (Q3).
  const inputDisabled = mode === 'pm_agent' ? Boolean(disabled) : false;
  // A timed-out / orphaned gate has no oneshot sender left. Its original
  // options (notably the one labelled "Continue") would submit into a dead
  // channel and re-emit the same recovery hint forever.
  const gateIsStale = Boolean(inputRequest?.status && inputRequest.status !== 'pending');
  const canSend = Boolean(userInput.trim()) && !disabled && Boolean(inputRequest) && !gateIsStale;
  const isPipeline = mode === 'pipeline';

  useEffect(() => {
    if (!isPipeline || !inputRequest?.expiresAt) {
      setRemaining('--:--');
      return;
    }
    const tick = () => setRemaining(formatRemaining(inputRequest.expiresAt));
    tick();
    const timer = setInterval(tick, 1000);
    return () => clearInterval(timer);
  }, [isPipeline, inputRequest?.expiresAt]);

  const handleInputChange = useCallback((e: React.ChangeEvent<HTMLTextAreaElement>) => {
    onUserInputChange(e.target.value);
  }, [onUserInputChange]);

  const handleCompositionStart = useCallback(() => {
    isComposingRef.current = true;
  }, []);

  const handleCompositionEnd = useCallback(() => {
    compositionEndTimeRef.current = Date.now();
    setTimeout(() => {
      isComposingRef.current = false;
    }, 0);
  }, []);

  const handleKeyDown = useCallback((e: React.KeyboardEvent<HTMLTextAreaElement>) => {
    if (e.nativeEvent.isComposing) return;
    if (Date.now() - compositionEndTimeRef.current < 50) return;
    if (isComposingRef.current) return;

    if (e.shiftKey && e.key === 'Enter') {
      e.preventDefault();
      setExpanded(true);
      return;
    }
    if (!e.shiftKey && e.key === 'Enter') {
      e.preventDefault();
      if (canSend) {
        if (isPipeline && inputRequest?.isFeedbackMode) {
          onSubmitFeedback();
        } else {
          onSend();
        }
      }
    }
  }, [canSend, isPipeline, inputRequest?.isFeedbackMode, onSend, onSubmitFeedback]);

  const handleExpandClick = useCallback(() => {
    setExpanded(true);
  }, []);

  const handleCollapse = useCallback(() => {
    setExpanded(false);
    setTimeout(() => {
      textAreaRef.current?.focus();
    }, 100);
  }, []);

  const handleModalSend = useCallback(() => {
    if (!canSend) return;
    if (isPipeline && inputRequest?.isFeedbackMode) {
      onSubmitFeedback();
    } else {
      onSend();
    }
    setExpanded(false);
  }, [canSend, isPipeline, inputRequest?.isFeedbackMode, onSend, onSubmitFeedback]);

  useEffect(() => {
    if (expanded) {
      setTimeout(() => {
        modalTextAreaRef.current?.focus();
        const len = userInput.length;
        modalTextAreaRef.current?.resizableTextArea?.textArea.setSelectionRange(len, len);
      }, 100);
    }
  }, [expanded, userInput]);

  const handleModalKeyDown = useCallback((e: React.KeyboardEvent<HTMLTextAreaElement>) => {
    if (e.nativeEvent.isComposing) return;
    if (Date.now() - compositionEndTimeRef.current < 50) return;
    if (isComposingRef.current) return;

    if (e.shiftKey && e.key === 'Enter') return;
    if ((e.ctrlKey || e.metaKey) && e.key === 'Enter') {
      e.preventDefault();
      if (canSend) {
        handleModalSend();
      }
    }
    if (e.key === 'Escape') {
      e.preventDefault();
      setExpanded(false);
    }
  }, [canSend, handleModalSend]);

  const renderInputWithExpand = (placeholder: string) => (
    <div style={{ display: 'flex', gap: '8px', alignItems: 'flex-end' }}>
      <TextArea
        ref={textAreaRef}
        value={userInput}
        onChange={handleInputChange}
        onKeyDown={handleKeyDown}
        onCompositionStart={handleCompositionStart}
        onCompositionEnd={handleCompositionEnd}
        placeholder={placeholder}
        disabled={inputDisabled}
        autoSize={{ minRows: 1, maxRows: 4 }}
        style={{ resize: 'none' }}
      />
      <Button
        icon={<ExpandOutlined />}
        onClick={handleExpandClick}
        title="Expand (Shift + Enter)"
        size="small"
        style={{ flexShrink: 0 }}
      />
    </div>
  );

  if (!isPipeline) {
    return (
      <>
        <div className="chat-input-wrapper">
          <div style={{ display: 'flex', gap: '8px', alignItems: 'flex-end' }}>
            <div style={{ flex: 1 }}>
              {renderInputWithExpand('Ask about the project or request changes...')}
            </div>
            <Button onClick={onSend} type="primary" disabled={!userInput.trim() || disabled} size="small">
              Send
            </Button>
            <Button onClick={onDumpChat} icon={<CopyOutlined />} size="small" title="Copy chat">
              Dump
            </Button>
          </div>
        </div>

        <Modal
          open={expanded}
          onCancel={handleCollapse}
          title={<span><CompressOutlined style={{ marginRight: 8 }} />Expanded Input</span>}
          width={700}
          footer={[
            <Button key="dump" onClick={onDumpChat} icon={<CopyOutlined />}>Dump</Button>,
            <Button key="cancel" onClick={handleCollapse}>Cancel</Button>,
            <Button key="send" type="primary" onClick={handleModalSend} disabled={!userInput.trim() || disabled}>
              Send (Ctrl+Enter)
            </Button>,
          ]}
          styles={{ body: { padding: '16px' } }}
        >
          <TextArea
            ref={modalTextAreaRef}
            value={userInput}
            onChange={handleInputChange}
            onKeyDown={handleModalKeyDown}
            onCompositionStart={handleCompositionStart}
            onCompositionEnd={handleCompositionEnd}
            placeholder="Type your message, Ctrl+Enter to send, Escape to close..."
            disabled={inputDisabled}
            autoSize={{ minRows: 8, maxRows: 20 }}
            style={{ resize: 'none' }}
          />
          <div style={{ marginTop: 8, color: 'var(--text-tertiary)', fontSize: '12px' }}>
            Shift+Enter for newline, Ctrl+Enter to send, Escape to close
          </div>
        </Modal>
      </>
    );
  }

  const placeholder = inputRequest
    ? '输入对确认门的回复…'
    : '当前没有待确认请求，文本不会发送；可查看产物 / 点击 Continue 恢复 / Stop 结束本轮';

  return (
    <>
      {inputRequest && (
        <div className="chat-input-request">
          <div className="chat-input-request-title">
            {inputRequest.isArtifactConfirmation ? `Confirm ${inputRequest.artifactType}` : 'Input Required'}
            {inputRequest.stageName && (
              <span style={{ marginLeft: 8, fontSize: 12, fontWeight: 400, opacity: 0.75 }}>
                阶段：{inputRequest.stageName}
              </span>
            )}
          </div>
          <div className="chat-input-request-prompt">
            {inputRequest.isFeedbackMode ? inputRequest.feedbackPrompt : inputRequest.prompt}
          </div>

          <div style={{ display: 'flex', flexWrap: 'wrap', gap: 12, fontSize: 12, color: 'var(--text-tertiary)', marginBottom: 8 }}>
            {inputRequest.artifactUrl && (
              <span>
                产物：<code title={inputRequest.artifactUrl}>{inputRequest.artifactUrl}</code>（工作区相对路径）
              </span>
            )}
            <span>剩余时间：{remaining}</span>
            {inputRequest.timeoutAction && <span>超时行为：{inputRequest.timeoutAction}</span>}
          </div>
          {(inputRequest.timeoutHint || inputRequest.recoveryHint) && (
            <div style={{ fontSize: 12, color: 'var(--text-tertiary)', marginBottom: 8 }}>
              {inputRequest.timeoutHint}
              {inputRequest.recoveryHint && <span> {inputRequest.recoveryHint}</span>}
            </div>
          )}
          {gateIsStale && (
            <div style={{ fontSize: 12, color: '#d46b08', marginBottom: 8 }}>
              确认门已结束（{inputRequest?.status}）：原来的 Continue / Provide Feedback 已无法提交。
              请点击「恢复本轮」（等同 Iterations 页 / 顶部的 Continue），或用 Retry 重跑当前阶段。
            </div>
          )}
          {inputRequest.options && !inputRequest.isFeedbackMode && (
            <Space orientation="vertical" style={{ width: '100%' }}>
              {gateIsStale ? (
                <>
                  <Button
                    type="primary"
                    onClick={() => onSelectOption({ id: 'recover_round', label: '恢复本轮' })}
                    block
                    size="small"
                  >
                    恢复本轮（Continue）
                  </Button>
                  {inputRequest.isArtifactConfirmation && (
                    <Button
                      onClick={() => onSelectOption({ id: 'view_artifact', label: 'View Artifact' })}
                      block
                      size="small"
                    >
                      View Artifact
                    </Button>
                  )}
                </>
              ) : (
                inputRequest.options.map((option) => (
                  <Button key={option.id} onClick={() => onSelectOption(option)} block size="small">
                    {option.label}
                  </Button>
                ))
              )}
            </Space>
          )}
        </div>
      )}

      <div className="chat-input-wrapper">
        <div style={{ display: 'flex', gap: '8px', alignItems: 'flex-end' }}>
          <div style={{ flex: 1 }}>
            {renderInputWithExpand(placeholder)}
          </div>
          <Button
            onClick={inputRequest?.isFeedbackMode ? onSubmitFeedback : onSend}
            type="primary"
            disabled={!canSend}
            size="small"
          >
            {inputRequest?.isFeedbackMode ? 'Send Feedback' : 'Send'}
          </Button>
          <Button onClick={onDumpChat} icon={<CopyOutlined />} size="small" title="Copy chat">
            Dump
          </Button>
          {inputRequest && inputRequest.isFeedbackMode && (
            <Button onClick={onCancelFeedback} size="small">Cancel</Button>
          )}
        </div>
        <div style={{ marginTop: 6, fontSize: 12, color: 'var(--text-tertiary)' }}>
          {gateIsStale
            ? '确认门已结束：输入不会发送（文本已保留）。请点击上方「恢复本轮」，或在 Iterations 页点 Continue / Retry。'
            : inputRequest
              ? '选择上方选项，或直接输入回复后点击 Send。View Artifact 后仍可继续提供反馈。'
              : '当前没有待确认请求：Send 已禁用，文本会原样保留。替代动作：查看产物 / 顶部 Continue 恢复本轮 / Stop 结束本轮。'}
        </div>
      </div>

      <Modal
        open={expanded}
        onCancel={handleCollapse}
        title={<span><CompressOutlined style={{ marginRight: 8 }} />Expanded Input</span>}
        width={700}
        footer={[
          <Button key="dump" onClick={onDumpChat} icon={<CopyOutlined />}>Dump</Button>,
          <Button key="cancel" onClick={handleCollapse}>Cancel</Button>,
          <Button key="send" type="primary" onClick={handleModalSend} disabled={!canSend}>
            {inputRequest?.isFeedbackMode ? 'Send Feedback (Ctrl+Enter)' : 'Send (Ctrl+Enter)'}
          </Button>,
        ]}
        styles={{ body: { padding: '16px' } }}
      >
        <TextArea
          ref={modalTextAreaRef}
          value={userInput}
          onChange={handleInputChange}
          onKeyDown={handleModalKeyDown}
          onCompositionStart={handleCompositionStart}
          onCompositionEnd={handleCompositionEnd}
          placeholder={placeholder}
          disabled={inputDisabled}
          autoSize={{ minRows: 8, maxRows: 20 }}
          style={{ resize: 'none' }}
        />
        <div style={{ marginTop: 8, color: 'var(--text-tertiary)', fontSize: '12px' }}>
          {inputRequest
            ? 'Shift+Enter for newline, Ctrl+Enter to send, Escape to close'
            : '当前没有待确认请求，发送已禁用；文本会保留。可查看产物 / Continue / Stop。'}
        </div>
      </Modal>
    </>
  );
};

export const InputArea = memo(InputAreaInner);
