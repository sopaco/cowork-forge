// Chat transcript persistence (C02).
//
// The in-memory Zustand store keeps the FULL history. Only the on-disk copy is
// capped: the first message (original task framing) plus the most recent
// `MAX_CHAT_MESSAGES - 1` messages are written, and the number of dropped
// early messages is recorded so the UI can say "已省略 N 条" instead of
// silently losing context.

import API from '../api';
import type { PendingInputRecord } from '../api';
import { useAgentStore } from '../stores/agentStore';
import { useProjectStore } from '../stores/projectStore';
import type { ChatMessage, InputRequest, InputOption, UserMessage, PMAgentMessage } from '../stores/agentStore';

export const MAX_CHAT_MESSAGES = 2000;
const FLUSH_DELAY_MS = 500;

type StoredMessage = Record<string, unknown>;

let saveTimer: ReturnType<typeof setTimeout> | null = null;
let unsubscribe: (() => void) | null = null;
let bound = false;
let activeIterationId: string | null = null;
let lastSerialized = '';

function currentIterationId(): string | null {
  if (activeIterationId) return activeIterationId;
  const state = useProjectStore.getState();
  return state.currentIteration?.id ?? state.project?.current_iteration_id ?? null;
}

/** Pin persistence to a specific iteration (used while switching iterations). */
export function setChatPersistenceIteration(id: string | null): void {
  activeIterationId = id;
}

function trimForDisk(messages: StoredMessage[]): { kept: StoredMessage[]; omitted: number } {
  if (messages.length <= MAX_CHAT_MESSAGES) {
    return { kept: messages, omitted: 0 };
  }
  const kept = [messages[0], ...messages.slice(messages.length - (MAX_CHAT_MESSAGES - 1))];
  return { kept, omitted: messages.length - kept.length };
}

function buildPayload(): { id: string; messagesJson: string; omittedCount: number } | null {
  const id = currentIterationId();
  if (!id) return null;

  const { messages, pmMessages } = useAgentStore.getState();
  const combined: StoredMessage[] = [
    // `__transient` markers are display-only (e.g. the "已省略 N 条" banner)
    // and must never be written back to disk.
    ...(messages as unknown as StoredMessage[]).filter(m => !m.__transient),
    // PM messages live in a separate store slice; tag them so they can be
    // restored into that slice without adding a second file/field.
    ...(pmMessages as unknown as StoredMessage[]).map(m => ({ ...m, __pm: true })),
  ];
  const { kept, omitted } = trimForDisk(combined);
  return { id, messagesJson: JSON.stringify(kept), omittedCount: omitted };
}

async function writeNow(): Promise<void> {
  if (saveTimer) {
    clearTimeout(saveTimer);
    saveTimer = null;
  }
  const payload = buildPayload();
  if (!payload) return;
  if (payload.messagesJson === lastSerialized) return;
  lastSerialized = payload.messagesJson;
  try {
    await API.input.saveChatHistory(payload.id, payload.messagesJson, payload.omittedCount);
  } catch (error) {
    // Allow a retry on the next change; never break the conversation.
    lastSerialized = '';
    console.warn('[chatHistory] failed to save chat history', error);
  }
}

function schedule(): void {
  if (saveTimer) clearTimeout(saveTimer);
  saveTimer = setTimeout(() => {
    void writeNow();
  }, FLUSH_DELAY_MS);
}

/** Force an immediate write, e.g. at lifecycle event boundaries / tab hide. */
export async function flushChatPersistence(): Promise<void> {
  await writeNow();
}

/**
 * Subscribe once at application level. Returns an unbind function.
 *
 * The 500 ms throttle collapses the high-frequency streaming patches into a
 * single disk write; `flushChatPersistence` is called from useAppEvents at
 * turn/lifecycle boundaries so nothing is lost on a fast close.
 */
export function bindChatPersistence(): () => void {
  if (bound) return () => undefined;
  bound = true;

  unsubscribe = useAgentStore.subscribe((state, prev) => {
    if (state.messages === prev.messages && state.pmMessages === prev.pmMessages) return;
    schedule();
  });

  const onVisibilityChange = (): void => {
    if (document.visibilityState === 'hidden') void writeNow();
  };
  const onBeforeUnload = (): void => {
    void writeNow();
  };
  document.addEventListener('visibilitychange', onVisibilityChange);
  window.addEventListener('beforeunload', onBeforeUnload);

  return () => {
    unsubscribe?.();
    unsubscribe = null;
    document.removeEventListener('visibilitychange', onVisibilityChange);
    window.removeEventListener('beforeunload', onBeforeUnload);
    void writeNow();
    bound = false;
  };
}

/**
 * Restore a chat transcript for `iterationId`.
 *
 * A missing / unreadable file is a normal "fresh round" case: the store is
 * cleared. When the persisted copy was trimmed, a transient system banner is
 * inserted at the head so the omission is visible (and persisted with the
 * rest of the round from then on).
 */
export async function restoreChatHistory(iterationId: string): Promise<void> {
  setChatPersistenceIteration(iterationId);
  const store = useAgentStore.getState();
  try {
    const file = await API.input.loadChatHistory(iterationId);
    if (!file) {
      store.setMessages([]);
      store.setPMMessages([]);
      store.setOmittedCount(0);
      lastSerialized = '';
      return;
    }

    const all = (file.messages ?? []) as StoredMessage[];
    const messages = all.filter(m => !m.__pm && !m.__transient) as unknown as ChatMessage[];
    const pmMessages = all
      .filter(m => m.__pm)
      .map(m => {
        const { __pm: _ignored, ...rest } = m;
        return rest;
      }) as unknown as (UserMessage | PMAgentMessage)[];

    store.setMessages(messages);
    store.setPMMessages(pmMessages);
    store.setOmittedCount(file.omitted_count ?? 0);

    if ((file.omitted_count ?? 0) > 0) {
      store.setMessages(prev => [
        {
          type: 'system',
          content: `已省略 ${file.omitted_count} 条早期消息；早期决策与约束请以会话首条与 artifacts/ 下的产物为准。`,
          timestamp: new Date().toISOString(),
          __transient: true,
        } as unknown as ChatMessage,
        ...prev,
      ]);
    }
    lastSerialized = '';
  } catch (error) {
    console.warn('[chatHistory] failed to restore chat history', error);
    store.setOmittedCount(0);
  }
}

/** Map a persisted pending record to the store's InputRequest shape. */
export function pendingRecordToInputRequest(record: PendingInputRecord): InputRequest {
  const rawPrompt = record.prompt ?? '';
  const artifactMatch = rawPrompt.match(/\[ARTIFACT_TYPE:(\w+)\]\s*$/);
  const artifactType = artifactMatch ? artifactMatch[1] : undefined;
  const prompt = rawPrompt.replace(/\[ARTIFACT_TYPE:\w+\]\s*$/, '').trim();
  const options: InputOption[] = (record.options ?? []).map(o => ({
    id: o.id,
    label: o.label,
    description: o.description,
  }));

  return {
    requestId: record.request_id,
    prompt,
    options,
    isArtifactConfirmation: Boolean(artifactType),
    artifactType,
    iterationId: record.iteration_id,
    stageName: record.stage_name,
    createdAt: record.created_at,
    expiresAt: record.expires_at,
    timeoutSeconds: record.timeout_seconds,
    timeoutAction: record.timeout_action,
    timeoutHint: record.timeout_hint,
    recoveryHint: record.recovery_hint,
    artifactUrl: artifactType ? artifactRelativeUrl(artifactType) : undefined,
    status: record.status,
  };
}

/** Workspace-relative artifact link (no custom protocol). */
export function artifactRelativeUrl(artifactType: string): string {
  switch (artifactType) {
    case 'idea': return 'artifacts/idea.md';
    case 'requirements': return 'artifacts/prd.md';
    case 'design': return 'artifacts/design.md';
    case 'plan': return 'artifacts/plan.md';
    case 'code': return 'workspace/';
    case 'check': return 'artifacts/check_report.md';
    case 'delivery': return 'artifacts/delivery_report.md';
    default: return 'artifacts/';
  }
}
