const tasks = {
  'tasks.title': 'Tasks',
  'tasks.eyebrow': 'Work in motion',
  'tasks.description':
    'Everything the agents are moving forward — plans, progress and reviews. Tasks created by the Command Center simulation appear here automatically.',
  'tasks.newPlan': 'New plan',
  'tasks.simulatedPlan': 'Simulated plan',
  'tasks.demoNote':
    'Demo data · “Simulated plan” tasks are assembled locally by the Command Center simulation, not by a model.',
  'tasks.demoNote.simulated.one': ' {count} simulated plan in this list.',
  'tasks.demoNote.simulated.other': ' {count} simulated plans in this list.',

  'tasks.embeddedSummary': '{tasks} · {active} in progress · {completed} completed',
  'tasks.count.one': '{count} task',
  'tasks.count.other': '{count} tasks',
  'tasks.summary.search': '{tasks} matching “{query}”',
  'tasks.summary.searchInFilter': '{tasks} matching “{query}” · {filter}',
  'tasks.summary.filtered': '{filtered} of {total} tasks · {filter}',
  'tasks.summary.refreshFailed': 'Refresh failed',
  'tasks.summary.all':
    '{tasks} · {active} in progress · {completed} completed',

  'tasks.search.placeholder': 'Search tasks, agents, tags',
  'tasks.search.aria': 'Search tasks',
  'tasks.filter.aria': 'Filter tasks by status',

  'tasks.empty.searchTitle': 'No tasks match your search',
  'tasks.empty.title': 'No tasks yet',
  'tasks.empty.filteredTitle.in_progress': 'No tasks in progress',
  'tasks.empty.filteredTitle.queued': 'No queued tasks',
  'tasks.empty.filteredTitle.review': 'Nothing awaiting review',
  'tasks.empty.filteredTitle.completed': 'No completed tasks',
  'tasks.empty.filteredTitle.cancelled': 'No cancelled tasks',
  'tasks.empty.filteredTitle.failed': 'No failed tasks',
  'tasks.empty.filteredTitle.running': 'No running tasks',
  'tasks.empty.searchDescription':
    'Nothing matches “{query}”. Try a different keyword, or clear the filters to see everything.',
  'tasks.empty.searchDescriptionFiltered':
    'Nothing matches “{query}” in this view. Try a different keyword, or clear the filters to see everything.',
  'tasks.empty.description':
    'New work will appear here. Plans created in the Command Center show up automatically as simulated tasks.',

  'tasks.row.updated': 'Updated {time}',
  'tasks.progressLabel': '{title} progress',

  'tasks.step.done': 'Done',
  'tasks.step.active': 'In progress',
  'tasks.step.pending': 'Pending',

  'tasks.detail.eyebrow': 'Task details · demo',
  'tasks.detail.fallbackTitle': 'Task',
  'tasks.detail.progress': 'Progress',
  'tasks.detail.simulatedNote':
    'This plan was created locally by the Command Center demo — assembled from static templates by the UI simulation layer, not by a model. No network calls were made.',
  'tasks.detail.planTimeline': 'Plan timeline',
  'tasks.detail.stepsComplete': '{done}/{total} complete',
  'tasks.detail.output': 'Output',
  'tasks.detail.details': 'Details',
  'tasks.detail.origin': 'Origin',
  'tasks.detail.agent': 'Agent',
  'tasks.detail.created': 'Created',
  'tasks.detail.updated': 'Updated',
  'tasks.detail.due': 'Due',
  'tasks.detail.tags': 'Tags',
  'tasks.detail.roleSuffix': '{role} · simulated',
  'tasks.origin.demo': 'Demo library',
  'tasks.origin.demoTask': 'Demo library task',
  'tasks.detail.demoNote':
    'Demo data · tasks are static samples and simulated plans are generated locally in the browser. No agent was executed.',
  'tasks.detail.footerNote': 'Simulated locally · nothing was sent anywhere.',

  /* CP1-B — task creation, demo execution, reset */
  'tasks.create.action': 'New task',
  'tasks.create.title': 'Create a demo task',
  'tasks.create.description':
    'This creates a simulated task in the browser. No agent is actually executed.',
  'tasks.create.field.title': 'Task title',
  'tasks.create.field.titlePlaceholder': 'Summarise a research brief',
  'tasks.create.field.description': 'Description',
  'tasks.create.field.descriptionPlaceholder': 'What should the demo agent do?',
  'tasks.create.field.agent': 'Demo agent',
  'tasks.create.field.agentPlaceholder': 'Select a demo agent',
  'tasks.create.field.scenario': 'Demo outcome',
  'tasks.create.scenario.success': 'Success',
  'tasks.create.scenario.failure': 'Failure',
  'tasks.create.scenario.timeout': 'Timeout',
  'tasks.create.scenario.hint':
    'The outcome is deterministic: it is chosen here, never randomised.',
  'tasks.create.submit': 'Create task',
  'tasks.create.submitting': 'Creating…',
  'tasks.create.cancel': 'Cancel',
  'tasks.create.error.titleRequired': 'Enter a task title.',
  'tasks.create.error.titleTooLong': 'Keep the title under 120 characters.',
  'tasks.create.error.agentRequired': 'Select a demo agent.',
  'tasks.create.error.agentInvalid': 'That agent is not part of the demo set.',
  'tasks.create.error.duplicate': 'This task is already being created.',
  'tasks.create.success': 'Task created.',
  'tasks.start.action': 'Start',
  'tasks.start.running': 'Starting…',
  'tasks.cancel.action': 'Cancel task',
  'tasks.retry.action': 'Run again',
  'tasks.events.title': 'Demo execution events',
  'tasks.events.empty': 'No demo execution yet.',
  'tasks.events.queued': 'Task queued.',
  'tasks.events.running': 'Demo agent started working.',
  'tasks.events.review': 'Demo work finished and is ready for review.',
  'tasks.events.completed': 'Demo task completed.',
  'tasks.events.failed': 'Demo task failed.',
  'tasks.events.cancelled': 'Demo task cancelled by the user.',
  'tasks.events.timeout': 'Demo execution timed out.',
  'tasks.reason.failed': 'Deterministic failure fixture.',
  'tasks.reason.timeout': 'Demo execution exceeded its simulated budget.',
  'tasks.reset.title': 'Reset demo',
  'tasks.reset.description':
    'Clears demo tasks and notifications and restores the default dataset.',
  'tasks.reset.confirm': 'Reset demo data',
  'tasks.reset.done': 'Demo data reset.',
  'tasks.empty.noTasksTitle': 'No demo tasks yet',
  'tasks.empty.noTasksBody': 'Create your first demo task to see the lifecycle.',
  'tasks.events.history.title': 'Execution history',
  'tasks.events.history.empty': 'No demo execution events yet.',
  'tasks.events.history.emptyHint': 'Start this task to record a demo execution.',
  'tasks.events.history.count': '{count} events',
  'tasks.events.history.kindStatus': 'Status',
  'tasks.events.history.kindLog': 'Event',
  'tasks.events.history.reason': 'Reason: {reason}',

    // P1-2E-B2-6: recovery projection. Read-only wording on purpose -- this
    // build shows state, it does not decide anything.
    'tasks.recovery.section.title': 'Agent runs needing attention',
    'tasks.recovery.section.description':
      'Live recovery state read from the Host. A run marked as needing a decision ended in a state the Core could not resolve.',
    'tasks.recovery.section.refresh': 'Refresh',
    'tasks.recovery.section.loading': 'Reading agent runs...',
    'tasks.recovery.section.empty': 'No agent runs to show for the current tasks.',

    'tasks.recovery.title': 'Recovery',
    'tasks.recovery.state.outcomeUnknown': 'Needs a decision',
    'tasks.recovery.state.retryAuthorized': 'Retry authorized',
    'tasks.recovery.state.unrecognized': 'Unrecognized state',
    'tasks.recovery.state.none': 'No recovery pending',
    'tasks.recovery.explain.outcomeUnknown':
      'The Core could not establish whether this run finished. Nothing will retry it automatically; a person has to decide what happened.',
    'tasks.recovery.explain.retryAuthorized':
      'A person authorized a retry. This records the authorization only: the run is not restarted automatically.',
    'tasks.recovery.explain.unrecognized':
      'This run carries a recovery state this build does not understand. It is shown as-is rather than treated as clear.',
    'tasks.recovery.explain.none': 'No recovery decision is pending for this run.',
    'tasks.recovery.field.status': 'Status',
    'tasks.recovery.field.revision': 'Revision',
    'tasks.recovery.field.attempt': 'Attempt',
    'tasks.recovery.field.attemptNone': 'none',
    'tasks.recovery.field.recoveryState': 'Recovery state',
    'tasks.recovery.field.recoveryStateNone': 'none',
    'tasks.recovery.field.failureCode': 'Failure code',
    'tasks.recovery.readOnlyNote':
      'Read-only view. Deciding what to do with an unresolved run is not available in this build.',
} as const;

export type TasksMessages = typeof tasks;
export default tasks;
