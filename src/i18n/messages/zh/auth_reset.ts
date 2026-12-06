/** AETHER-LOCAL-IDENTITY-2C: administrator-confirmed reset and password change. */
export default {
  'auth.reset.forgot': '忘记密码？',
  // AETHER-PRODUCT-CORE-2: shown instead of the button when the elevated helper
  // cannot be verified in this build.
  'auth.reset.unavailable':
    '忘记密码需要在已签名发布版本中使用。当前版本可通过「设置 → 修改密码」更改密码。',
  'auth.reset.title': '重置本地密码',
  'auth.reset.explain':
    '重置密码需要这台电脑的管理员权限。点击继续后，Windows 会弹出管理员确认窗口，请选择「是」。',
  'auth.reset.requirement':
    '这只是确认你拥有这台电脑的管理权限，不会上传任何密码，也不会删除你的任务和文件。',
  'auth.reset.continue': '继续（需要管理员确认）',
  'auth.reset.waiting': '正在等待管理员确认…',
  'auth.reset.waitingDetail': '请在 Windows 弹出的窗口中点击「是」。若已取消，可稍后重试。',
  'auth.reset.cancelled': '已取消管理员确认，密码未更改。',
  'auth.reset.declined': '管理员确认被拒绝，密码未更改。',
  'auth.reset.cancelledDetail': '你的数据没有被改动。可以重新发起重置。',
  'auth.reset.timeout': '等待管理员确认超时，密码未更改。请重试。',
  'auth.reset.failed': '无法启动管理员确认，密码未更改。',
  'auth.reset.helperMissing': '管理员确认程序缺失，请重新安装应用。',
  'auth.reset.newPassword': '新密码',
  'auth.reset.confirm': '确认新密码',
  'auth.reset.submit': '重置密码',
  'auth.reset.submitting': '正在重置…',
  'auth.reset.success': '密码已重置。请使用新密码登录。',
  'auth.reset.back': '返回登录',
  'auth.reset.mismatch': '两次输入的密码不一致。',
  'auth.reset.challengeInvalid': '确认已过期，请重新发起重置。',
  'auth.reset.pipeUnavailable': '无法建立安全通道，密码未更改。',
  'auth.reset.notVerified': '管理员确认验证失败，密码未更改。',
  'auth.reset.challengeMismatch': '确认信息不匹配，密码未更改。',
  'auth.reset.resetFailed': '重置失败，密码未更改。',
  'auth.account.changeTitle': '修改密码',
  'auth.account.current': '当前密码',
  'auth.account.new': '新密码',
  'auth.account.confirm': '确认新密码',
  'auth.account.submit': '修改密码',
  'auth.account.submitting': '正在修改…',
  'auth.account.success': '密码已修改。请使用新密码重新登录。',
  'auth.account.hint': '修改密码后需要用新密码重新登录。你的任务和文件不会受影响。',
  'auth.account.rule': '任意字符都可以，包括空格和中文。前后空格会被保留。至少 8 个字节。',
} as const;
