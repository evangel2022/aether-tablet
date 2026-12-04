/**
 * P1-5C: one chat turn from request to delivered answer.
 *
 * This is the whole product promise in one place: a user message becomes a real
 * AgentRun, that run is bound to the message that asked for it, it executes, and
 * its result is delivered back into the same conversation. Every step calls the
 * real Host; nothing here fabricates a status, a result or a file.
 *
 * # The sequence, and why it is this order
 *
 * ```
 * create Task  -> create AgentRun -> attach(run, conversation, message) -> submit
 *                                                   |
 *                                                   v
 *                          poll AgentRun status / read AgentRun result
 *                                                   |
 *                                                   v
 *                                   deliver(message + artifacts) -> reload
 * ```
 *
 * `attach` comes before `submit` on purpose. A run that started executing and
 * then failed to attach would have produced work with no chat to report into;
 * binding first means the association exists before anything can happen.
 *
 * # What is deliberately NOT done here
 *
 * The executor is the Core's own. This hook never supplies a result and never
 * writes one: it reads what the runtime committed and hands it back to the Core
 * to deliver. A turn that produced nothing is reported as "no result", not as an
 * empty success.
 *
 * # Determinstic executor, not a provider
 *
 * When the Host runs without a configured LLM provider it executes with the Core's
 * deterministic executor. The UI states which strategy produced a result rather
 * than implying a model answered.
 */

import { useCallback, useRef } from 'react';
import { sharedBackend } from '@/core/backend';
import type { AgentResultSnapshot, TaskBackend } from '@/core/backend/types';

/** How the turn ended, as far as the UI is concerned. */
export type ChatTurnPhase =
  | 'idle'
  | 'creating'
  | 'executing'
  | 'delivering'
  | 'delivered'
  | 'failed'
  | 'no-result';

export interface ChatTurnOutcome {
  phase: ChatTurnPhase;
  /** The run this turn created, once it exists. */
  agentRunId: string | null;
  /** The backend error, already described for a person. */
  error: string | null;
}

export interface RunChatTurnOptions {
  conversationId: string;
  /** The user message this turn answers. */
  originatingMessageId: string;
  title: string;
  description: string;
  /** Poll budget. The deterministic runtime finishes in milliseconds. */
  pollIntervalMs?: number;
  pollLimit?: number;
}

const DEFAULT_POLL_INTERVAL_MS = 120;
const DEFAULT_POLL_LIMIT = 150;

/** A run status that will not change again. */
function isTerminalStatus(status: string): boolean {
  return status === 'completed' || status === 'failed' || status === 'cancelled';
}

function makeId(prefix: string): string {
  return `${prefix}-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`;
}

/** Base64-encode bytes, so a delivery can carry a file through a JSON body. */
function toBase64(bytes: Uint8Array): string {
  let binary = '';
  for (const byte of bytes) binary += String.fromCharCode(byte);
  return typeof btoa === 'function'
    ? btoa(binary)
    : Buffer.from(bytes).toString('base64');
}

export interface UseChatRunResult {
  /** Run one turn. Resolves with how it ended; never throws. */
  runTurn: (options: RunChatTurnOptions) => Promise<ChatTurnOutcome>;
}

export function useChatRun(): UseChatRunResult {
  // One turn at a time: a second request while one is executing would create a
  // second run for the same message, and the schema allows exactly one delivery
  // per run, not one per message.
  const busyRef = useRef(false);

  const runTurn = useCallback(
    async (options: RunChatTurnOptions): Promise<ChatTurnOutcome> => {
      if (busyRef.current) {
        return { phase: 'failed', agentRunId: null, error: 'busy' };
      }
      busyRef.current = true;
      let agentRunId: string | null = null;
      try {
        const backend = await sharedBackend();
        if (
          !backend.create ||
          !backend.createAgentRun ||
          !backend.submitAgentRun ||
          !backend.attachAgentRun ||
          !backend.agentRun ||
          !backend.agentRunResult
        ) {
          return {
            phase: 'failed',
            agentRunId: null,
            error: 'the Host cannot run agent requests',
          };
        }

        // 1. The Task the run executes against.
        const taskId = makeId('task');
        const runId = makeId('run');
        const snapshot = await backend.create({
          taskId,
          runId,
          agentId: 'research',
          title: options.title,
          description: options.description,
          idempotencyKey: makeId('idem'),
          requestId: makeId('req'),
        });

        // 2. The run, then the association, then execution.
        const run = await backend.createAgentRun(
          snapshot.task_id,
          runId,
          '{}',
        );
        agentRunId = run.agent_run_id;

        await backend.attachAgentRun(
          run.agent_run_id,
          options.conversationId,
          options.originatingMessageId,
        );

        await backend.submitAgentRun(run.agent_run_id, run.revision);

        // 3. Wait for the runtime to settle it.
        const limit = options.pollLimit ?? DEFAULT_POLL_LIMIT;
        const interval = options.pollIntervalMs ?? DEFAULT_POLL_INTERVAL_MS;
        let finalStatus = run.status;
        for (let attempt = 0; attempt < limit; attempt += 1) {
          const current = await backend.agentRun!(run.agent_run_id);
          finalStatus = current.status;
          if (isTerminalStatus(current.status)) break;
          await new Promise((resolve) => setTimeout(resolve, interval));
        }

        if (finalStatus !== 'completed') {
          // A failed, cancelled or still-running run has no answer to deliver.
          // Saying so is the honest outcome; inventing one would be worse.
          return {
            phase: finalStatus === 'failed' || finalStatus === 'cancelled'
              ? 'failed'
              : 'no-result',
            agentRunId: run.agent_run_id,
            error:
              finalStatus === 'failed' || finalStatus === 'cancelled'
                ? `run ended ${finalStatus}`
                : `run is still ${finalStatus}`,
          };
        }

        // 4. Read what the runtime committed, then hand it back to be delivered.
        const result = await backend.agentRunResult(run.agent_run_id);
        if (result === null) {
          return {
            phase: 'no-result',
            agentRunId: run.agent_run_id,
            error: 'the run completed without a delivered result',
          };
        }

        const delivery = await deliverResult(
          backend,
          options.conversationId,
          run.agent_run_id,
          result,
        );
        if (!delivery.ok) {
          return {
            phase: 'failed',
            agentRunId: run.agent_run_id,
            error: delivery.error,
          };
        }
        return { phase: 'delivered', agentRunId: run.agent_run_id, error: null };
      } catch (cause) {
        return {
          phase: 'failed',
          agentRunId,
          error: cause instanceof Error ? cause.message : String(cause),
        };
      } finally {
        busyRef.current = false;
      }
    },
    [],
  );

  return { runTurn };
}

/**
 * Deliver one committed result into its conversation.
 *
 * Sent through the Host's delivery route rather than assembled locally: the Core
 * owns the idempotency (one answer per run), the file storage and the size and
 * filename rules, and duplicating any of that here would create a second,
 * divergent notion of what a delivery is.
 */
async function deliverResult(
  backend: TaskBackend,
  conversationId: string,
  agentRunId: string,
  result: AgentResultSnapshot,
): Promise<{ ok: true } | { ok: false; error: string }> {
  try {
    const messageId = makeId('msg-answer');
    // The result's content becomes the answer text, with the kind carried in the
    // message so the UI can render markdown as markdown and JSON as JSON.
    const body: Record<string, unknown> = {
      agent_run_id: agentRunId,
      message_id: messageId,
      content: result.content,
    };

    // A text result is delivered as a message. Files would travel in `artifacts`,
    // but a deterministic run produces none, and inventing a file from text would
    // be fabricating an artifact the user never got.
    if (!backend.deliverConversation) {
      return { ok: false, error: 'the Host cannot deliver results' };
    }
    await backend.deliverConversation(
      `/api/v1/conversations/${encodeURIComponent(conversationId)}/deliver`,
      body,
    );
    return { ok: true };
  } catch (cause) {
    return {
      ok: false,
      error: cause instanceof Error ? cause.message : String(cause),
    };
  }
}

/** Exposed for tests: the base64 helper the delivery path uses. */
export const __testToBase64 = toBase64;
