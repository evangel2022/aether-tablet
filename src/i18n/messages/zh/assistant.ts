import type { AssistantMessages } from '@/i18n/messages/en/assistant';

const assistant = {
  'assistant.eyebrow': 'Aether 助手',
  'assistant.title': '助手',
  'assistant.description': '描述你想要的结果。先审阅计划，确认之后才会运行。',
  'assistant.simulationBadge': '模拟执行',
  'assistant.coreNotice': '计划确认后由本机 Core 智能体运行时执行，不接触系统命令、文件或进程。',
  'assistant.simulationNotice':
    '所有步骤都以确定性模拟方式运行，不会触碰宿主命令、文件或进程。',
  'assistant.backend.demo': '演示后端',
  'assistant.backend.core': 'Core 后端',

  'assistant.composer.aria': '助手请求输入框',
  'assistant.composer.label': '希望助手做什么？',
  'assistant.composer.placeholder': '例如：整理我的工作区文件、总结我的笔记、复盘我的待办任务',
  'assistant.composer.submit': '生成计划',
  'assistant.composer.planning': '正在规划',
  'assistant.composer.toSubmit': '生成',
  'assistant.composer.suggestions': '试试这些',
  'assistant.composer.suggestion.files': '整理我的工作区文件',
  'assistant.composer.suggestion.notes': '总结我的笔记',
  'assistant.composer.suggestion.focus': '安排一段专注时间',
  'assistant.composer.suggestion.tasks': '复盘我的待办任务',

  'assistant.rejection.aria': '请求被拒绝',
  'assistant.rejection.title': '无法安全规划该请求',
  'assistant.rejection.empty': '请描述你希望助手完成的事情。',
  'assistant.rejection.tooLong': '请求太长，请精简后再试。',
  'assistant.rejection.unsafe':
    '该请求要求真实的系统权限。当前版本只执行模拟，因此直接拒绝，而不会改写成一个你没有要求的替代方案。',
  'assistant.rejection.unrecognised':
    '该请求暂不属于助手能够规划的范围，试试下面的示例。',
  'assistant.rejection.fragment': '检测到',
  'assistant.rejection.retry': '换一个请求',

  'assistant.plan.aria': '执行预览',
  'assistant.plan.title': '执行预览',
  'assistant.plan.goal': '目标',
  'assistant.plan.scope': '影响范围',
  'assistant.plan.risk': '风险等级',
  'assistant.plan.risk.low': '低',
  'assistant.plan.risk.medium': '中',
  'assistant.plan.risk.high': '高',
  'assistant.plan.steps': '执行步骤',
  'assistant.plan.stepInput': '输入',
  'assistant.plan.stepOutput': '预期输出',
  'assistant.plan.confirmNotice': '确认之前不会执行任何操作，确认前可随时取消。',
  'assistant.plan.confirm': '确认并运行',
  'assistant.plan.confirming': '正在创建任务',
  'assistant.plan.cancel': '取消',

  'assistant.run.aria': '执行进度',
  'assistant.run.title': '模拟执行',
  'assistant.run.modeCore': '真实执行',
  'assistant.run.taskId': '任务 ID',
  'assistant.run.preparing': '正在通过后端创建任务',
  'assistant.run.stepSucceeded': '模拟完成',
  'assistant.run.stepFailed': '模拟失败',
  'assistant.run.forceFailure': '强制某一步失败（演示控制）',

  'assistant.result.aria': '运行结果',
  'assistant.result.title': '结果',
  'assistant.result.completed': '模拟执行完成',
  'assistant.result.failed': '模拟执行失败',
  'assistant.result.goal': '目标',
  'assistant.result.finalResult': '最终结果',
  'assistant.result.failureReason': '失败原因',
  'assistant.result.timeline': '事件时间线',
  'assistant.result.taskId': '任务 ID',
  'assistant.result.executionSteps': '执行步骤',
  'assistant.result.stepsFromBackend': '读自后端事件日志',
  'assistant.run.pollExhausted':
    '后端尚未返回结果，任务可能仍在运行。可从任务页重新打开以读取其状态。',
  'assistant.result.timelineUnavailable': '后端事件日志尚未向该视图开放。',
  'assistant.result.backendResult': '后端结果',
  'assistant.result.backendResultUnavailable': '当前构建不提供任务事件与日志 API。',
  'assistant.result.newRequest': '开始新请求',
  'assistant.delivered.copy': '复制',
  'assistant.delivered.retry': '重试',
  'assistant.delivered.error': '无法读取结果',
  'assistant.delivered.empty': '执行已完成，但 Core 中没有可交付的结果。',
  'assistant.delivered.loading': '正在读取交付结果…',
  'assistant.delivered.title': '交付结果',

  /* P1-3A-9: 自动执行的真实结果。 */
  'assistant.execution.aria': '自动执行',
  'assistant.execution.submitted.title': '已交由智能体运行时执行',
  'assistant.execution.submitted.body':
    '运行已被接受，接下来由 Rust 运行时负责执行。完成后结果会出现在「智能体」页面。',
  'assistant.execution.runCreateFailed.title': '任务已创建，但没有开始运行',
  'assistant.execution.runCreateFailed.body':
    '智能体运行创建失败，因此不会有任何执行。任务已保存，可从「任务」页面重新打开。',
  'assistant.execution.runSubmitFailed.title': '运行已创建，但未能启动',
  'assistant.execution.runSubmitFailed.body':
    '智能体运行已创建，但提交失败。该运行已保留，可稍后再次提交——没有创建第二个运行。',
  'assistant.execution.runSubmitFailed.runId': '智能体运行 ID',
  'assistant.execution.demo.title': '演示模式——未调用任何模型',
  'assistant.execution.demo.body':
    '当前任务由演示后端处理。没有向 AI 模型发送任何内容，你看到的完成状态是模拟的。',
  'assistant.result.openTasks': '打开任务',

  'assistant.state.empty.title': '还没有请求',
  'assistant.state.empty.body': '在上方描述一个目标，运行前会先展示计划。',
  'assistant.state.loading': '正在处理',
  'assistant.state.error': '出错了',
  'assistant.state.cancelled.title': '已取消',
  'assistant.state.cancelled.body': '计划已放弃，未执行任何操作。',
  'assistant.state.backendError': '后端错误',

  'assistant.history.aria': '最近请求',
  'assistant.history.title': '最近请求',
  'assistant.history.empty': '你规划过的请求会显示在这里。',
} satisfies Record<keyof AssistantMessages, string>;

export default assistant;
