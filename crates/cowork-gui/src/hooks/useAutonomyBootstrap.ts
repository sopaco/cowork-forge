import { useEffect } from 'react';
import {
	ensureAutonomyEventsBound,
	selectAutonomyRunning,
	useAutonomyStore
} from '../stores/autonomyStore';

/**
 * Application-level autonomy bootstrap (C01 / F7).
 *
 * `ensureAutonomyEventsBound()` used to live in `useAutonomy`, which is only
 * mounted by the lazily-loaded AutonomyPanel / IdeaDetailDrawer. That meant
 * research events were simply not received while the user was on another page.
 * Binding and polling here (mounted by App) makes them independent of the
 * active view.
 */
export function useAutonomyBootstrap(): void {
	useEffect(() => {
		ensureAutonomyEventsBound();
		void useAutonomyStore.getState().refresh();

		let timer: ReturnType<typeof setTimeout> | null = null;
		let stopped = false;

		// Self-rescheduling so the interval adapts to the current state without
		// tearing down / recreating a React effect on every state change.
		const schedule = (): void => {
			if (stopped) return;
			const running = selectAutonomyRunning(useAutonomyStore.getState());
			const delay = running ? 2000 : 15000;
			timer = setTimeout(async () => {
				if (stopped) return;
				try {
					await useAutonomyStore.getState().refreshStatus();
				} catch (error) {
					console.warn('[autonomy] polling refresh failed', error);
				}
				schedule();
			}, delay);
		};

		schedule();
		return () => {
			stopped = true;
			if (timer) clearTimeout(timer);
		};
	}, []);
}

export default useAutonomyBootstrap;
