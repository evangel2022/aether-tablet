import type { TranslationKey } from '@/i18n/messages/en';

import common from './common';
import shell from './shell';
import home from './home';
import command from './command';
import assistant from './assistant';
import chat from './chat';
import agents from './agents';
import tasks from './tasks';
import apps from './apps';
import files from './files';
import memory from './memory';
import settings from './settings';
import notes from './notes';
import weather from './weather';
import auth from './auth';
import authReset from './auth_reset';

export const zhCN = {
  ...common,
  ...shell,
  ...home,
  ...command,
  ...assistant,
  ...chat,
  ...agents,
  ...tasks,
  ...apps,
  ...files,
  ...memory,
  ...settings,
  ...notes,
  ...weather,
  ...auth,
  ...authReset,
} satisfies Record<TranslationKey, string>;
