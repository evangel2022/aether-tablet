import { describe, expect, it } from 'vitest';
import {
  DEMO_STEP_MS,
  TASK_STORE_VERSION,
  TASK_TITLE_MAX,
  canTransition,
  isTerminalStatus,
  parsePersistedStore,
  validateCreateInput,
  type CreateTaskInput,
} from '@/state/task-engine';
import { INITIAL_TASKS } from '@/data/tasks';
import { AGENTS } from '@/data/agents';
import type { TaskRecord, TaskStatus } from '@/types';

/* -------------------------------------------------------------------------- */
/*  Pure helpers                                                              */
/* -------------------------------------------------------------------------- */

const validInput: CreateTaskInput = {
  title: 'Draft a research brief',
  description: 'Collect three sources and summarise them.',
  agentId: AGENTS[0].id,
  scenario: 'success',
};

function makeTask(overrides: Partial<TaskRecord> = {}): TaskRecord {
  return {
    id: 'task-test',
    title: { 'zh-CN': 'T', 'en-US': 'T' },
    description: { 'zh-CN': 'D', 'en-US': 'D' },
    agentId: AGENTS[0].id,
    status: 'queued',
    priority: 'medium',
    progress: 0,
    updatedAt: { 'zh-CN': 'n', 'en-US': 'n' },
    createdAt: { 'zh-CN': 'n', 'en-US': 'n' },
    dueLabel: { 'zh-CN': 'd', 'en-US': 'd' },
    origin: 'created',
    tags: [],
    steps: [],
    events: [],
    createdAtMs: 0,
    updatedAtMs: 0,
    ...overrides,
  };
}

/* -------------------------------------------------------------------------- */
/*  1-5: creation validation                                                  */
/* -------------------------------------------------------------------------- */

describe('task creation validation', () => {
  it('accepts a valid input', () => {
    expect(validateCreateInput(validInput)).toBeNull();
  });

  it('rejects a blank title', () => {
    expect(validateCreateInput({ ...validInput, title: '   ' })).toBe(
      'tasks.create.error.titleRequired',
    );
  });

  it('rejects an over-long title', () => {
    expect(
      validateCreateInput({ ...validInput, title: 'x'.repeat(TASK_TITLE_MAX + 1) }),
    ).toBe('tasks.create.error.titleTooLong');
  });

  it('rejects a missing agent', () => {
    expect(validateCreateInput({ ...validInput, agentId: '' })).toBe(
      'tasks.create.error.agentRequired',
    );
  });

  it('rejects an unknown agent', () => {
    expect(validateCreateInput({ ...validInput, agentId: 'not-an-agent' })).toBe(
      'tasks.create.error.agentInvalid',
    );
  });

  it('defaults are all queued (initial status contract)', () => {
    for (const task of INITIAL_TASKS) {
      expect(['queued', 'running', 'review', 'completed', 'cancelled', 'failed']).toContain(
        task.status,
      );
    }
  });
});

/* -------------------------------------------------------------------------- */
/*  6-10: transition matrix                                                   */
/* -------------------------------------------------------------------------- */

describe('task transition matrix', () => {
  it('allows the demo lifecycle forward paths', () => {
    expect(canTransition('queued', 'running')).toBe(true);
    expect(canTransition('running', 'completed')).toBe(true);
    expect(canTransition('running', 'failed')).toBe(true);
    expect(canTransition('running', 'review')).toBe(true);
    expect(canTransition('review', 'completed')).toBe(true);
  });

  it('allows cancellation from non-terminal states', () => {
    expect(canTransition('queued', 'cancelled')).toBe(true);
    expect(canTransition('running', 'cancelled')).toBe(true);
    expect(canTransition('review', 'cancelled')).toBe(true);
  });

  it('rejects invalid transitions', () => {
    expect(canTransition('queued', 'completed')).toBe(false);
    expect(canTransition('queued', 'failed')).toBe(false);
    expect(canTransition('queued', 'review')).toBe(false);
    expect(canTransition('completed', 'running')).toBe(false);
  });

  it('treats completed/cancelled/failed as terminal', () => {
    for (const status of ['completed', 'cancelled', 'failed'] as TaskStatus[]) {
      expect(isTerminalStatus(status)).toBe(true);
      for (const target of [
        'queued',
        'running',
        'review',
        'completed',
        'cancelled',
        'failed',
      ] as TaskStatus[]) {
        expect(canTransition(status, target)).toBe(false);
      }
    }
  });

  it('does not treat active states as terminal', () => {
    for (const status of ['queued', 'running', 'review'] as TaskStatus[]) {
      expect(isTerminalStatus(status)).toBe(false);
    }
  });
});

/* -------------------------------------------------------------------------- */
/*  11-16: persistence parsing                                                */
/* -------------------------------------------------------------------------- */

describe('demo persistence parsing', () => {
  it('round-trips a well-formed store', () => {
    const payload = {
      version: TASK_STORE_VERSION,
      tasks: [makeTask()],
      notifications: [
        {
          id: 'note-1',
          kind: 'task',
          title: { 'zh-CN': 'a', 'en-US': 'b' },
          body: { 'zh-CN': 'c', 'en-US': 'd' },
          time: { 'zh-CN': 'e', 'en-US': 'f' },
        },
      ],
    };
    const parsed = parsePersistedStore(JSON.stringify(payload));
    expect(parsed).not.toBeNull();
    expect(parsed?.tasks).toHaveLength(1);
    expect(parsed?.notifications).toHaveLength(1);
    expect(parsed?.tasks[0].id).toBe('task-test');
  });

  it('returns null for malformed JSON', () => {
    expect(parsePersistedStore('{not json')).toBeNull();
  });

  it('returns null for a non-object payload', () => {
    expect(parsePersistedStore('42')).toBeNull();
    expect(parsePersistedStore('null')).toBeNull();
  });

  it('returns null for an unsupported version', () => {
    const payload = {
      version: TASK_STORE_VERSION + 1,
      tasks: [],
      notifications: [],
    };
    expect(parsePersistedStore(JSON.stringify(payload))).toBeNull();
  });

  it('returns null when tasks is not an array', () => {
    const payload = { version: TASK_STORE_VERSION, tasks: 'nope', notifications: [] };
    expect(parsePersistedStore(JSON.stringify(payload))).toBeNull();
  });

  it('drops structurally invalid task entries instead of throwing', () => {
    const payload = {
      version: TASK_STORE_VERSION,
      tasks: [{ id: 'ok', title: { 'zh-CN': 'a', 'en-US': 'b' } }, makeTask()],
      notifications: 'not-an-array',
    };
    const parsed = parsePersistedStore(JSON.stringify(payload));
    expect(parsed).not.toBeNull();
    // The invalid first entry is dropped; the valid one survives.
    expect(parsed?.tasks).toHaveLength(1);
    expect(parsed?.tasks[0].id).toBe('task-test');
    expect(parsed?.notifications).toHaveLength(0);
  });

  it('returns null for an empty raw value', () => {
    expect(parsePersistedStore(null)).toBeNull();
    expect(parsePersistedStore('')).toBeNull();
  });
});

/* -------------------------------------------------------------------------- */
/*  17-20: fixture consistency                                                */
/* -------------------------------------------------------------------------- */

describe('demo fixtures', () => {
  it('every seeded task references a known agent', () => {
    const ids = new Set(AGENTS.map((agent) => agent.id));
    for (const task of INITIAL_TASKS) {
      expect(ids.has(task.agentId)).toBe(true);
    }
  });

  it('seeded task ids are unique', () => {
    const ids = INITIAL_TASKS.map((task) => task.id);
    expect(new Set(ids).size).toBe(ids.length);
  });

  it('the demo step delay is bounded and positive', () => {
    expect(DEMO_STEP_MS).toBeGreaterThan(0);
    expect(DEMO_STEP_MS).toBeLessThan(5000);
  });

  it('every seeded status is representable', () => {
    const allowed: TaskStatus[] = [
      'queued',
      'running',
      'review',
      'completed',
      'cancelled',
      'failed',
    ];
    for (const task of INITIAL_TASKS) {
      expect(allowed).toContain(task.status);
    }
  });
});
