import { useEffect, useRef } from 'react';
import { listen } from '@tauri-apps/api/event';
import { App as AntApp } from 'antd';
import { useProjectStore, useAgentStore, useUIStore, ensureAutonomyEventsBound } from '../stores';
import { useAutonomyStore } from '../stores/autonomyStore';
import { useShallow } from 'zustand/react/shallow';
import API from '../api';
import type { PendingInputRecord } from '../api';
import type {
	ChatMessage,
	ThinkingMessage,
	InputOption,
	PMAction,
	PMAgentMessage
} from '../stores';
import {
	flushChatPersistence,
	restoreChatHistory,
	pendingRecordToInputRequest,
	artifactRelativeUrl
} from '../services/chatHistory';

/**
 * Hook for handling all Tauri events in the application.
 *
 * 性能优化要点：
 * 1. 所有 store 通过 selector + useShallow 取多个 action，避免订阅整个 store
 * 2. 流式 agent_streaming 事件走 raf 节流（每帧合并一次），每秒 setState 从 ~30 次降到 ≤60 次
 * 3. 末尾消息 content 走 appendLastMessageContent / appendLastPMMessageContent 的 mutable patch
 * 4. 非流式事件（agent_event/tool_call/tool_result）保留原直写路径，因为它们频率低
 *
 * C01: 所有事件在本 hook（应用级）注册，不依赖 AutonomyPanel 是否被挂载，
 * 因此不会因为停留在某一页而收不到调研 / 进度 / 上下文通知。
 */
export function useAppEvents(userInput: string, setUserInput: (input: string) => void) {
	const { message } = AntApp.useApp();
	const listenersRegistered = useRef(false);

	// Project store actions: 多 action 通过 useShallow 一次取，避免重渲
	const projectActions = useProjectStore(
		useShallow(s => ({
			loadProject: s.loadProject,
			loadIterations: s.loadIterations,
			setCurrentIteration: s.setCurrentIteration,
			updateCurrentIterationStatus: s.updateCurrentIterationStatus,
			setIsExecuting: s.setIsExecuting,
		}))
	);

	// Agent store actions
	const agentActions = useAgentStore(
		useShallow(s => ({
			setMessages: s.setMessages,
			clearMessages: s.clearMessages,
			setPMMessages: s.setPMMessages,
			clearPMMessages: s.clearPMMessages,
			setProcessing: s.setProcessing,
			setCurrentAgent: s.setCurrentAgent,
			setCurrentStage: s.setCurrentStage,
			setInputRequest: s.setInputRequest,
			setPmProcessing: s.setPmProcessing,
			setPendingPMActions: s.setPendingPMActions,
			flushPendingPMActions: s.flushPendingPMActions,
			submitInput: s.submitInput,
			loadPMWelcomeMessage: s.loadPMWelcomeMessage,
			appendLastMessageContent: s.appendLastMessageContent,
			appendLastPMMessageContent: s.appendLastPMMessageContent,
			addMessage: s.addMessage,
			setOmittedCount: s.setOmittedCount,
		recordEventFailure: s.recordEventFailure,
		setProgress: s.setProgress,
		setActiveExecution: s.setActiveExecution,
		setExecutionBusy: s.setExecutionBusy,
		clearExecutionBusy: s.clearExecutionBusy,
	}))
	);

	// UI store actions + state
	const uiState = useUIStore(
		useShallow(s => ({
			commandPaletteVisible: s.commandPaletteVisible,
			setActiveView: s.setActiveView,
			setCommandPaletteVisible: s.setCommandPaletteVisible,
			setActiveArtifactTab: s.setActiveArtifactTab,
			triggerArtifactsRefresh: s.triggerArtifactsRefresh,
			triggerCodeRefresh: s.triggerCodeRefresh,
			triggerMemoryRefresh: s.triggerMemoryRefresh,
			triggerKnowledgeRefresh: s.triggerKnowledgeRefresh,
		}))
	);

	useEffect(() => {
		const setupListeners = async () => {
			if (listenersRegistered.current) return;
			listenersRegistered.current = true;

			// ===== 流式 chunk 缓冲 + raf 节流 =====
			let pipelineBuffer = '';
			let pipelineLastMeta: { isLast?: boolean; agentName?: string; msgType?: string } | null = null;
			let pipelineRafId: number | null = null;
			let pmBuffer = '';
			let pmLastMeta: { isLast?: boolean } | null = null;
			let pmRafId: number | null = null;

			const flushPipeline = () => {
				pipelineRafId = null;
				if (!pipelineBuffer) {
					if (pipelineLastMeta?.isLast && pipelineLastMeta.agentName) {
						agentActions.appendLastMessageContent('', { isLast: true, agentName: pipelineLastMeta.agentName, msgType: pipelineLastMeta.msgType });
					}
					pipelineLastMeta = null;
					return;
				}
				agentActions.appendLastMessageContent(pipelineBuffer, {
					isLast: pipelineLastMeta?.isLast,
					agentName: pipelineLastMeta?.agentName,
					msgType: pipelineLastMeta?.msgType,
				});
				pipelineBuffer = '';
				pipelineLastMeta = null;
			};

			const flushPM = () => {
				pmRafId = null;
				if (!pmBuffer) {
					if (pmLastMeta?.isLast) {
						agentActions.appendLastPMMessageContent('', { isLast: true });
					}
					pmLastMeta = null;
					return;
				}
				agentActions.appendLastPMMessageContent(pmBuffer, { isLast: pmLastMeta?.isLast });
				pmBuffer = '';
				pmLastMeta = null;
			};

			const schedulePipelineFlush = () => {
				if (pipelineRafId == null) {
					pipelineRafId = requestAnimationFrame(flushPipeline);
				}
			};
			const schedulePMFlush = () => {
				if (pmRafId == null) {
					pmRafId = requestAnimationFrame(flushPM);
				}
			};

			const pushSystemMessage = (content: string): void => {
				agentActions.addMessage({
					type: 'system',
					content,
					timestamp: new Date().toISOString(),
				} as ChatMessage);
			};

			/**
			 * 排队语义下同一进程只有一个执行体。生命周期事件自带 iteration id；
			 * 高频事件没有 id，用 activeIterationId 判断归属。用户切去看别的迭代时，
			 * 后台任务的事件不得改写前台的消息、进度、徽标或视图。
			 */
			const belongsToVisibleIteration = (eventIterationId?: string | null): boolean => {
				const { currentIteration } = useProjectStore.getState();
				const { activeIterationId } = useAgentStore.getState().executionScope;
				const id = eventIterationId ?? activeIterationId;
				if (!id || !currentIteration?.id) return true;
				return currentIteration.id === id;
			};

			const activateIterationForExecution = async (iterationId: string, status: string) => {
				agentActions.setProcessing(true);
				projectActions.setIsExecuting(true);

				try {
					const fullIteration = await API.iteration.get(iterationId);
					const { currentIteration } = useProjectStore.getState();
					if (currentIteration?.id !== iterationId) {
						agentActions.clearMessages();
						await restoreChatHistory(iterationId);
					}
					projectActions.setCurrentIteration({ ...fullIteration, status });
				} catch (error) {
					console.error('[App] Failed to load iteration for execution:', error);
					projectActions.updateCurrentIterationStatus(status);
				}

				uiState.setActiveView('chat');
			};

			/** Backfill a confirmation gate after a webview reload. */
			const backfillPendingInput = async (): Promise<void> => {
				try {
					const records = await API.input.listPending();
					const usable = records.filter(r => r.status === 'pending' || r.status === 'orphaned');
					const chosen: PendingInputRecord | undefined =
						usable.find(r => r.status === 'pending') ?? usable[0];
					if (!chosen) return;
					if (useAgentStore.getState().inputRequest) return;
					projectActions.updateCurrentIterationStatus('Paused');
					agentActions.setInputRequest(pendingRecordToInputRequest(chosen));
				} catch (error) {
					console.warn('[App] Failed to backfill pending input request', error);
					agentActions.recordEventFailure('gui_get_pending_input_requests');
				}
			};

			// Each binding carries a name so `allSettled` failures are visible
			// to the user instead of silently disabling one event channel.
			const bindings: Array<[string, Promise<unknown>]> = [
				// Iteration lifecycle events
				['iteration_created', listen('iteration_created', () => {
					projectActions.loadProject();
					message.success('Iteration created');
				})],

				['iteration_started', listen('iteration_started', async (event) => {
					const iterationId = event.payload as string;
					agentActions.setActiveExecution(iterationId);
					void flushChatPersistence();
					await activateIterationForExecution(iterationId, 'Running');
					message.info('Iteration started');
				})],

				['iteration_continued', listen('iteration_continued', async (event) => {
					const iterationId = event.payload as string;
					agentActions.setActiveExecution(iterationId);
					void flushChatPersistence();
					await activateIterationForExecution(iterationId, 'Running');
					message.info('Iteration continued');
				})],

				['iteration_retrying', listen('iteration_retrying', async (event) => {
					const iterationId = event.payload as string;
					agentActions.setActiveExecution(iterationId);
					void flushChatPersistence();
					await activateIterationForExecution(iterationId, 'Running');
					message.info('Retrying iteration...');
				})],

				['iteration_completed', listen('iteration_completed', (event) => {
					const iterationId = event.payload as string;
					const isVisible = belongsToVisibleIteration(iterationId);
					agentActions.setActiveExecution(null);
					if (!isVisible) {
						message.info(`迭代 ${iterationId} 已在后台结束，当前面板保持不变`);
						return;
					}
					void flushChatPersistence();
					agentActions.setProcessing(false);
					projectActions.setIsExecuting(false);
					agentActions.setCurrentAgent(null);
					agentActions.setCurrentStage(null);
					agentActions.setInputRequest(null);
					agentActions.setProgress(null);
					projectActions.updateCurrentIterationStatus('Completed');
					projectActions.loadProject();
					uiState.triggerMemoryRefresh();
					uiState.triggerKnowledgeRefresh();
					agentActions.clearPMMessages();
					uiState.setActiveView('chat');
					agentActions.loadPMWelcomeMessage(iterationId);
					message.success('Iteration completed');
				})],

				['iteration_cancelled', listen('iteration_cancelled', (event) => {
					// Q1: cancel/timeout = paused and resumable, nothing is lost.
					const iterationId = event.payload as string;
					const isVisible = belongsToVisibleIteration(iterationId);
					agentActions.setActiveExecution(null);
					if (!isVisible) {
						message.info(`迭代 ${iterationId} 已在后台结束，当前面板保持不变`);
						return;
					}
					void flushChatPersistence();
					agentActions.setProcessing(false);
					projectActions.setIsExecuting(false);
					agentActions.setCurrentAgent(null);
					agentActions.setCurrentStage(null);
					agentActions.setInputRequest(null);
					agentActions.setProgress(null);
					projectActions.updateCurrentIterationStatus('Paused');
					projectActions.loadProject();
					uiState.triggerMemoryRefresh();
					uiState.triggerKnowledgeRefresh();
					pushSystemMessage('本轮已暂停，未丢失：已完成的阶段与产物都保留。可在顶部点击 Continue 恢复本轮，或 Retry 重跑当前阶段。');
					agentActions.loadPMWelcomeMessage(iterationId);
					message.warning({
						content: '本轮已暂停，未丢失。点击 Continue 恢复，或 Retry 重跑本阶段。',
						duration: 8,
					});
				})],

				['iteration_failed', listen('iteration_failed', (event) => {
					const [iterationId, error] = event.payload as [string, string];
					const isVisible = belongsToVisibleIteration(iterationId);
					agentActions.setActiveExecution(null);
					if (!isVisible) {
						message.info(`迭代 ${iterationId} 已在后台结束，当前面板保持不变`);
						return;
					}
					void flushChatPersistence();
					agentActions.setProcessing(false);
					projectActions.setIsExecuting(false);
					agentActions.setCurrentAgent(null);
					agentActions.setCurrentStage(null);
					agentActions.setInputRequest(null);
					agentActions.setProgress(null);
					projectActions.updateCurrentIterationStatus('Failed');
					projectActions.loadProject();
					message.error('Iteration failed: ' + error);
				})],

				['iteration_busy', listen('iteration_busy', (event) => {
					const payload = event.payload as {
						iteration_id?: string | null;
						busy_iteration_id?: string | null;
						holder?: string | null;
					};
					// 排队不是失败：状态、聊天、进度全部保持原样。
					agentActions.setExecutionBusy({
						requestedIterationId: payload.iteration_id ?? null,
						busyIterationId: payload.busy_iteration_id ?? null,
						holder: payload.holder ?? null,
					});
					message.warning({
						content: `迭代 ${payload.busy_iteration_id ?? '?'} 正在执行，本次启动未生效。等它结束后重新点击开始即可。`,
						duration: 6,
					});
				})],

				// Agent events (non-streaming) — 用于 thinking 和系统级 agent 消息
				['agent_event', listen('agent_event', (event) => {
					const { content, agent_name, message_type, stage_name, level } = event.payload as {
						content?: string;
						agent_name?: string;
						message_type?: string;
						stage_name?: string;
						level?: string;
					};
					if (!belongsToVisibleIteration()) return;

					if (agent_name) agentActions.setCurrentAgent(agent_name);
					if (stage_name) agentActions.setCurrentStage(stage_name);
					if (!content) return;

					agentActions.setMessages((prev) => {
						const lastMsg = prev[prev.length - 1];
						const isThinking = message_type === 'thinking';

						if (isThinking) {
							if (
								lastMsg?.type === 'thinking' &&
								(lastMsg as ThinkingMessage).isStreaming &&
								(lastMsg as ThinkingMessage).agentName === agent_name
							) {
								return [
									...prev.slice(0, -1),
									{
										...lastMsg,
										content: (lastMsg as ThinkingMessage).content + content
									} as ChatMessage
								];
							}
							return [
								...prev,
								{
									type: 'thinking',
									content,
									agentName: agent_name || 'AI Agent',
									stageName: stage_name,
									isStreaming: true,
									isExpanded: false,
									timestamp: new Date().toISOString()
								} as ThinkingMessage
							] as ChatMessage[];
						} else {
							if (
								lastMsg?.type === 'agent' &&
								(lastMsg as { isStreaming?: boolean }).isStreaming &&
								(lastMsg as { agentName?: string }).agentName === agent_name
							) {
								return [
									...prev.slice(0, -1),
									{
										...lastMsg,
										content: (lastMsg as { content: string }).content + content
									} as ChatMessage
								];
							}
							return [
								...prev,
								{
									type: 'agent',
									content,
									agentName: agent_name || 'AI Agent',
									stageName: stage_name,
									level,
									isStreaming: true,
									timestamp: new Date().toISOString()
								} as ChatMessage
							] as ChatMessage[];
						}
					});
				})],

				// Agent streaming events — 走 raf 节流 + mutable patch
				['agent_streaming', listen('agent_streaming', (event) => {
					const { content, agent_name, is_thinking, is_first, is_last } = event.payload as {
						content?: string;
						agent_name?: string;
						is_thinking?: boolean;
						is_first?: boolean;
						is_last?: boolean;
					};

					// PM Agent 流式
					if (agent_name === 'PM Agent') {
						if (is_last && !content) {
							void flushChatPersistence();
							flushPM();
							agentActions.setPMMessages((prev) => {
								const lastMsg = prev[prev.length - 1];
								if (lastMsg?.type === 'pm_agent') {
									return [...prev.slice(0, -1), { ...lastMsg, isStreaming: false } as PMAgentMessage];
								}
								return prev;
							});
							agentActions.flushPendingPMActions();
							agentActions.setPmProcessing(false);
							return;
						}

						if (!content) return;
						if (is_first && pmBuffer) flushPM();
						pmBuffer += content;
						pmLastMeta = { isLast: is_last };
						schedulePMFlush();
						return;
					}

					if (!belongsToVisibleIteration()) return;

				// Pipeline Agent 流式：is_last + 空 content 是回合收尾信号。
					// 必须显式关闭 isStreaming，否则 MarkdownMessage 永远走
					// streaming 渲染（表格 / 代码高亮不生效），下一轮还会拼进同一条。
					if (is_last && !content) {
						void flushChatPersistence();
						flushPipeline();
						const last = useAgentStore.getState().messages.slice(-1)[0] as
							| (ChatMessage & { isStreaming?: boolean })
							| undefined;
						if (last?.isStreaming) {
							agentActions.appendLastMessageContent('', {
								isLast: true,
								agentName: agent_name,
								msgType: pipelineLastMeta?.msgType,
							});
						}
						pipelineLastMeta = null;
						return;
					}

					if (!content) return;
					const msgType = is_thinking ? 'thinking' : 'agent';
					if (is_first && pipelineBuffer) flushPipeline();
					pipelineBuffer += content;
					pipelineLastMeta = { isLast: is_last, agentName: agent_name, msgType };
					schedulePipelineFlush();
				})],

				// Tool events
				['tool_call', listen('tool_call', (event) => {
					const { tool_name, arguments: args, agent_name } = event.payload as {
						tool_name: string;
						arguments: Record<string, unknown>;
						agent_name?: string;
					};
					if (!belongsToVisibleIteration()) return;
					if (pipelineBuffer) flushPipeline();
					agentActions.addMessage({
						type: 'tool_call',
						toolName: tool_name,
						arguments: args,
						agentName: agent_name || 'AI Agent',
						timestamp: new Date().toISOString()
					} as ChatMessage);
				})],

				['tool_result', listen('tool_result', (event) => {
					const { tool_name, result, success, agent_name } = event.payload as {
						tool_name: string;
						result: string;
						success: boolean;
						agent_name?: string;
					};
					if (!belongsToVisibleIteration()) return;
					if (pipelineBuffer) flushPipeline();
					void flushChatPersistence();
					agentActions.addMessage({
						type: 'tool_result',
						toolName: tool_name,
						result,
						success,
						agentName: agent_name || 'AI Agent',
						timestamp: new Date().toISOString()
					} as ChatMessage);
				})],

				// PM actions event
				['pm_actions', listen('pm_actions', (event) => {
					const { actions } = event.payload as { actions: PMAction[] };
					agentActions.setPendingPMActions(actions);
				})],

				// Structured input request (C03)
				['input_request', listen('input_request', async (event) => {
					const payload = event.payload as {
						request_id: string;
						prompt?: string;
						options?: InputOption[];
						iteration_id?: string | null;
						stage_name?: string | null;
						created_at?: string;
						expires_at?: string;
						timeout_seconds?: number;
						timeout_action?: string;
						timeout_hint?: string;
						recovery_hint?: string;
					};
					void flushChatPersistence();
					projectActions.updateCurrentIterationStatus('Paused');

					const rawPrompt = payload.prompt ?? '';
					const artifactMatch = rawPrompt.match(/\[ARTIFACT_TYPE:(\w+)\]\s*$/);
					const artifactType = artifactMatch ? artifactMatch[1] : undefined;
					const cleanPrompt = rawPrompt.replace(/\[ARTIFACT_TYPE:\w+\]\s*$/, '').trim();

					if (payload.iteration_id) {
						try {
							const { currentIteration } = useProjectStore.getState();
							if (currentIteration?.id !== payload.iteration_id) {
								const fullIteration = await API.iteration.get(payload.iteration_id);
								projectActions.setCurrentIteration(fullIteration);
							}
						} catch (err) {
							console.error('[App] Failed to refresh iteration before confirmation:', err);
						}
					}

					agentActions.setInputRequest({
						requestId: payload.request_id,
						prompt: cleanPrompt,
						options: payload.options ?? [],
						isArtifactConfirmation: Boolean(artifactType),
						artifactType,
						iterationId: payload.iteration_id ?? null,
						stageName: payload.stage_name ?? null,
						createdAt: payload.created_at,
						expiresAt: payload.expires_at,
						timeoutSeconds: payload.timeout_seconds,
						timeoutAction: payload.timeout_action,
						timeoutHint: payload.timeout_hint,
						recoveryHint: payload.recovery_hint,
						artifactUrl: artifactType ? artifactRelativeUrl(artifactType) : undefined,
						status: 'pending',
					});
					setUserInput('');
				})],

				// Confirmation state changes (answered / timeout / dismissed).
				// Never clears inputRequest here: only a delivered submission or a
				// lifecycle event may do that.
				['input_request_state', listen('input_request_state', (event) => {
					const payload = event.payload as {
						request_id?: string;
						status?: string;
						reason?: string;
						hint?: string;
					};
					const current = useAgentStore.getState().inputRequest;
					if (current && current.requestId === payload.request_id) {
						agentActions.setInputRequest({ ...current, status: payload.status });
					}
					if (payload.status && payload.status !== 'pending' && payload.status !== 'answered') {
						const line = `确认门状态：${payload.status}（${payload.reason ?? ''}）。${payload.hint ?? '请在 Iterations 页点击 Continue 恢复本轮。'}`;
						// A repeated click on a dead gate re-emits the same state;
						// do not pile up identical rows in the persisted transcript.
						const alreadyShown = useAgentStore.getState().messages.some(
							(m) => m.type === 'system' && (m as { content?: string }).content === line
						);
						if (!alreadyShown) pushSystemMessage(line);
					}
					void flushChatPersistence();
				})],

				// Stage-level progress (C01)
				['progress', listen('progress', (event) => {
					const payload = event.payload as {
						task_id?: string | null;
						current?: number;
						total?: number;
						message?: string;
						stage_id?: string | null;
						stage_label?: string | null;
					};
					// task_id 形如 pipeline:{iteration_id}，是进度事件自带的归属信息。
					const scopeId = payload.task_id?.startsWith('pipeline:')
						? payload.task_id.slice('pipeline:'.length)
						: null;
					if (!belongsToVisibleIteration(scopeId)) return;
					agentActions.setProgress({
						current: payload.current ?? 0,
						total: payload.total ?? 0,
						message: payload.message ?? '',
						stageId: payload.stage_id ?? null,
						stageLabel: payload.stage_label ?? null,
					});
				})],

				// Context truncation notice (C02)
				['context_notice', listen('context_notice', (event) => {
					const payload = event.payload as {
						kind?: string;
						message?: string;
						stage_name?: string | null;
					};
					const text = payload.message ?? '部分上下文已被省略';
					const line = `上下文提示（${payload.kind ?? 'notice'}）：${text}`;
					// A context notice describes a state, not an event: retrying or
					// resuming a stage re-emits it. Dedup by content so the persisted
					// transcript does not accumulate identical rows across restarts.
					const alreadyShown = useAgentStore.getState().messages.some(
						(m) => m.type === 'system' && (m as { content?: string }).content === line
					);
					if (alreadyShown) return;
					pushSystemMessage(line);
					message.warning(text);
					void flushChatPersistence();
				})],

				// Emit failure reported by the Rust `emit_checked` helper (C01)
				['event_delivery_error', listen('event_delivery_error', (event) => {
					const payload = event.payload as { event?: string; error?: string };
					const name = payload.event ?? 'unknown';
					agentActions.recordEventFailure(name);
					message.error(`事件 ${name} 发送失败：${payload.error ?? 'unknown error'}`);
				})],

				// Project events
				['project_loaded', listen('project_loaded', async () => {
					void flushChatPersistence();
					agentActions.setProcessing(false);
					agentActions.setCurrentAgent(null);
					agentActions.setInputRequest(null);
					agentActions.setProgress(null);
					agentActions.clearExecutionBusy();
					agentActions.setActiveExecution(null);
					agentActions.clearPMMessages();
					agentActions.setCurrentStage(null);
					agentActions.setPmProcessing(false);
					projectActions.setIsExecuting(false);
					agentActions.clearMessages();
					// Order matters: clear the old iteration BEFORE loading the
					// project, then restore using the NEW current_iteration_id.
					// Otherwise iteration A's transcript shows up under B.
					projectActions.setCurrentIteration(null);
					await projectActions.loadProject();
					const newId = useProjectStore.getState().project?.current_iteration_id ?? null;
					if (newId) await restoreChatHistory(newId);
					await backfillPendingInput();
					uiState.setActiveView('iterations');
					message.success('Project loaded');
				})],

				['project_initialized', listen('project_initialized', async () => {
					void flushChatPersistence();
					agentActions.setProcessing(false);
					agentActions.setCurrentAgent(null);
					agentActions.setInputRequest(null);
					agentActions.setProgress(null);
					agentActions.clearExecutionBusy();
					agentActions.setActiveExecution(null);
					agentActions.clearPMMessages();
					agentActions.setCurrentStage(null);
					agentActions.setPmProcessing(false);
					projectActions.setIsExecuting(false);
					agentActions.clearMessages();
					projectActions.setCurrentIteration(null);
					await projectActions.loadProject();
					const newId = useProjectStore.getState().project?.current_iteration_id ?? null;
					if (newId) await restoreChatHistory(newId);
					await backfillPendingInput();
					uiState.setActiveView('iterations');
					message.success('Project initialized');
				})],

				// Knowledge events
				['knowledge_regeneration_completed', listen('knowledge_regeneration_completed', () => {
					uiState.triggerKnowledgeRefresh();
					message.success('Knowledge updated');
				})],

				['knowledge_regeneration_failed', listen<[string, string]>('knowledge_regeneration_failed', (event) => {
					const [iterationId, error] = event.payload;
					console.error('[App] Knowledge regeneration failed:', iterationId, error);
					message.error('Knowledge generation failed: ' + error);
				})],

				// Tray navigation event (emitted when user clicks "Settings" in tray menu)
				['tray_navigate', listen<string>('tray_navigate', (event) => {
					if (event.payload === 'settings') uiState.setActiveView('settings');
				})],
			];

			// Register all listeners in parallel; a single failure must not hide
			// the rest, and must be visible to the user (C01).
			const results = await Promise.allSettled(bindings.map(([, promise]) => promise));
			results.forEach((result, index) => {
				if (result.status === 'rejected') {
					const name = bindings[index][0];
					agentActions.recordEventFailure(name);
					console.error(`[App] Failed to bind event ${name}`, result.reason);
					message.error(`事件监听 ${name} 注册失败`);
				}
			});

			// Application-level autonomy bindings: research events must arrive
			// regardless of which page the user is currently looking at.
			ensureAutonomyEventsBound();
			void useAutonomyStore.getState().refresh();

			// Check if there's already an open project (e.g. --workspace launch)
			try {
				const hasOpenProject = await API.workspace.hasOpen();
				if (hasOpenProject) {
					await projectActions.loadProject();
					const currentId = useProjectStore.getState().currentIteration?.id
						?? useProjectStore.getState().project?.current_iteration_id
						?? null;
					if (currentId) await restoreChatHistory(currentId);
					await backfillPendingInput();
					uiState.setActiveView('iterations');
				}
			} catch (error) {
				console.error('[App] Failed to check for open project:', error);
				agentActions.recordEventFailure('has_open_project');
			}
		};

		void setupListeners();

		// Keyboard shortcuts
		const handleKeyDown = (e: KeyboardEvent) => {
			if ((e.ctrlKey || e.metaKey) && e.key === 'k') {
				e.preventDefault();
				uiState.setCommandPaletteVisible(!uiState.commandPaletteVisible);
			}
		};

		window.addEventListener('keydown', handleKeyDown);
		return () => window.removeEventListener('keydown', handleKeyDown);
	}, []);

	return {
		// Expose any needed state or actions
	};
}
