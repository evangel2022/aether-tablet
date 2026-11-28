import { useCallback, type ReactNode } from 'react';
import { DemoDataProvider } from '@/state/demo-data';
import { useTaskEngine } from '@/state/task-engine';
import type { TaskRecord } from '@/types';

/**
 * Connects the authoritative TaskEngine to DemoDataProvider.
 *
 * DemoData receives a read-only task view plus an append callback; it never
 * keeps its own task copy. This is the single seam between the two providers.
 */
export function DemoDataBridge({ children }: { children: ReactNode }) {
  const { tasks, appendTask, backendKind, createHostTask } = useTaskEngineBridge();
  return (
    <DemoDataProvider
      tasks={tasks}
      appendTask={appendTask}
      backendKind={backendKind}
      createHostTask={createHostTask}
    >
      {children}
    </DemoDataProvider>
  );
}

function useTaskEngineBridge() {
  const engine = useTaskEngine();
  const appendTask = useCallback(
    (task: TaskRecord) => engine.appendTask(task),
    [engine],
  );
  // P0-7.3: the Command Center submits real Tasks through the same engine path
  // the Assistant uses, so a confirmed plan becomes a Host Task in core mode.
  const createHostTask = useCallback(
    async (input: { title: string; description: string }): Promise<boolean> => {
      const created = await engine.createTaskViaBackend({
        title: input.title,
        description: input.description,
        agentId: 'research',
        scenario: 'success',
      });
      if (!created.ok) return false;
      // Deliberately NO `refresh()` here.
      //
      // `createTaskViaBackend` has already committed the new record into engine
      // state, which is exactly what the Task list renders. A `list()` re-read
      // at this point would be *worse*: the Host returns Tasks oldest-first in a
      // bounded page, so once the database is larger than one page the newly
      // created Task is not on page 1 and refreshing would replace the visible
      // list with a page that cannot contain it.
      //
      // What the row does need is reconciliation: it currently holds the
      // `queued` snapshot the Host returned at creation, while the Core
      // scheduler is already advancing the Task. Follow it to a terminal status
      // so the list shows the real outcome rather than a frozen `queued`.
      void engine.followTaskToTerminal(created.task.id).catch(() => undefined);
      return true;
    },
    [engine],
  );
  return {
    tasks: engine.tasks,
    appendTask,
    backendKind: engine.backendKind,
    createHostTask,
  };
}
