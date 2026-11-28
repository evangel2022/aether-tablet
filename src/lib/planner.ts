/**
 * P0-5 Planner — deterministic, offline task planning for the Assistant.
 *
 * Scope and safety
 * ----------------
 * P0-5 ships a *deterministic* planner: no LLM, no agent runtime, no host
 * execution. It maps a natural-language request onto one of a small closed set
 * of reviewed intents and produces a structured, inspectable plan.
 *
 * The critical property is that this module can only ever produce intents whose
 * steps are **simulated**. It has no capability to shell out, touch the
 * filesystem, spawn processes or talk to a network. A request that does not
 * match a reviewed intent is refused rather than improvised — there is
 * deliberately no "best effort" fallback that would invent host operations.
 *
 * Everything here is pure: same input → same plan, no clock, no randomness.
 */

/** Reviewed intent families. Adding one requires a matching step template. */
export type PlanIntent =
  | 'organize-files'
  | 'summarize-notes'
  | 'schedule-focus'
  | 'review-tasks';

/** How much the request implies touching. Drives the confirmation UI. */
export type PlanRisk = 'low' | 'medium' | 'high';

/** One plan step. Inputs/outputs are shown to the user before confirming. */
export interface PlanStep {
  readonly id: string;
  readonly title: string;
  readonly detail: string;
  readonly input: string;
  readonly expectedOutput: string;
}

/** A fully-formed, confirmable plan. */
export interface Plan {
  readonly intent: PlanIntent;
  readonly title: string;
  readonly goal: string;
  readonly steps: readonly PlanStep[];
  readonly risk: PlanRisk;
  /** Always true in P0-5: nothing runs without an explicit confirmation. */
  readonly requiresConfirmation: true;
  /** Human-readable scope of what the plan touches. */
  readonly scope: string;
  /** True because every P0-5 step is a deterministic simulation. */
  readonly simulated: true;
}

/** Why a request could not become a plan. */
export type PlanRejectionReason =
  | 'empty'
  | 'too-long'
  | 'unsafe-instruction'
  | 'unrecognised';

export interface PlanRejection {
  readonly ok: false;
  readonly reason: PlanRejectionReason;
  /** Which intent, if any, was matched before the request was refused. */
  readonly intent?: PlanIntent;
  /** Offending fragment for `unsafe-instruction`, for the UI to quote back. */
  readonly fragment?: string;
}

export interface PlanSuccess {
  readonly ok: true;
  readonly plan: Plan;
}

export type PlanResult = PlanSuccess | PlanRejection;

/** Requests longer than this are refused rather than silently truncated. */
export const PLAN_PROMPT_MAX = 2000;

/**
 * Patterns that ask for real host authority. Matched case-insensitively against
 * the raw request. P0-5 has no host execution capability at all, so a request
 * shaped like one is refused with an explicit reason instead of being planned
 * as something safer that the user did not ask for.
 */
const UNSAFE_PATTERNS: readonly { readonly pattern: RegExp; readonly label: string }[] = [
  { pattern: /\brm\s+-rf\b/i, label: 'rm -rf' },
  { pattern: /\bformat\s+[a-z]:/i, label: 'format <drive>' },
  { pattern: /\bdel\s+\/[sfq]\b/i, label: 'del /s' },
  { pattern: /\b(shutdown|reboot|poweroff)\b/i, label: 'shutdown' },
  { pattern: /\b(powershell|pwsh)\b/i, label: 'powershell' },
  { pattern: /\bcmd(\.exe)?\s+\/c\b/i, label: 'cmd /c' },
  { pattern: /\b(exec|spawn|system)\s*\(/i, label: 'exec()' },
  { pattern: /\bcurl\b|\bwget\b/i, label: 'curl/wget' },
  { pattern: /\b(apikey|api[_-]?\s?key|password|passwd|secret|token)\b/i, label: 'credential' },
];

/**
 * Intent classifiers, evaluated in order.
 *
 * Each entry requires at least one *positive* keyword match. Ordering is fixed
 * so the planner is deterministic; the first match wins.
 */
const INTENT_RULES: readonly {
  readonly intent: PlanIntent;
  readonly keywords: readonly RegExp[];
}[] = [
  {
    intent: 'organize-files',
    keywords: [/\borgani[sz]e\b/i, /\bclean ?up\b/i, /\btidy\b/i, /整理|清整|清理/],
  },
  {
    intent: 'summarize-notes',
    keywords: [/\bsummari[sz]e\b/i, /\bsummary\b/i, /总结|摘要|归纳/],
  },
  {
    intent: 'schedule-focus',
    keywords: [/\bschedul/i, /\bfocus\b/i, /\btime ?block\b/i, /专注|日程|安排时间/],
  },
  {
    intent: 'review-tasks',
    keywords: [/\breview\b/i, /\bprioriti[sz]e\b/i, /\btasks?\b/i, /任务|待办|复盘/],
  },
];

/**
 * Step templates per intent.
 *
 * Every step is phrased as a *simulation*: the wording never claims a real host
 * effect, and no template mentions executing a command.
 */
const STEP_TEMPLATES: Record<PlanIntent, readonly PlanStep[]> = {
  'organize-files': [
    {
      id: 'scan',
      title: 'Scan workspace listing',
      detail: 'Enumerate the workspace entries the Assistant already knows about.',
      input: 'Current workspace snapshot',
      expectedOutput: 'Count of entries grouped by kind',
    },
    {
      id: 'classify',
      title: 'Classify entries',
      detail: 'Assign each entry a proposed category. No file is read or moved.',
      input: 'Grouped entry list',
      expectedOutput: 'Proposed category per entry',
    },
    {
      id: 'propose',
      title: 'Produce move proposal',
      detail: 'Describe the moves that *would* happen. Nothing is written.',
      input: 'Categorised entries',
      expectedOutput: 'A proposal the user can approve or discard',
    },
  ],
  'summarize-notes': [
    {
      id: 'gather',
      title: 'Gather note titles',
      detail: 'Collect the note metadata already available to the Assistant.',
      input: 'Note index',
      expectedOutput: 'Ordered list of note titles',
    },
    {
      id: 'digest',
      title: 'Compose digest outline',
      detail: 'Deterministically summarise the index into an outline.',
      input: 'Ordered note titles',
      expectedOutput: 'Outline with one line per note',
    },
    {
      id: 'deliver',
      title: 'Stage the digest',
      detail: 'Present the outline in the result view. No note is modified.',
      input: 'Digest outline',
      expectedOutput: 'Digest shown to the user',
    },
  ],
  'schedule-focus': [
    {
      id: 'windows',
      title: 'List candidate windows',
      detail: 'Determine free slots from the demo schedule.',
      input: 'Existing schedule entries',
      expectedOutput: 'Candidate focus windows',
    },
    {
      id: 'pick',
      title: 'Pick deterministic slot',
      detail: 'Choose the earliest slot that satisfies the request.',
      input: 'Candidate focus windows',
      expectedOutput: 'One proposed slot',
    },
    {
      id: 'confirm',
      title: 'Stage the calendar change',
      detail: 'Show the proposed block. No calendar entry is created.',
      input: 'Proposed slot',
      expectedOutput: 'Proposal awaiting confirmation',
    },
  ],
  'review-tasks': [
    {
      id: 'read',
      title: 'Read task list',
      detail: 'Read the Task list through the active backend.',
      input: 'Task backend response',
      expectedOutput: 'Tasks with status and revision',
    },
    {
      id: 'rank',
      title: 'Rank open tasks',
      detail: 'Order open tasks by status urgency, deterministically.',
      input: 'Tasks with status',
      expectedOutput: 'Ranked open tasks',
    },
    {
      id: 'report',
      title: 'Produce review summary',
      detail: 'Summarise what needs attention. No task is modified.',
      input: 'Ranked tasks',
      expectedOutput: 'Review summary',
    },
  ],
};

const INTENT_META: Record<
  PlanIntent,
  { readonly title: string; readonly goal: string; readonly scope: string; readonly risk: PlanRisk }
> = {
  'organize-files': {
    title: 'Organise workspace files',
    goal: 'Group workspace entries into categories and propose an ordering.',
    scope: 'Workspace metadata only — no file contents, no writes.',
    risk: 'medium',
  },
  'summarize-notes': {
    title: 'Summarise notes',
    goal: 'Condense the note index into a readable digest outline.',
    scope: 'Note metadata only — notes are never edited.',
    risk: 'low',
  },
  'schedule-focus': {
    title: 'Schedule a focus block',
    goal: 'Propose a single focus window from the available schedule.',
    scope: 'Demo schedule only — no calendar is written.',
    risk: 'low',
  },
  'review-tasks': {
    title: 'Review open tasks',
    goal: 'Rank open tasks and describe what needs attention.',
    scope: 'Task metadata only — task status is never changed.',
    risk: 'low',
  },
};

/**
 * Detect a request that asks for real host authority.
 * Exported for direct testing of the guard.
 */
export function findUnsafeInstruction(prompt: string): string | null {
  for (const { pattern, label } of UNSAFE_PATTERNS) {
    if (pattern.test(prompt)) return label;
  }
  return null;
}

/**
 * Build a plan from a user request.
 *
 * Deterministic: the returned plan depends only on `prompt`.
 */
export function planFor(prompt: string): PlanResult {
  const trimmed = prompt.trim();
  if (trimmed === '') return { ok: false, reason: 'empty' };
  if (trimmed.length > PLAN_PROMPT_MAX) return { ok: false, reason: 'too-long' };

  // Safety is checked before intent matching: an unsafe request must never be
  // quietly re-interpreted as a benign one.
  const unsafe = findUnsafeInstruction(trimmed);
  if (unsafe !== null) {
    return { ok: false, reason: 'unsafe-instruction', fragment: unsafe };
  }

  const matched = INTENT_RULES.find((rule) =>
    rule.keywords.some((keyword) => keyword.test(trimmed)),
  );
  if (!matched) return { ok: false, reason: 'unrecognised' };

  const meta = INTENT_META[matched.intent];
  return {
    ok: true,
    plan: {
      intent: matched.intent,
      title: meta.title,
      goal: meta.goal,
      steps: STEP_TEMPLATES[matched.intent],
      risk: meta.risk,
      requiresConfirmation: true,
      scope: meta.scope,
      simulated: true,
    },
  };
}

/** All intents the planner can produce. Useful for tests and the UI. */
export const PLAN_INTENTS: readonly PlanIntent[] = [
  'organize-files',
  'summarize-notes',
  'schedule-focus',
  'review-tasks',
];
