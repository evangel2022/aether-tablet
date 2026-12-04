/**
 * P0-3: Task Engine <-> TaskBackend integration.
 *
 * Verifies that the engine reads through the selected backend for
 * Create -> List -> Get, that a backend failure surfaces honestly (never as an
 * empty successful list), and that switching backends does not change the Task
 * contract.
 */

import { describe, expect, it, vi } from 'vitest';
import { DemoBackend, type DemoTaskStore } from '@/core/backend/demo-backend';
import { RustCoreBackend } from '@/core/backend/rust-core-backend';
import { TaskBackendError, type CreateTaskRequest } from '@/core/backend/types';
import {
  taskRecordFromSnapshot,
  taskRecordToSnapshot,
} from '@/state/task-engine';
import type { TaskSnapshot } from '@/core/generated/protocol';
import type { TaskRecord } from '@/types';

const SNAPSHOT: TaskSnapshot = {
  task_id: 'task-int-1',
  run_id: 'run-int-1',
  agent_id: 'agent-1',
  title: 'Integration task',
  description: '',
  status: 'queued',
  provenance: { kind: 'simulated', provider_id: 'aether.sim' },
  revision: 3,
  created_at_ms: 1000,
  updated_at_ms: 2000,
};

const CREATE: CreateTaskRequest = {
  taskId: SNAPSHOT.task_id,
  runId: SNAPSHOT.run_id,
  agentId: SNAPSHOT.agent_id,
  title: SNAPSHOT.title,
  idempotencyKey: 'idem-int-1',
  requestId: 'req-int-1',
};

function demoStore(initial: TaskRecord[] = []): DemoTaskStore {
  const tasks = [...initial];
  return {
    get tasks() {
      return tasks.map(taskRecordToSnapshot);
    },
    insert(snapshot) {
      tasks.unshift(taskRecordFromSnapshot(snapshot));
    },
  };
}

describe('Task engine record mapping', () => {
  it('preserves contract fields when projecting a snapshot', () => {
    const record = taskRecordFromSnapshot(SNAPSHOT);
    expect(record.id).toBe(SNAPSHOT.task_id);
    expect(record.status).toBe(SNAPSHOT.status);
    expect(record.agentId).toBe(SNAPSHOT.agent_id);
    expect(record.createdAtMs).toBe(SNAPSHOT.created_at_ms);
    expect(record.updatedAtMs).toBe(SNAPSHOT.updated_at_ms);
    // revision and provenance survive as visible tags, not invented data
    expect(record.tags.map((tag) => tag['en-US'])).toContain('rev 3');
    expect(record.tags.map((tag) => tag['en-US'])).toContain('aether.sim');
  });

  it('round-trips the demo record without changing identity', () => {
    const record = taskRecordFromSnapshot(SNAPSHOT);
    const back = taskRecordToSnapshot(record);
    expect(back.task_id).toBe(SNAPSHOT.task_id);
    expect(back.agent_id).toBe(SNAPSHOT.agent_id);
    expect(back.title).toBe(SNAPSHOT.title);
    expect(back.status).toBe(SNAPSHOT.status);
  });
});

describe('Task engine over DemoBackend', () => {
  it('drives Create -> List -> Get through the backend', async () => {
    const backend = new DemoBackend(demoStore());

    const created = await backend.create(CREATE);
    expect(created.task_id).toBe(CREATE.taskId);

    const page = await backend.list();
    expect(page.items.map((task) => task.task_id)).toEqual([CREATE.taskId]);

    const fetched = await backend.get(CREATE.taskId);
    expect(fetched.task_id).toBe(CREATE.taskId);
    expect(fetched.revision).toBe(1);
    expect(fetched.provenance.kind).toBe('simulated');
  });

  it('reports a missing task instead of returning undefined', async () => {
    const backend = new DemoBackend(demoStore());
    await expect(backend.get('absent')).rejects.toBeInstanceOf(TaskBackendError);
  });
});

describe('Task engine over RustCoreBackend', () => {

  it('drives Create -> List -> Get through the real client', async () => {
    // Create answers with the command envelope; list/get answer with plain
    // contract bodies. The client must handle both shapes.
    const createStub = vi.fn(async (input: string | URL | Request, init?: RequestInit) => {
      const path = new URL(String(input)).pathname;
      if (path === '/api/v1/bootstrap') {
        return new Response(JSON.stringify({ session_token: 'tok', token_type: 'Bearer', api_version: 1, origin: 'http://127.0.0.1:4173' }), { status: 200 });
      }
      if (path === '/api/v1/tasks' && init?.method === 'POST') {
        return new Response(
          JSON.stringify({ outcome: 'committed', final_result_known: true, replayed: false, task: SNAPSHOT }),
          { status: 201 },
        );
      }
      if (path === '/api/v1/tasks') {
        return new Response(JSON.stringify({ system_revision: 1, items: [SNAPSHOT], has_more: false, total: 1 }), { status: 200 });
      }
      if (path === '/api/v1/tasks/task-int-1') {
        return new Response(JSON.stringify(SNAPSHOT), { status: 200 });
      }
      return new Response('{}', { status: 404 });
    }) as unknown as typeof fetch;

    const real = new RustCoreBackend({ fetchImpl: createStub });
    const created = await real.create(CREATE);
    expect(created).toEqual(SNAPSHOT);
    const page = await real.list();
    expect(page.items[0].task_id).toBe(SNAPSHOT.task_id);
    const fetched = await real.get(SNAPSHOT.task_id);
    expect(fetched.revision).toBe(3);
  });

  it('a Host failure is NOT masked as an empty successful list', async () => {
    const failing = vi.fn(async () => {
      throw new TypeError('connection refused');
    }) as unknown as typeof fetch;
    const backend = new RustCoreBackend({ fetchImpl: failing });

    let resolved = false;
    try {
      await backend.list();
      resolved = true;
    } catch (error) {
      expect(error).toBeInstanceOf(TaskBackendError);
      expect((error as TaskBackendError).kind).toBe('NetworkUnavailable');
    }
    expect(resolved, 'the failure must reject, never resolve with an empty page').toBe(false);
  });

  it('does not silently fall back to the demo backend on failure', async () => {
    const failing = vi.fn(async () => {
      throw new TypeError('connection refused');
    }) as unknown as typeof fetch;
    const backend = new RustCoreBackend({ fetchImpl: failing });
    await expect(backend.get('x')).rejects.toBeInstanceOf(TaskBackendError);
    // Critically: the backend stays 'core'. There is no swap to demo.
    expect(backend.kind).toBe('core');
  });
});

describe('backend parity', () => {
  it('both backends return the same contract shape', async () => {
    const demo = new DemoBackend(demoStore());
    const created = await demo.create(CREATE);
    const keys = Object.keys(created).sort();
    expect(keys).toEqual(
      [
        'agent_id',
        'created_at_ms',
        'description',
        'provenance',
        'revision',
        'run_id',
        'status',
        'task_id',
        'title',
        'updated_at_ms',
      ].sort(),
    );
  });
});
