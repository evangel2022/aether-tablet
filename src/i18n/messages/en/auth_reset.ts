/** AETHER-LOCAL-IDENTITY-2C: administrator-confirmed reset and password change. */
export default {
  'auth.reset.forgot': 'Forgot password?',
  // AETHER-PRODUCT-CORE-2: shown instead of the button when the elevated helper
  // cannot be verified in this build.
  'auth.reset.unavailable':
    'Resetting the password needs a signed release build. In this build, change it from Settings \u2192 Change password.',
  'auth.reset.title': 'Reset the local password',
  'auth.reset.explain':
    'Resetting the password needs administrator rights on this computer. Windows will ask you to confirm; choose "Yes".',
  'auth.reset.requirement':
    'This only proves you administer this computer. No password is uploaded, and your tasks and files are not deleted.',
  'auth.reset.continue': 'Continue (administrator confirmation required)',
  'auth.reset.waiting': 'Waiting for administrator confirmation…',
  'auth.reset.waitingDetail':
    'Choose "Yes" in the window Windows just opened. If you dismissed it, you can try again.',
  'auth.reset.cancelled': 'Administrator confirmation was cancelled. The password is unchanged.',
  'auth.reset.declined': 'Administrator confirmation was declined. The password is unchanged.',
  'auth.reset.cancelledDetail': 'Nothing was changed. You can start the reset again.',
  'auth.reset.timeout':
    'Timed out waiting for administrator confirmation. The password is unchanged. Try again.',
  'auth.reset.failed': 'Could not start the administrator confirmation. The password is unchanged.',
  'auth.reset.helperMissing': 'The confirmation helper is missing. Reinstall the application.',
  'auth.reset.newPassword': 'New password',
  'auth.reset.confirm': 'Confirm new password',
  'auth.reset.submit': 'Reset password',
  'auth.reset.submitting': 'Resetting…',
  'auth.reset.success': 'The password was reset. Sign in with the new one.',
  'auth.reset.back': 'Back to sign in',
  'auth.reset.mismatch': 'The two passwords do not match.',
  'auth.reset.challengeInvalid': 'The confirmation expired. Start the reset again.',
  'auth.reset.pipeUnavailable': 'Could not open a secure channel. The password is unchanged.',
  'auth.reset.notVerified': 'Administrator confirmation could not be verified. Nothing changed.',
  'auth.reset.challengeMismatch': 'The confirmation did not match. Nothing changed.',
  'auth.reset.resetFailed': 'The reset failed. The password is unchanged.',
  'auth.account.changeTitle': 'Change password',
  'auth.account.current': 'Current password',
  'auth.account.new': 'New password',
  'auth.account.confirm': 'Confirm new password',
  'auth.account.submit': 'Change password',
  'auth.account.submitting': 'Changing…',
  'auth.account.success': 'Password changed. Sign in again with the new one.',
  'auth.account.hint':
    'You will have to sign in again. Your tasks and files are not affected.',
  'auth.account.rule':
    'Any character is allowed, spaces and non-Latin scripts included. Leading and trailing spaces are kept. At least 8 bytes.',
} as const;
