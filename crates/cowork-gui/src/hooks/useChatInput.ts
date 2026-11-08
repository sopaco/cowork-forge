import { useCallback } from 'react';
import { App as AntApp } from 'antd';
import { useAgentStore, useUIStore, useProjectStore } from '../stores';
import { useShallow } from 'zustand/react/shallow';
import type { ChatMessage, ThinkingMessage, InputOption } from '../stores';
import API from '../api';

/**
 * Hook for handling chat input and user interactions
 * Extracts chat input logic from App.tsx
 */
export function useChatInput() {
	const { message } = AntApp.useApp();

	// Project store: selector + useShallow
	const updateCurrentIterationStatus = useProjectStore(s => s.updateCurrentIterationStatus);

	// Agent store: 多字段 selector + useShallow
	const agentState = useAgentStore(
		useShallow(s => ({
			inputRequest: s.inputRequest,
			addMessage: s.addMessage,
			setMessages: s.setMessages,
			setInputRequest: s.setInputRequest,
			submitInput: s.submitInput,
		}))
	);
	const { inputRequest, addMessage, setMessages, setInputRequest, submitInput } = agentState;

	// UI store
	const uiActions = useUIStore(
		useShallow(s => ({
			setActiveView: s.setActiveView,
			setActiveArtifactTab: s.setActiveArtifactTab,
			triggerCodeRefresh: s.triggerCodeRefresh,
			triggerArtifactsRefresh: s.triggerArtifactsRefresh,
		}))
	);
	const { setActiveView, setActiveArtifactTab, triggerCodeRefresh, triggerArtifactsRefresh } = uiActions;

	/**
	 * Handle sending user message
	 */
	const handleSendUserMessage = useCallback(
		async (userInput: string, setUserInput: (input: string) => void) => {
			if (!userInput.trim()) return;
			// Q3: "随时插话" is intentionally NOT a capability. Without an open
			// confirmation gate there is nowhere to deliver the message, so do
			// not render a phantom "sent" bubble and do not lose the typed text.
			if (!inputRequest) {
				message.warning('当前没有待确认请求，消息未发送（文本已保留）。可查看产物，或在迭代页点击 Continue 恢复 / Stop 结束本轮。');
				return;
			}

			const msgContent = userInput;
			const delivered = await submitInput(msgContent, 'text');
			if (!delivered) return;

			addMessage({
				type: 'user',
				content: msgContent,
				timestamp: new Date().toISOString()
			} as ChatMessage);
			setUserInput('');
		},
		[inputRequest, addMessage, submitInput, message]
	);

	/**
	 * Handle selecting an option from input request
	 */
	const handleSelectOption = useCallback(
		async (option: InputOption, userInput: string, setUserInput: (input: string) => void) => {
			if (!inputRequest) return;

			// A timed-out / orphaned gate has no oneshot sender. Its original
			// "Continue" option (id `yes`, "confirm artifact") used to submit
			// into that dead channel, which only re-issued the "click Continue"
			// hint. Route the click to what the hint actually means: resume the
			// paused iteration from the Iterations page / header action.
			const isStale = Boolean(inputRequest.status && inputRequest.status !== 'pending');
			if (option.id === 'recover_round' || (isStale && option.id !== 'view_artifact')) {
				const projectState = useProjectStore.getState();
				// 恢复必须落到发出确认门的迭代，而不是当前选中的迭代。
				const iterationId = inputRequest.iterationId
					?? projectState.project?.current_iteration_id
					?? projectState.currentIteration?.id;
				if (!iterationId) {
					message.warning('未找到当前迭代，请在 Iterations 页点击 Continue 恢复本轮。');
					return;
				}
				try {
					await API.iteration.continue(iterationId);
					setInputRequest(null);
					message.info('正在恢复本轮，确认门将重新打开。');
				} catch (error) {
					message.error('恢复本轮失败：' + error);
				}
				return;
			}

			if (option.id === 'view_artifact' && inputRequest.isArtifactConfirmation) {
				const artifactTypeToTab: Record<string, string> = {
					idea: 'idea',
					requirements: 'requirements',
					design: 'design',
					plan: 'plan',
					code: 'code'
				};
				const targetTab = artifactTypeToTab[inputRequest.artifactType || ''] || 'idea';
				setActiveArtifactTab(targetTab);

				if (inputRequest.artifactType === 'code') {
					setActiveView('code');
					triggerCodeRefresh();
				} else {
					setActiveView('artifacts');
					triggerArtifactsRefresh();
				}
				return;
			}

			if (option.id === 'feedback' && inputRequest.isArtifactConfirmation) {
				setInputRequest({
					...inputRequest,
					isFeedbackMode: true,
					feedbackPrompt: 'Please enter your feedback:'
				});
				setUserInput('');
				return;
			}

			const delivered = await submitInput(option.id, 'selection');
			if (!delivered) return;

			addMessage({
				type: 'user',
				content: option.label,
				timestamp: new Date().toISOString()
			} as ChatMessage);

			// When user confirms with "yes", update iteration status to Running
			if (option.id === 'yes') {
				updateCurrentIterationStatus('Running');
			}

			setUserInput('');
		},
		[
			inputRequest,
			addMessage,
			submitInput,
			setActiveView,
			setActiveArtifactTab,
			triggerCodeRefresh,
			triggerArtifactsRefresh,
			setInputRequest,
			updateCurrentIterationStatus,
			message
		]
	);

	/**
	 * Handle submitting feedback
	 */
	const handleSubmitFeedback = useCallback(
		async (userInput: string, setUserInput: (input: string) => void, updateCurrentIterationStatus: (status: string) => void) => {
			if (!inputRequest || !userInput.trim()) return;
			const feedback = userInput.trim();
			const delivered = await submitInput(feedback, 'text');
			if (!delivered) return;

			addMessage({
				type: 'agent',
				content: '📝 Feedback received. Regenerating...',
				agentName: 'System',
				timestamp: new Date().toISOString()
			} as ChatMessage);
			addMessage({
				type: 'user',
				content: `💬 Feedback:\n${feedback}`,
				timestamp: new Date().toISOString()
			} as ChatMessage);
			updateCurrentIterationStatus('Running');
			setUserInput('');
		},
		[inputRequest, addMessage, submitInput]
	);

	/**
	 * Handle toggling thinking message expansion
	 */
	const handleToggleThinking = useCallback(
		(index: number) => {
			setMessages((prev) =>
				prev.map((m, i) =>
					i === index && m.type === 'thinking'
						? ({ ...m, isExpanded: !(m as ThinkingMessage).isExpanded } as ChatMessage)
						: m
				)
			);
		},
		[setMessages]
	);

	/**
	 * Handle canceling feedback mode
	 */
	const handleCancelFeedback = useCallback(() => {
		if (inputRequest) {
			setInputRequest({ ...inputRequest, isFeedbackMode: false });
		}
	}, [inputRequest, setInputRequest]);

	return {
		inputRequest,
		handleSendUserMessage,
		handleSelectOption,
		handleSubmitFeedback,
		handleToggleThinking,
		handleCancelFeedback
	};
}
