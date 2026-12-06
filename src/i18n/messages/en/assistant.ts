const assistant = {
  'assistant.eyebrow': 'Aether Assistant',
  'assistant.title': 'Assistant',
  'assistant.description':
    'Describe an outcome. Review the plan, then confirm before anything runs.',
  'assistant.simulationBadge': 'Simulation mode',
  'assistant.coreNotice':
    'Once you confirm the plan, the local Core agent runtime runs it. It does not touch host commands, files or processes.',
  'assistant.simulationNotice':
    'Every step runs as a deterministic simulation. No host command, file or process is touched.',
  'assistant.backend.demo': 'Demo backend',
  'assistant.backend.core': 'Core backend',

  'assistant.composer.aria': 'Assistant request composer',
  'assistant.composer.label': 'What should the Assistant do?',
  'assistant.composer.placeholder':
    'For example: organise my workspace files, summarise my notes, review my open tasks',
  'assistant.composer.submit': 'Plan it',
  'assistant.composer.planning': 'Planning',
  'assistant.composer.toSubmit': 'to plan',
  'assistant.composer.suggestions': 'Try one',
  'assistant.composer.suggestion.files': 'Organise my workspace files',
  'assistant.composer.suggestion.notes': 'Summarise my notes',
  'assistant.composer.suggestion.focus': 'Schedule a focus block',
  'assistant.composer.suggestion.tasks': 'Review my open tasks',

  'assistant.rejection.aria': 'Request refused',
  'assistant.rejection.title': 'I cannot plan that safely',
  'assistant.rejection.empty': 'Please describe what you want the Assistant to do.',
  'assistant.rejection.tooLong': 'That request is too long. Please shorten it.',
  'assistant.rejection.unsafe':
    'That request asks for real system authority. This build only runs simulations, so it was refused rather than reinterpreted.',
  'assistant.rejection.unrecognised':
    'That request does not match something the Assistant can plan yet. Try one of the suggestions.',
  'assistant.rejection.fragment': 'Detected',
  'assistant.rejection.retry': 'Try another request',

  'assistant.plan.aria': 'Execution preview',
  'assistant.plan.title': 'Execution preview',
  'assistant.plan.goal': 'Goal',
  'assistant.plan.scope': 'Scope',
  'assistant.plan.risk': 'Risk',
  'assistant.plan.risk.low': 'Low',
  'assistant.plan.risk.medium': 'Medium',
  'assistant.plan.risk.high': 'High',
  'assistant.plan.steps': 'Steps',
  'assistant.plan.stepInput': 'Input',
  'assistant.plan.stepOutput': 'Expected output',
  'assistant.plan.confirmNotice':
    'Nothing runs until you confirm. You can cancel at any time before confirming.',
  'assistant.plan.confirm': 'Confirm and run',
  'assistant.plan.confirming': 'Creating task',
  'assistant.plan.cancel': 'Cancel',

  'assistant.run.aria': 'Execution progress',
  'assistant.run.title': 'Simulated execution',
  'assistant.run.modeCore': 'Core execution',
  'assistant.run.taskId': 'Task ID',
  'assistant.run.preparing': 'Creating the task through the backend',
  'assistant.run.stepSucceeded': 'Simulated',
  'assistant.run.stepFailed': 'Simulated failure',
  'assistant.run.forceFailure': 'Force a step to fail (demo control)',

  'assistant.result.aria': 'Run result',
  'assistant.result.title': 'Result',
  'assistant.result.completed': 'Simulation completed',
  'assistant.result.failed': 'Simulation failed',
  'assistant.result.goal': 'Goal',
  'assistant.result.finalResult': 'Final result',
  'assistant.result.failureReason': 'Failure reason',
  'assistant.result.timeline': 'Event timeline',
  'assistant.result.taskId': 'Task ID',
  'assistant.result.executionSteps': 'Execution steps',
  'assistant.result.stepsFromBackend': 'Read from the backend journal',
  'assistant.run.pollExhausted':
    'The backend has not reported a result yet. The task may still be running — reopen this task from Tasks to re-read its state.',
  'assistant.result.timelineUnavailable':
    'The backend event journal is not exposed to this view yet.',
  'assistant.result.backendResult': 'Backend result',
  'assistant.result.backendResultUnavailable':
    'Task event and journal APIs are unavailable in this build.',
  'assistant.result.newRequest': 'Start a new request',
  'assistant.delivered.copy': 'Copy',
  'assistant.delivered.retry': 'Retry',
  'assistant.delivered.error': 'The result could not be read',
  'assistant.delivered.empty': 'The run finished, but the Core holds no delivered result for it.',
  'assistant.delivered.loading': 'Reading the delivered result…',
  'assistant.delivered.title': 'Delivered result',

  /* P1-3A-9: what actually happened to the automatic agent run. */
  'assistant.execution.aria': 'Automatic execution',
  'assistant.execution.submitted.title': 'Sent to the agent runtime',
  'assistant.execution.submitted.body':
    'The run was accepted and the Rust runtime owns execution from here. Its result appears in Agents once it completes.',
  'assistant.execution.runCreateFailed.title': 'The task was created, but no run started',
  'assistant.execution.runCreateFailed.body':
    'The agent run could not be created, so nothing will execute. The task is saved and can be reopened from Tasks.',
  'assistant.execution.runSubmitFailed.title': 'The run exists but was not started',
  'assistant.execution.runSubmitFailed.body':
    'The agent run was created but could not be submitted. It is kept so it can be submitted later — no second run was created.',
  'assistant.execution.runSubmitFailed.runId': 'Agent run ID',
  'assistant.execution.demo.title': 'Demo mode — no model was called',
  'assistant.execution.demo.body':
    'The demo backend owns this task. Nothing was sent to an AI model and any completion you see is simulated.',
  'assistant.result.openTasks': 'Open Tasks',

  'assistant.state.empty.title': 'No request yet',
  'assistant.state.empty.body':
    'Describe an outcome above. You will see the plan before anything runs.',
  'assistant.state.loading': 'Working',
  'assistant.state.error': 'Something went wrong',
  'assistant.state.cancelled.title': 'Cancelled',
  'assistant.state.cancelled.body':
    'The plan was discarded and nothing was executed.',
  'assistant.state.backendError': 'Backend error',

  'assistant.history.aria': 'Recent requests',
  'assistant.history.title': 'Recent requests',
  'assistant.history.empty': 'Requests you plan will appear here.',
} as const;

export type AssistantMessages = typeof assistant;
export default assistant;
