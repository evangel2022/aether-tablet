/**
 * `DemoBackend` — the browser-local deterministic demo store behind the
 * {@link TaskBackend} interface.
 *
 * The demo engine in `src/state/task-engine.tsx` already owns the authoritative
 * in-memory Task list, the deterministic demo executor and versioned
 * `localStorage` persistence. Re-implementing that here would create a second
 * Task store, so this backend is a thin adapter over a caller-supplied store.
 *
 * The store is supplied by the engine (see `createDemoBackend`). Everything
 * this backend returns is a real P0-2 `TaskSnapshot`, derived from the demo
 * record; nothing is fabricated at call time.
 */

import type { TaskSnapshot } from '@/core/generated/protocol';
import {
  TaskBackendError,
  type CreateTaskRequest,
  type TaskBackend,
  type TaskListPage,
  type TaskListQuery,
} from './types';

/** The slice of the demo engine this backend needs. */
export interface DemoTaskStore {
  /** Current demo tasks, in display order. */
  tasks: TaskSnapshot[];
  /** Insert one Task at the head. Rejects a duplicate id. */
  insert(task: TaskSnapshot): void;
}

export class DemoBackend implements TaskBackend {
  readonly kind = 'demo' as const;

  private readonly store: DemoTaskStore;

  constructor(store: DemoTaskStore) {
    this.store = store;
  }

  async create(request: CreateTaskRequest): Promise<TaskSnapshot> {
    if (this.store.tasks.some((task) => task.task_id === request.taskId)) {
      throw new TaskBackendError('Conflict', {
        code: 'DUPLICATE_TASK',
        message: `a demo task with id ${request.taskId} already exists`,
      });
    }
    const now = Date.now();
    // The demo store is deterministic: a created task starts `queued`.
    const task: TaskSnapshot = {
      task_id: request.taskId,
      run_id: request.runId,
      agent_id: request.agentId,
      title: request.title,
      // The demo store has no separate description column, so the request value
      // is carried through unchanged to keep the shape identical to the wire
      // contract. The demo is not a product runtime.
      description: request.description ?? '',
      status: 'queued',
      provenance: { kind: 'simulated', provider_id: 'aether.tablet.demo' },
      revision: 1,
      created_at_ms: now,
      updated_at_ms: now,
    };
    this.store.insert(task);
    // Return the stored instance so a caller sees exactly what was persisted.
    return this.store.tasks.find((entry) => entry.task_id === request.taskId) ?? task;
  }

  async list(query: TaskListQuery = {}): Promise<TaskListPage> {
    const filtered = query.status
      ? this.store.tasks.filter((task) => task.status === query.status)
      : this.store.tasks;
    const limited =
      query.limit !== undefined ? filtered.slice(0, Math.max(0, query.limit)) : filtered;
    return {
      system_revision: limited.length,
      items: limited,
      has_more: limited.length < filtered.length,
      next_cursor: null,
      total: filtered.length,
    };
  }

  async get(taskId: string): Promise<TaskSnapshot> {
    const task = this.store.tasks.find((entry) => entry.task_id === taskId);
    if (!task) {
      throw new TaskBackendError('NotFound', {
        code: 'TASK_NOT_FOUND',
        message: `no demo task with id ${taskId}`,
      });
    }
    return task;
  }
}
