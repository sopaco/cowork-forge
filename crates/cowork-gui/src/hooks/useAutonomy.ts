import { useEffect } from 'react';
import { App as AntApp } from 'antd';
import {
	selectAutonomyRunning,
	useAutonomyStore
} from '../stores/autonomyStore';

/**
 * 自主模式状态与操作（纯展示层）。
 *
 * 状态本体在全局 store（`stores/autonomyStore.ts`）。事件绑定与轮询兜底
 * 已提升到 `useAutonomyBootstrap`（App 级挂载），这里只注入 antd message，
 * 避免面板挂载 / 卸载导致事件绑定失效或双重轮询。
 */
export function useAutonomy() {
	const { message } = AntApp.useApp();

	const status = useAutonomyStore(s => s.status);
	const ideas = useAutonomyStore(s => s.ideas);
	const cycles = useAutonomyStore(s => s.cycles);
	const running = useAutonomyStore(selectAutonomyRunning);
	const steps = useAutonomyStore(s => s.steps);
	const lastNote = useAutonomyStore(s => s.lastNote);

	// 注入提示函数
	useEffect(() => {
		useAutonomyStore.getState().setNotify((kind, text) => {
			if (kind === 'success') message.success(text);
			else if (kind === 'info') message.info(text);
			else if (kind === 'warning') message.warning(text);
			else message.error(text);
		});
	}, [message]);

	return {
		status,
		ideas,
		cycles,
		running,
		steps,
		lastNote,
		refresh: useAutonomyStore(s => s.refresh),
		runCycle: useAutonomyStore(s => s.runCycle),
		decide: useAutonomyStore(s => s.decide),
		undo: useAutonomyStore(s => s.undo),
		propose: useAutonomyStore(s => s.propose),
		loadIdea: useAutonomyStore(s => s.loadIdea),
		setEnabled: useAutonomyStore(s => s.setEnabled),
		resetTrip: useAutonomyStore(s => s.resetTrip),
		updateConfig: useAutonomyStore(s => s.updateConfig)
	};
}

export default useAutonomy;
