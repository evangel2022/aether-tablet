import { DesktopShell } from '@/components/desktop/DesktopShell';
import { I18nProvider } from '@/i18n/I18nProvider';
import { DesktopProvider } from '@/state/desktop';
import { SettingsProvider } from '@/state/settings';
import { DemoDataBridge } from '@/state/demo-bridge';
import { TaskEngineProvider } from '@/state/task-engine';
import { WindowManagerProvider } from '@/state/windows';

/**
 * Provider order matters: the TaskEngine owns Task state, and the DemoData
 * provider reads it through the bridge instead of keeping a second copy.
 */
export default function App() {
  return (
    <SettingsProvider>
      <I18nProvider>
        <TaskEngineProvider>
          <DemoDataBridge>
            <DesktopProvider>
              <WindowManagerProvider>
                <DesktopShell />
              </WindowManagerProvider>
            </DesktopProvider>
          </DemoDataBridge>
        </TaskEngineProvider>
      </I18nProvider>
    </SettingsProvider>
  );
}
