import type { SettingsMessages } from '@/i18n/messages/en/settings';

const settings = {
  'settings.eyebrow': '个性化',
  'settings.title': '设置',
  'settings.description':
    '外观、桌面行为、隐私与系统。外观与桌面偏好、以及你的本地个人资料保存在这台设备的浏览器存储中；模型服务凭据由桌面应用通过 Windows DPAPI 加密保存，不会上传。',
  'settings.savedInBrowser': '已保存在此浏览器',
  'settings.resetDemo': '重置演示数据',
  'settings.resetShortcutTitle': '跳转到隐私中的重置确认',
  'settings.navAria': '设置分区',
  'settings.sections': '分区',
  'settings.footerVersion': 'UI-1 · 0.1.0',
  'settings.footerBuild': '本地版本',

  'settings.tabs.appearance.label': '外观',
  'settings.tabs.appearance.description': '主题与壁纸',
  'settings.tabs.desktop.label': '桌面',
  'settings.tabs.desktop.description': '程序坞与界面',
  'settings.tabs.privacy.label': '隐私',
  'settings.tabs.privacy.description': '记忆与重置',
  'settings.tabs.system.label': '系统',
  'settings.tabs.system.description': '设备与版本',

  'settings.language.title': '语言',
  'settings.language.description': '选择 Aether OS 的语言，界面与全部演示数据会立即更新。',
  'settings.language.groupAria': '界面语言',
  'settings.language.zhLabel': '简体中文',
  'settings.language.enLabel': '英语',
  'settings.language.zhHint': '界面与演示数据使用简体中文。',
  'settings.language.enHint': '界面与演示数据使用英文。',
  'settings.language.current': '当前',
  'settings.language.saved': '该选择会保存在此浏览器中。',

  'settings.appearance.title': '主题',
  'settings.appearance.description': '选择后立即应用到整个桌面。',
  'settings.appearance.groupAria': '主题',
  'settings.appearance.light.label': '浅色',
  'settings.appearance.light.description': '明亮界面',
  'settings.appearance.dark.label': '深色',
  'settings.appearance.dark.description': '深色界面',
  'settings.appearance.system.label': '跟随系统',
  'settings.appearance.system.description': '跟随系统设置',
  'settings.appearance.accentTitle': '强调色',
  'settings.appearance.accentDescription': '用于选中状态、焦点环和跨应用的主要操作。',
  'settings.appearance.accentGroupAria': '强调色',
  'settings.appearance.accentAria': '{label} 强调色',
  'settings.appearance.accent.blue': 'Aether 蓝',
  'settings.appearance.accent.iris': '鸢尾紫',
  'settings.appearance.accent.teal': '青碧',
  'settings.appearance.accent.graphite': '石墨灰',
  'settings.appearance.wallpaperTitle': '壁纸',
  'settings.appearance.wallpaperDescription': '窗口背后的安静背景，预览会随当前主题变化。',
  'settings.appearance.wallpaperGroupAria': '壁纸',
  'settings.appearance.wallpaper.dawn.label': '晨光',
  'settings.appearance.wallpaper.dawn.description': '冷调蓝，暖色地平线',
  'settings.appearance.wallpaper.mist.label': '薄雾',
  'settings.appearance.wallpaper.mist.description': '柔和的海岸灰与青色',
  'settings.appearance.wallpaper.linen.label': '亚麻',
  'settings.appearance.wallpaper.linen.description': '温暖纸感，冷色镶边',
  'settings.appearance.localNote': '外观偏好仅保存在此浏览器中，不会发送到任何服务器。',

  'settings.desktop.title': '桌面行为',
  'settings.desktop.description': '几个改变演示桌面手感的小开关。',
  'settings.desktop.dockMagnification.label': '程序坞放大',
  'settings.desktop.dockMagnification.description': '指针移过程序坞时图标会放大。',
  'settings.desktop.showSeconds.label': '显示时钟秒数',
  'settings.desktop.showSeconds.description': '在菜单栏时钟中显示秒数。',
  'settings.desktop.reduceMotion.label': '减少动效',
  'settings.desktop.reduceMotion.description': '减少演示中的窗口、程序坞和浮层动画。',
  'settings.desktop.note': '每个开关都会立即生效。偏好由演示设置提供器保存在此浏览器中。',
  'settings.desktop.windows.title': '窗口',
  'settings.desktop.windows.description': 'Aether 使用模拟窗口，而不是真实的应用程序进程。',
  'settings.desktop.windows.openTitle': '打开的窗口',
  'settings.desktop.windows.openDescription': '每个应用一个窗口。启动已运行的应用会将其窗口置于顶层。',
  'settings.desktop.windows.controlsTitle': '拖动、固定、最大化',
  'settings.desktop.windows.controlsDescription':
    '这里的窗口控件均可交互：拖动标题栏、将窗口固定在最上层或最大化。不会影响此浏览器之外的任何内容。',

  'settings.privacy.title': '记忆与上下文',
  'settings.privacy.description': '这两个开关保存在本机浏览器存储中，不涉及网络传输。',
  'settings.privacy.memory.label': '启用记忆',
  'settings.privacy.memory.description': '允许 Aether 引用保存在本机的上下文。',
  'settings.privacy.localOnly.label': '保持全部本地',
  'settings.privacy.localOnly.description': '所有推理请求都发往你配置的模型服务；应用本身不上传其他数据。',
  'settings.privacy.note':
    '这两个开关是真实保存的偏好，但只是界面层面的约定，不构成系统级强制。记忆页当前展示的是种子示例条目，尚未接入真正的上下文存储。',
  'settings.privacy.localTitle': '设计上保持本地',
  'settings.privacy.localHeadline': '记忆尚未持久化',
  'settings.privacy.localDescription':
    '没有记忆服务、没有账号、也没有同步。记忆页面读取的是种子示例条目，尚未接入持久化存储；刷新后这些条目会恢复初始状态。',
  'settings.privacy.localFact1': '种子记忆保存在 React 状态中，仅限此浏览器会话。',
  'settings.privacy.localFact2': '任何模型、后端或分析调用都不会收到这些内容。',
  'settings.privacy.localFact3': '重置会立即恢复种子数据和默认偏好。',
  'settings.privacy.reset.title': '重置演示',
  'settings.privacy.reset.description':
    '清除浏览器内存中的演示数据（演示任务、通知、记忆条目）并将外观偏好恢复为默认值。不会删除会话、消息、任务、Agent 执行结果、产物文件或你的个人资料。',
  'settings.privacy.reset.rowTitle': '重置演示数据与设置',
  'settings.privacy.reset.rowDescription':
    '恢复种子任务、记忆和通知，并将外观、强调色、壁纸、语言和桌面开关恢复为默认值。',
  'settings.privacy.reset.start': '重置…',
  'settings.privacy.reset.confirmTitle': '要重置本次演示会话吗？',
  'settings.privacy.reset.confirmDescription':
    '种子任务、记忆和通知将被恢复，外观、强调色、壁纸、语言和桌面开关也会回到默认值。在备忘录窗口中输入的笔记不受影响。此操作无法撤销。',
  'settings.privacy.reset.confirm': '是的，全部重置',
  'settings.privacy.reset.doneTitle': '演示已恢复',
  'settings.privacy.reset.doneDescription':
    '种子数据和默认偏好已恢复。主题、强调色、壁纸和语言已重新应用到实时桌面。',
  'settings.privacy.reset.note':
    '不会出现确认对话框或系统权限提示 — 这是一个自包含的 UI 演示，重置仅触及本地原型状态。',
  'settings.privacy.reset.detailPrefix': '重置会调用',
  'settings.privacy.reset.detailDemo': '演示数据（不影响会话、任务与产物）',
  'settings.privacy.reset.detailMiddle': '与',
  'settings.privacy.reset.detailSettings': '设置',
  'settings.privacy.reset.detailSuffix': '存储 — 没有 window.confirm，也不联网。',

  'settings.system.device.title': '设备快照',
  'settings.system.device.description': '演示桌面的模拟遥测数据 — 并非真实设备读数。',
  'settings.system.device.battery': '电池',
  'settings.system.device.charging': '充电中',
  'settings.system.device.onBattery': '使用电池',
  'settings.system.device.network': '网络',
  'settings.system.device.connected': '已连接 · 演示 SSID',
  'settings.system.device.storage': '存储',
  'settings.system.device.storageHint': '共 {total} GB · 已使用 {used}%',
  'settings.system.device.memory': '内存',
  'settings.system.device.memoryHint': '使用中',
  'settings.system.device.cpu': 'CPU',
  'settings.system.device.cpuHint': '轻负载',
  'settings.system.device.uptime': '运行时间',
  'settings.system.device.uptimeHint': '本次演示会话',
  'settings.system.device.usageAria': '{label} 使用率',
  'settings.system.device.notePrefix': '电池、网络、存储、内存和 CPU 数值是固定值，位于',
  'settings.system.device.noteSuffix': '。它们不会更新。',
  'settings.system.about.title': '关于 Aether OS',
  'settings.system.about.description': '此应用的版本与构建信息。',
  'settings.system.about.tagline': '一个本地优先的 AI 智能体工作台。',
  'settings.system.about.version': '版本',
  'settings.system.about.versionValue': 'UI-1 · 0.1.0',
  'settings.system.about.build': '构建版本',
  'settings.system.about.buildValue': '本地构建',
  'settings.system.about.interface': '界面',
  'settings.system.about.interfaceValue': 'React 19 · Vite · Tailwind',
  'settings.system.about.state': '状态',
  'settings.system.about.stateValue': '仅浏览器会话',
  'settings.system.about.prototypeTitle': 'Aether Tablet 是一个桌面应用',
  'settings.system.about.prototypeBody':
    '没有后端、没有语言模型，也没有网络访问。每一个智能体、任务、指令结果和天气读数，都是种子演示数据或确定性的本地模拟。没有安装任何东西，没有发送任何内容，也不会更改真实的系统设置。',
  'settings.system.about.demoNoticeTitle': '演示数据。',
  'settings.system.about.demoNoticeBody':
    'Aether OS 中所有的名称、智能体、任务、文件、记忆和设备读数都是用于演示的固定内容，并不描述真实的人或机器。',
'settings.provider.title':
    '模型服务提供方',
  'settings.provider.description':
    '在这里配置真实模型。配置保存在本机，API Key 由 Windows DPAPI 加密，只对当前用户可读。',
  'settings.provider.provider':
    '提供方',
  'settings.provider.choose':
    '选择提供方…',
  'settings.provider.model':
    '模型',
  'settings.provider.endpoint':
    '接口地址',
  'settings.provider.endpointHint':
    '只填基础地址，例如 https://api.deepseek.com；路径由应用自动补齐。',
  'settings.provider.save':
    '保存配置',
  'settings.provider.saved':
    '配置已保存。重启应用后生效。',
  'settings.provider.configured':
    '已配置',
  'settings.provider.keyTitle':
    'API Key',
  'settings.provider.keyDescription':
    '密钥在保存时立即加密，界面之后只显示是否已设置。',
  'settings.provider.keyNotNeeded':
    '本机 Ollama 不需要 API Key。',
  'settings.provider.keyPlaceholder':
    '粘贴 API Key',
  'settings.provider.saveKey':
    '保存密钥',
  'settings.provider.clearKey':
    '清除密钥',
  'settings.provider.keySet':
    '已设置',
  'settings.provider.keySaved':
    '密钥已加密保存。重启应用后生效。',
  'settings.provider.keyCleared':
    '密钥已清除。',
  'settings.provider.keyStorage':
    '使用 Windows DPAPI 以当前用户身份加密，保存在本机数据目录，不会上传。',
  'settings.provider.restartHint':
    '修改配置或密钥后需要重启应用，模型服务才会使用新设置。',
  'settings.provider.loading':
    '正在读取配置…',
  'settings.provider.desktopOnly':
    '模型配置仅在桌面应用中可用。当前正在浏览器中运行，没有可用的加密存储。',

  /* USER-002: the single local user profile */
  'settings.tabs.profile.label': '个人资料',
  'settings.tabs.profile.description': '这台电脑上你的名称与头像',
  'settings.profile.cardTitle': '你的个人资料',
  'settings.profile.cardDescription': '这台电脑只有一位本地用户。没有账户、无需登录、不做切换。',
  'settings.profile.localAccountNote': '本地账户 · 仅限这台电脑',
  'settings.profile.createdAt': '创建于 {date}',
  'settings.profile.createTitle': '创建你的个人资料',
  'settings.profile.createDescription': '设置 Aether 称呼你的名字，之后随时可以修改。',
  'settings.profile.editTitle': '编辑个人资料',
  'settings.profile.editDescription': '修改 Aether 称呼你的方式。',
  'settings.profile.welcome':
    '欢迎使用 Aether Tablet。这台电脑为单一位本地用户准备，无需登录任何账户。告诉 Aether 该如何称呼你，它会记住。',
  'settings.profile.nameLabel': '显示名称',
  'settings.profile.namePlaceholder': '例如：阿达·洛芙莱斯',
  'settings.profile.avatarColorLabel': '头像颜色',
  'settings.profile.avatarTone.blue': '蓝色',
  'settings.profile.avatarTone.iris': '鸢尾紫',
  'settings.profile.avatarTone.teal': '青绿',
  'settings.profile.avatarTone.sand': '沙金',
  'settings.profile.avatarTone.slate': '石板灰',
  'settings.profile.create': '创建资料',
  'settings.profile.save': '保存',
  'settings.profile.cancel': '取消',
  'settings.profile.edit': '编辑',
  'settings.profile.reset': '重置个人资料',
  'settings.profile.resetConfirmTitle': '要重置个人资料吗？',
  'settings.profile.resetConfirmBody':
    '这只会清除你的显示名称和头像颜色，不会删除任何会话、消息、任务、Agent 执行结果、产物文件或应用外观设置。',
  'settings.profile.resetConfirmAction': '重置个人资料',
  'settings.profile.resetDone': '个人资料已重置，你随时可以重新创建。',
  'settings.profile.errorEmpty': '请先填写名称再保存。',
  'settings.profile.errorSaveFailed': '无法保存个人资料 —— 本地存储不可用。',
  'settings.profile.unnamed': '本地用户',
} satisfies Record<keyof SettingsMessages, string>;

export default settings;
