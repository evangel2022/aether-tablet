/** P1-5C: the conversation surface. */
const chat = {
  'chat.eyebrow': 'Aether 对话',
  'chat.title': '对话',
  'chat.description': '在这里发起请求。执行完成后，结果和文件会直接回到这条对话里。',
  'chat.conversations': '对话',
  'chat.newConversation': '新建对话',
  'chat.untitled': '未命名对话',
  'chat.noConversations': '还没有对话。',
  'chat.noMessages': '这个对话还没有消息。',
  'chat.empty': '还没有对话。先新建一个开始。',
  'chat.loading': '正在加载…',
  'chat.retry': '重试',
  'chat.placeholder': '描述你想要的结果…（Enter 发送，Shift+Enter 换行）',
  'chat.send': '发送',
  'chat.copy': '复制',
  'chat.roleUser': '你',
  'chat.roleAgent': 'Aether',
  'chat.running': '正在执行',
  'chat.turnFailed': '这一轮失败',
  'chat.unsupported': '当前后端不支持对话功能。请使用 Core 后端。',
  'chat.phase.creating': '正在保存你的请求…',
  'chat.phase.executing': '正在执行…',
  'chat.phase.delivering': '正在交付结果…',
  'chat.phase.failed': '执行失败',
  'chat.phase.noResult': '执行完成，但没有可交付的结果',
  'chat.phase.ready': '就绪',
  'chat.artifact.download': '下载',
  'chat.artifact.downloading': '下载中',
  'chat.artifact.downloaded': '已下载',
  'chat.artifact.failed': '下载失败',
  'chat.artifact.openInWindows':
    '在 Windows 中打开',
  'chat.artifact.openFailed':
    '打开失败',
} as const;

export default chat;
