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
  const { tasks, appendTask } = useTaskEngineBridge();
  return (
    <DemoDataProvider tasks={tasks} appendTask={appendTask}>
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
  return { tasks: engine.tasks, appendTask };
}
