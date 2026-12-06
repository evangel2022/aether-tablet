/** P1-5C: the conversation surface. */
const chat = {
  'chat.eyebrow': 'Aether Chat',
  'chat.title': 'Chat',
  'chat.description': 'Ask for something here. When it finishes, the answer and its files come back into this conversation.',
  'chat.conversations': 'Conversations',
  'chat.newConversation': 'New conversation',
  'chat.untitled': 'Untitled conversation',
  'chat.noConversations': 'No conversations yet.',
  'chat.noMessages': 'This conversation has no messages yet.',
  'chat.empty': 'No conversations yet. Start one.',
  'chat.loading': 'Loading…',
  'chat.retry': 'Retry',
  'chat.placeholder': 'Describe what you want… (Enter to send, Shift+Enter for a new line)',
  'chat.send': 'Send',
  'chat.copy': 'Copy',
  'chat.roleUser': 'You',
  'chat.roleAgent': 'Aether',
  'chat.running': 'Running',
  'chat.turnFailed': 'This turn failed',
  'chat.unsupported': 'This backend cannot serve conversations. Use the Core backend.',
  'chat.phase.creating': 'Saving your request…',
  'chat.phase.executing': 'Running…',
  'chat.phase.delivering': 'Delivering the result…',
  'chat.phase.failed': 'The run failed',
  'chat.phase.noResult': 'The run finished with nothing to deliver',
  'chat.phase.ready': 'Ready',
  'chat.artifact.download': 'Download',
  'chat.artifact.downloading': 'Downloading',
  'chat.artifact.downloaded': 'Downloaded',
  'chat.artifact.failed': 'Download failed',
  'chat.artifact.openInWindows':
    'Open in Windows',
  'chat.artifact.openFailed':
    'Could not open',
  // P1-8-3 surface: deleting a conversation.
  'chat.delete.action': 'Delete conversation',
  'chat.delete.title': 'Delete this conversation?',
  'chat.delete.description':
    'Its messages, the tasks only this chat owns, and any files it produced will be removed permanently. This cannot be undone.',
  'chat.delete.confirm': 'Delete conversation',
  'chat.delete.cancelling': 'Deleting…',
  'chat.delete.cancel': 'Keep it',
  'chat.delete.success': 'Conversation deleted.',
  'chat.delete.successWithTasks': 'Deleted, along with {tasks} task(s) and {files} file(s).',
  'chat.delete.failed': 'The conversation could not be deleted.',
} as const;

export default chat;
