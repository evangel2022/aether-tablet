import {
  Bot,
  Brain,
  Folder,
  Home,
  LayoutGrid,
  ListChecks,
  MessageSquare,
  Settings,
  Sparkles,
  Wand2,
} from 'lucide-react';
import type { LucideIcon } from 'lucide-react';
import type { PageId, LocalizedText } from '@/types';
import { localized } from '@/i18n/localized';

export interface NavigationItem {
  id: PageId;
  label: LocalizedText;
  description: LocalizedText;
  icon: LucideIcon;
}

/**
 * The navigation rail.
 *
 * Every page of the desktop shell is listed, in the order it has always had.
 * Some of them are backed by the Rust Core (Chat, Tasks, Assistant, Agents,
 * Settings, and the recent-tasks card on Home); the rest are seeded surfaces,
 * and each one says so on the page itself rather than being hidden from here.
 */
export const NAVIGATION: NavigationItem[] = [
  {
    id: 'home',
    label: localized('首页', 'Home'),
    description: localized('今日一目了然', 'Your day at a glance'),
    icon: Home,
  },
  {
    id: 'command',
    label: localized('指挥中心', 'Command'),
    description: localized('向 Aether 提出任何需求', 'Ask Aether for anything'),
    icon: Sparkles,
  },
  {
    id: 'assistant',
    label: localized('助手', 'Assistant'),
    description: localized('先看计划，确认后再执行', 'Plan first, confirm before anything runs'),
    icon: Wand2,
  },
  {
    id: 'chat',
    label: localized('对话', 'Chat'),
    description: localized(
      '发起请求，结果和文件直接回到对话里',
      'Ask here; the answer and its files come back into the chat',
    ),
    icon: MessageSquare,
  },
  {
    id: 'agents',
    label: localized('智能体', 'Agents'),
    description: localized('认识你的协作伙伴', 'Meet your collaborators'),
    icon: Bot,
  },
  {
    id: 'tasks',
    label: localized('任务', 'Tasks'),
    description: localized('正在推进的工作', 'Work in motion'),
    icon: ListChecks,
  },
  {
    id: 'apps',
    label: localized('应用', 'Apps'),
    description: localized('Aether 应用合集', 'The Aether collection'),
    icon: LayoutGrid,
  },
  {
    id: 'files',
    label: localized('文件', 'Files'),
    description: localized('各归其位', 'Everything in its place'),
    icon: Folder,
  },
  {
    id: 'memory',
    label: localized('记忆', 'Memory'),
    description: localized('由你掌握的上下文', 'Context you control'),
    icon: Brain,
  },
  {
    id: 'settings',
    label: localized('设置', 'Settings'),
    description: localized('打造专属空间', 'Personalise your space'),
    icon: Settings,
  },
];
