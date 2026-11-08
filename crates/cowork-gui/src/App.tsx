import React, { useEffect, useRef, useState, useMemo, useCallback, Suspense, lazy } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { Layout, Menu, Button, Empty, App as AntApp, Tag, Spin } from 'antd';
import {
	FolderOutlined,
	FileTextOutlined,
	CodeOutlined,
	EyeOutlined,
	PlayCircleOutlined,
	ReloadOutlined,
	StopOutlined,
	MessageOutlined,
	AppstoreOutlined,
	DatabaseOutlined,
	BranchesOutlined,
	CheckCircleOutlined,
	RocketOutlined,
	BookOutlined,
	SettingOutlined,
	ControlOutlined
} from '@ant-design/icons';

import { useProjectStore, useAgentStore, useUIStore } from './stores';
import { LoadingScreen, StatusBadge } from './components/common';
import { useAppEvents, usePMAgent, useIterationActions, useChatInput, useAutonomyBootstrap } from './hooks';
import { bindChatPersistence } from './services/chatHistory';

import type { ChatMode, PMAction, PMAgentMessage, ChatMessage } from './stores';

// Synchronous import for first-screen component
import ProjectsPanel from './components/ProjectsPanel';

// Lazy load heavy components to improve startup performance
const ArtifactsViewer = lazy(() => import('./components/ArtifactsViewer'));
const CodeEditor = lazy(() => import('./components/CodeEditor'));
const RunnerPanel = lazy(() => import('./components/RunnerPanel'));
const MemoryPanel = lazy(() => import('./components/MemoryPanel'));
const KnowledgePanel = lazy(() => import('./components/KnowledgePanel'));
const CommandPalette = lazy(() => import('./components/CommandPalette'));
const IterationsPanel = lazy(() => import('./components/IterationsPanel'));
const SettingsPanel = lazy(() => import('./components/SettingsPanel'));
// ChatPanel is a named export, need to wrap it
const ChatPanel = lazy(() => import('./components/chat').then(m => ({ default: m.ChatPanel })));
// AgentsSetupPanel is the default export
const AgentsSetupPanel = lazy(() => import('./components/config').then(m => ({ default: m.AgentsSetupPanel })));

const { Sider, Content, Header, Footer } = Layout;

function App() {
	// State
	const [userInput, setUserInput] = useState('');
	const messagesContainerRef = useRef<HTMLDivElement>(null);
	const pmMessagesContainerRef = useRef<HTMLDivElement>(null);

	// Project store - use selectors to avoid unnecessary re-renders
	const project = useProjectStore(state => state.project);
	const iterations = useProjectStore(state => state.iterations);
	const currentIteration = useProjectStore(state => state.currentIteration);
	const loading = useProjectStore(state => state.loading);
	const loadProject = useProjectStore(state => state.loadProject);
	const setCurrentIteration = useProjectStore(state => state.setCurrentIteration);
	const updateCurrentIterationStatus = useProjectStore(state => state.updateCurrentIterationStatus);

	// Agent store - use selectors
	const messages = useAgentStore(state => state.messages);
	const pmMessages = useAgentStore(state => state.pmMessages);
	const isProcessing = useAgentStore(state => state.isProcessing);
	const currentAgent = useAgentStore(state => state.currentAgent);
	const currentStage = useAgentStore(state => state.currentStage);
	const inputRequest = useAgentStore(state => state.inputRequest);
	const pmProcessing = useAgentStore(state => state.pmProcessing);
	const setInputRequest = useAgentStore(state => state.setInputRequest);
	const loadPMWelcomeMessage = useAgentStore(state => state.loadPMWelcomeMessage);

	// UI store - use selectors
	const activeView = useUIStore(state => state.activeView);
	const commandPaletteVisible = useUIStore(state => state.commandPaletteVisible);
	const activeArtifactTab = useUIStore(state => state.activeArtifactTab);
	const artifactsRefreshTrigger = useUIStore(state => state.artifactsRefreshTrigger);
	const codeRefreshTrigger = useUIStore(state => state.codeRefreshTrigger);
	const memoryRefreshTrigger = useUIStore(state => state.memoryRefreshTrigger);
	const knowledgeRefreshTrigger = useUIStore(state => state.knowledgeRefreshTrigger);
	const setActiveView = useUIStore(state => state.setActiveView);
	const setCommandPaletteVisible = useUIStore(state => state.setCommandPaletteVisible);
	const setActiveArtifactTab = useUIStore(state => state.setActiveArtifactTab);

	// Custom hooks
	useAppEvents(userInput, setUserInput);
	// Application-level bindings: chat persistence and autonomy events/polling
	// must not depend on which panel happens to be mounted.
	useAutonomyBootstrap();
	useEffect(() => bindChatPersistence(), []);
	const { handlePMSendMessage, handlePMAction } = usePMAgent();
	const {
		handleSelectIteration,
		handleExecuteIteration,
		handleContinueIteration,
		handleRetryIteration,
		handleCancelIteration,
		isCancelling,
		handleOpenProjectFolder,
		handleOpenIterationFolder,
		handleCommandSelect
	} = useIterationActions();
	const {
		inputRequest: chatInputRequest,
		handleSendUserMessage,
		handleSelectOption,
		handleSubmitFeedback,
		handleToggleThinking,
		handleCancelFeedback
	} = useChatInput();

	// Compute chat mode
	const chatMode = useMemo<ChatMode>(() => {
		if (!currentIteration) return 'disabled';
		const status = currentIteration.status.toLowerCase();
		if (status === 'completed') return 'pm_agent';
		if (isProcessing || status === 'running') return 'pipeline';
		return 'pipeline';
	}, [currentIteration, isProcessing]);

	// A pipeline only counts as stoppable while it is actually working: either the
	// backend holds the iteration lock (`isProcessing`) or a run is in flight that
	// this window did not start (e.g. after a reload).
	const isIterationRunning = useMemo(() => {
		if (!currentIteration) return false;
		return isProcessing || currentIteration.status.toLowerCase() === 'running';
	}, [currentIteration, isProcessing]);

	// Load PM welcome message when entering PM agent mode
	useEffect(() => {
		if (chatMode === 'pm_agent' && currentIteration) {
			const pmMessages = useAgentStore.getState().pmMessages;
			if (pmMessages.length === 0) {
				loadPMWelcomeMessage(currentIteration.id);
			}
		}
	}, [chatMode, currentIteration?.id, loadPMWelcomeMessage]);

	// Stop the previous iteration's running project when the user switches to a
	// different iteration. Without this, dev servers from old iterations keep
	// running in the background (holding their ports) even after the user has
	// moved on to a new iteration.
	const prevIterationIdRef = useRef<string | null>(null);
	useEffect(() => {
		const newId = currentIteration?.id ?? null;
		const oldId = prevIterationIdRef.current;
		if (oldId && newId && oldId !== newId) {
			invoke('stop_iteration_project', { iterationId: oldId }).catch((err) => {
				console.warn(`Failed to stop project for previous iteration ${oldId}:`, err);
			});
		}
		prevIterationIdRef.current = newId;
	}, [currentIteration?.id]);

	// Auto-scroll
	useEffect(() => {
		if (messagesContainerRef.current) {
			messagesContainerRef.current.scrollTop = messagesContainerRef.current.scrollHeight;
		}
	}, [messages]);

	useEffect(() => {
		if (pmMessagesContainerRef.current && pmMessages.length > 0) {
			pmMessagesContainerRef.current.scrollTop = pmMessagesContainerRef.current.scrollHeight;
		}
	}, [pmMessages]);

	// Wrapper functions for ChatPanel callbacks
	const handleSend = useCallback(() => {
		if (chatMode === 'pm_agent') {
			handlePMSendMessage(userInput, setUserInput);
		} else {
			handleSendUserMessage(userInput, setUserInput);
		}
	}, [chatMode, userInput, handlePMSendMessage, handleSendUserMessage]);

	const handleSelectOptionWrapper = useCallback((option: Parameters<typeof handleSelectOption>[0]) => {
		handleSelectOption(option, userInput, setUserInput);
	}, [handleSelectOption, userInput]);

	const handleSubmitFeedbackWrapper = useCallback(() => {
		handleSubmitFeedback(userInput, setUserInput, updateCurrentIterationStatus);
	}, [handleSubmitFeedback, userInput, updateCurrentIterationStatus]);

	const handlePMActionWrapper = useCallback((action: PMAction) => {
		handlePMAction(action, pmMessages as (ChatMessage & { type: 'user' | 'pm_agent' })[]);
	}, [handlePMAction, pmMessages]);

	// Loading fallback for lazy components
	const loadingFallback = (
		<div style={{ display: 'flex', justifyContent: 'center', alignItems: 'center', height: '100%' }}>
			<Spin size="large" tip="Loading..." />
		</div>
	);

	// Render content based on active view
	// 改为条件挂载：访问过的重面板不再保持 display:none + 副作用持续跑
	// 状态在 stores 中保留，切回时从 store 恢复，不影响体验
	const renderContent = () => (
		<div style={{ height: '100%', minHeight: 0, display: 'flex', flexDirection: 'column', overflow: 'hidden' }}>
			{activeView === 'iterations' && (
				<Suspense fallback={loadingFallback}>
					<IterationsPanel
						key="iterations"
						onSelectIteration={handleSelectIteration}
						selectedIterationId={currentIteration?.id}
					/>
				</Suspense>
			)}

			{activeView === 'projects' && (
				<ProjectsPanel key="projects" />
			)}

			{activeView === 'artifacts' && (
				currentIteration ? (
					<Suspense fallback={loadingFallback}>
						<ArtifactsViewer
							key={`artifacts-${currentIteration.id}`}
							iterationId={currentIteration.id}
							activeTab={activeArtifactTab}
							onTabChange={setActiveArtifactTab}
							refreshTrigger={artifactsRefreshTrigger}
						/>
					</Suspense>
				) : (
					<Empty description="Select an iteration" style={{ marginTop: '40px' }} />
				)
			)}

			{activeView === 'code' && (
				currentIteration ? (
					<Suspense fallback={loadingFallback}>
						<CodeEditor
							key={`code-${currentIteration.id}`}
							iterationId={currentIteration.id}
							refreshTrigger={codeRefreshTrigger}
						/>
					</Suspense>
				) : (
					<Empty description="Select an iteration" style={{ marginTop: '40px' }} />
				)
			)}

			{activeView === 'run' && (
				currentIteration ? (
					<Suspense fallback={loadingFallback}>
						<RunnerPanel key={`run-${currentIteration.id}`} iterationId={currentIteration.id} />
					</Suspense>
				) : (
					<Empty description="Select an iteration" style={{ marginTop: '40px' }} />
				)
			)}

			{activeView === 'execution-memory' && (
				<Suspense fallback={loadingFallback}>
					<MemoryPanel
						key={`memory-${memoryRefreshTrigger}`}
						currentSession={currentIteration?.id}
						refreshTrigger={memoryRefreshTrigger}
					/>
				</Suspense>
			)}

			{activeView === 'project-knowledge' && (
				<Suspense fallback={loadingFallback}>
					<KnowledgePanel
						key={`knowledge-${knowledgeRefreshTrigger}`}
						currentSession={project?.id}
						currentIterationId={currentIteration?.id}
						refreshTrigger={knowledgeRefreshTrigger}
					/>
				</Suspense>
			)}

			{activeView === 'settings' && (
				<div style={{ height: '100%', overflow: 'auto' }}>
					<Suspense fallback={loadingFallback}>
						<SettingsPanel />
					</Suspense>
				</div>
			)}

			{activeView === 'config' && (
				<div style={{ height: '100%', overflow: 'auto' }}>
					<Suspense fallback={loadingFallback}>
						<AgentsSetupPanel />
					</Suspense>
				</div>
			)}

			{activeView === 'chat' && (
				currentIteration ? (
					<Suspense fallback={loadingFallback}>
						<ChatPanel
							messages={messages}
							pmMessages={pmMessages as (ChatMessage & { type: 'user' | 'pm_agent' })[]}
							mode={chatMode}
							isProcessing={isProcessing}
							pmProcessing={pmProcessing}
							currentAgent={currentAgent}
							iterationTitle={currentIteration.title}
							iterationDescription={currentIteration.description}
							currentStage={currentStage}
							inputRequest={inputRequest}
							userInput={userInput}
							messagesContainerRef={messagesContainerRef as React.RefObject<HTMLDivElement>}
							pmMessagesContainerRef={pmMessagesContainerRef as React.RefObject<HTMLDivElement>}
							onUserInputChange={setUserInput}
							onSend={handleSend}
							onSelectOption={handleSelectOptionWrapper}
							onSubmitFeedback={handleSubmitFeedbackWrapper}
							onCancelFeedback={handleCancelFeedback}
							onToggleThinking={handleToggleThinking}
							onActionClick={handlePMActionWrapper}
						/>
					</Suspense>
				) : (
					<Empty description="Select an iteration to view chat" style={{ marginTop: '40px' }} />
				)
			)}
		</div>
	);

	if (loading) {
		return <LoadingScreen />;
	}

	return (
		<Layout style={{ minHeight: '100vh' }}>
			<Header
				style={{
					background: '#fff',
					borderBottom: '1px solid #e8e8e8',
					padding: '0 24px',
					display: 'flex',
					alignItems: 'center',
					justifyContent: 'space-between'
				}}
			>
				<div style={{ display: 'flex', alignItems: 'center', gap: '16px' }}>
					<h1 style={{ margin: 0, fontSize: '18px' }}>
						<RocketOutlined style={{ marginRight: '8px', color: '#1890ff' }} />
						Cowork Forge
					</h1>
					{project && (
						<Tag color="blue" style={{ cursor: 'pointer' }} onClick={handleOpenProjectFolder}>
							{project.name}
						</Tag>
					)}
				</div>

				<div style={{ display: 'flex', alignItems: 'center', gap: '12px' }}>
					{currentIteration && (
						<>
							<StatusBadge status={currentIteration.status} />
						{isIterationRunning ? (
							<Button danger icon={<StopOutlined />} onClick={handleCancelIteration} loading={isCancelling}>
								{isCancelling ? 'Stopping' : 'Stop'}
							</Button>
						) : currentIteration.status.toLowerCase() === 'paused' ? (
							<Button
								type="primary"
								icon={<ReloadOutlined />}
								onClick={handleContinueIteration}
								loading={isProcessing}
								title="本轮已暂停，未丢失；从当前阶段恢复"
							>
								Continue
							</Button>
						) : currentIteration.status.toLowerCase() === 'failed' ? (
							<Button
								type="primary"
								icon={<ReloadOutlined />}
								onClick={handleRetryIteration}
								loading={isProcessing}
								title="重跑当前阶段"
							>
								Retry
							</Button>
						) : currentIteration.status.toLowerCase() === 'draft' ? (
							<Button
								type="primary"
								icon={<PlayCircleOutlined />}
								onClick={handleExecuteIteration}
								loading={isProcessing}
							>
								Start Iteration
							</Button>
						) : null}
						</>
					)}
				</div>
			</Header>

			<Layout style={{ height: 'calc(100vh - 64px - 48px)' }}>
				<Sider width={200} style={{ background: '#fff', borderRight: '1px solid #e8e8e8' }}>
					<Menu
						mode="inline"
						selectedKeys={[activeView]}
						onClick={({ key }) => setActiveView(key as typeof activeView)}
						style={{ height: '100%', borderRight: 0 }}
						items={[
							{ key: 'projects', icon: <AppstoreOutlined />, label: 'Projects' },
							{ key: 'iterations', icon: <BranchesOutlined />, label: 'Iterations' },
							{ key: 'chat', icon: <MessageOutlined />, label: 'Collaborate' },
							{ key: 'artifacts', icon: <FileTextOutlined />, label: 'Artifacts' },
							{ key: 'code', icon: <CodeOutlined />, label: 'Code' },
							{ key: 'run', icon: <PlayCircleOutlined />, label: 'Run' },
							{ key: 'execution-memory', icon: <DatabaseOutlined />, label: 'Memory' },
							{ key: 'project-knowledge', icon: <BookOutlined />, label: 'Knowledge' },
							{ type: 'divider' },
							{ key: 'config', icon: <ControlOutlined />, label: 'Agents Setup' },
							{ key: 'settings', icon: <SettingOutlined />, label: 'Settings' }
						]}
					/>
				</Sider>

				<Content style={{ overflow: 'hidden', height: '100%', display: 'flex', flexDirection: 'column' }}>
					{renderContent()}
				</Content>
			</Layout>

			<Footer
				style={{
					background: '#fff',
					borderTop: '1px solid #e8e8e8',
					padding: '12px 24px',
					display: 'flex',
					justifyContent: 'space-between',
					alignItems: 'center'
				}}
			>
				<div style={{ fontSize: '12px', color: '#888' }}>
					{project ? (
						<>
							<span style={{ marginRight: '16px', cursor: 'pointer' }} onClick={handleOpenProjectFolder}>
								Project: <strong>{project.name}</strong>
							</span>
							<span
								style={{ cursor: currentIteration ? 'pointer' : 'default' }}
								onClick={() => currentIteration && handleOpenIterationFolder(currentIteration.id)}
								title={currentIteration ? `Click to open iteration folder: ${currentIteration.id}` : undefined}
							>
								Iterations: <strong>{iterations.length}</strong>
								{currentIteration && <span style={{ marginLeft: '4px', color: '#1890ff' }}>(#{currentIteration.number})</span>}
							</span>
						</>
					) : (
						'No project loaded'
					)}
				</div>
				<div style={{ fontSize: '12px', color: '#888' }}>
					{isProcessing ? (
						<span style={{ color: '#1890ff' }}>
							<Spin size="small" style={{ marginRight: '8px' }} />
							{currentAgent ? `${currentAgent} is working...` : 'Processing...'}
						</span>
					) : (
						<span style={{ color: '#52c41a' }}>
							<CheckCircleOutlined style={{ marginRight: '4px' }} />
							Ready
						</span>
					)}
				</div>
			</Footer>

			<CommandPalette
				visible={commandPaletteVisible}
				onClose={() => setCommandPaletteVisible(false)}
				onCommandSelect={handleCommandSelect}
			/>
		</Layout>
	);
}

export default App;
