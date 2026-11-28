/**
 * P1-2E-D1-FIX: unknown agent resilience.
 *
 * A task created by a real Host carries whatever `agent_id` the Host assigned,
 * which need not be one of this app's static agents. Before the fix, `getAgent`
 * claimed to return `Agent` while returning `undefined`, and the first component
 * to read `.name` crashed the whole React tree.
 *
 * These tests pin the contract: lookups are honest, unknown ids survive intact,
 * and the avatar renders without an agent.
 */

import { describe, expect, it } from 'vitest';
import { render, screen } from '@testing-library/react';
import {
  AGENTS,
  AGENT_BY_ID,
  getAgent,
} from '@/data/agents';
import { AgentAvatar } from '@/components/common/AgentAvatar';
import { I18nProvider } from '@/i18n/I18nProvider';
import { SettingsProvider } from '@/state/settings';
import type { Agent, AgentId } from '@/types';

/** A task id taken from the real Host fixture that triggered the crash. */
const UNKNOWN_AGENT_ID = 'b26u-agent';

/** AgentAvatar reads translations, which sit under the settings locale. */
function wrapper({ children }: { children: React.ReactNode }) {
  return (
    <SettingsProvider>
      <I18nProvider>{children}</I18nProvider>
    </SettingsProvider>
  );
}

describe('getAgent — known agents', () => {
  it('returns the research agent', () => {
    const agent = getAgent('research');
    expect(agent).toBeDefined();
    expect(agent?.id).toBe('research');
    expect(agent?.name['en-US']).toBe('Research Agent');
  });

  it('returns the coding agent', () => {
    const agent = getAgent('coding');
    expect(agent).toBeDefined();
    expect(agent?.id).toBe('coding');
  });

  it('returns the writing agent', () => {
    const agent = getAgent('writing');
    expect(agent).toBeDefined();
    expect(agent?.id).toBe('writing');
  });

  it('returns the same object as the registry', () => {
    for (const id of ['research', 'coding', 'writing'] as AgentId[]) {
      expect(getAgent(id)).toBe(AGENT_BY_ID[id]);
    }
  });
});

describe('getAgent — unknown agents', () => {
  it('returns undefined for the real Host id b26u-agent', () => {
    expect(getAgent(UNKNOWN_AGENT_ID)).toBeUndefined();
  });

  it('returns undefined for an empty id', () => {
    expect(getAgent('')).toBeUndefined();
  });

  it('returns undefined for other unknown ids', () => {
    expect(getAgent('nonexistent')).toBeUndefined();
    expect(getAgent('RESEARCH')).toBeUndefined(); // case-sensitive
    expect(getAgent(' research ')).toBeUndefined(); // no trimming
  });

  it('does not treat inherited Object keys as agents', () => {
    // `AGENT_BY_ID['constructor']` would be truthy on a plain lookup.
    expect(getAgent('constructor')).toBeUndefined();
    expect(getAgent('toString')).toBeUndefined();
    expect(getAgent('__proto__')).toBeUndefined();
  });
});

describe('getAgent — id preservation', () => {
  it('never rewrites the caller id, so the raw value stays available', () => {
    // The lookup does not mutate anything; callers keep `task.agentId` verbatim.
    const id = UNKNOWN_AGENT_ID;
    getAgent(id);
    expect(id).toBe('b26u-agent');
  });

  it('exposes exactly the three static agents', () => {
    expect(AGENTS).toHaveLength(3);
    expect(AGENTS.map((a) => a.id).sort()).toEqual(['coding', 'research', 'writing']);
  });
});

describe('AgentAvatar — missing agent', () => {
  it('renders without throwing when agent is undefined', () => {
    expect(() =>
      render(<AgentAvatar agent={undefined} size="sm" />, { wrapper }),
    ).not.toThrow();
  });

  it('marks the placeholder so it is distinguishable from a real agent', () => {
    const { container } = render(<AgentAvatar agent={undefined} size="md" />, { wrapper });
    expect(container.querySelector('[data-unknown-agent="true"]')).not.toBeNull();
  });

  it('does not invent a status dot for an unknown agent', () => {
    const { container } = render(
      <AgentAvatar agent={undefined} size="md" showStatus />,
      { wrapper },
    );
    expect(container.querySelector('[aria-label]')).toBeNull();
  });

  it('still renders known agents unchanged', () => {
    const agent = getAgent('research') as Agent;
    const { container } = render(<AgentAvatar agent={agent} size="md" showStatus />, { wrapper });
    expect(container.querySelector('[data-unknown-agent="true"]')).toBeNull();
    // The real avatar paints a status dot with an aria-label.
    expect(container.querySelector('[aria-label]')).not.toBeNull();
  });
});

describe('rendering a task list mixing known and unknown agents', () => {
  it('renders both kinds without a runtime error', () => {
    // Mirrors what RecentTasks/TaskRow do per task.
    const ids = ['research', UNKNOWN_AGENT_ID, 'coding'];
    const { container } = render(
      <ul>
        {ids.map((id) => {
          const agent = getAgent(id);
          return (
            <li key={id} data-agent={id}>
              <AgentAvatar agent={agent} size="sm" />
              <span>{agent ? agent.name['en-US'] : `unknown:${id}`}</span>
            </li>
          );
        })}
      </ul>,
      { wrapper },
    );
    expect(screen.getByText('Research Agent')).toBeTruthy();
    expect(screen.getByText(`unknown:${UNKNOWN_AGENT_ID}`)).toBeTruthy();
    // Only the one unknown entry gets a placeholder avatar.
    expect(container.querySelectorAll('[data-unknown-agent="true"]')).toHaveLength(1);
  });

  it('survives a list containing only unknown agents', () => {
    const { container } = render(
      <ul>
        {['b26u-agent', 'other-agent'].map((id) => (
          <li key={id}>
            <AgentAvatar agent={getAgent(id)} size="sm" />
          </li>
        ))}
      </ul>,
      { wrapper },
    );
    expect(container.querySelectorAll('[data-unknown-agent="true"]')).toHaveLength(2);
  });
});
