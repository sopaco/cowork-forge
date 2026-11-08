// This file used to hold a second, unused copy of the chat types.
// The real definitions live in `stores/agentStore.ts` and are what every
// component / hook imports. Re-export them so any external consumer still has
// a stable `types/chat` entry point without two drifting copies.
export type {
  ChatMessage,
  ThinkingMessage,
  UserMessage,
  PMAgentMessage,
  PMAction,
  InputOption,
  InputRequest,
  ChatMode,
} from '../stores/agentStore';
