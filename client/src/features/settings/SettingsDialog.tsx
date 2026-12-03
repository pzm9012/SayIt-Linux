import { useState } from 'react'
import { useNavigate } from 'react-router-dom'
import { Settings, User, Stethoscope, Palette, Terminal, X } from 'lucide-react'
import { cn } from '@/lib/utils'
import { useBackdropDismiss } from '@/hooks/useBackdropDismiss'
import GeneralSettingsPage from './GeneralSettingsPage'
import AppearancePage from './AppearancePage'
import PersonalizationPage from './PersonalizationPage'
import DiagnosticsPage from './DiagnosticsPage'
import LinuxSettingsPage from './LinuxSettingsPage'
import { IS_LINUX } from '@/lib/platform'
import type { TranslationKey } from '@/i18n'
import { useT } from '@/i18n/useT'

type SettingsView = 'general' | 'appearance' | 'personalization' | 'diagnostics' | 'linux'

interface SettingsMenuItem {
  id: SettingsView
  icon: typeof Settings
  labelKey: TranslationKey
}

const baseMenuItems: SettingsMenuItem[] = [
  { id: 'general', icon: Settings, labelKey: 'settingsNav.general' },
  { id: 'appearance', icon: Palette, labelKey: 'settingsNav.appearance' },
  { id: 'personalization', icon: User, labelKey: 'settingsNav.personalization' },
  { id: 'diagnostics', icon: Stethoscope, labelKey: 'settingsNav.diagnostics' },
]

/** Linux 专属页：Portal 快捷键重申请、候选栏听写状态开关。其它平台不显示。 */
const linuxMenuItem: SettingsMenuItem = {
  id: 'linux',
  icon: Terminal,
  labelKey: 'settingsNav.linux',
}

export default function SettingsDialog() {
  const t = useT()
  const navigate = useNavigate()
  const [activeView, setActiveView] = useState<SettingsView>('general')
  const menuItems = IS_LINUX ? [...baseMenuItems, linuxMenuItem] : baseMenuItems

  const handleClose = () => {
    navigate('/')
  }

  // 这个弹窗的误关代价最大 —— 它不是"关掉草稿"，是直接 navigate('/') 跳回首页。
  const backdropDismiss = useBackdropDismiss(handleClose)

  return (
    <div
      className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 backdrop-blur-sm"
      {...backdropDismiss}
    >
      <div
        className="relative flex h-[85vh] w-[90vw] max-w-6xl overflow-hidden rounded-xl border border-border bg-background shadow-2xl"
        onClick={(e) => e.stopPropagation()}
      >
        {/* 关闭按钮 */}
        <button
          onClick={handleClose}
          className="absolute right-3 top-3 z-10 rounded-md p-1.5 text-muted-foreground outline-none transition-colors hover:bg-accent hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring"
          aria-label={t('window.close')}
        >
          <X className="h-4 w-4" />
        </button>

        {/* 左侧菜单 */}
        <div className="w-48 border-r border-border bg-card py-8">
          <div className="space-y-0.5 px-3">
            {menuItems.map(({ id, icon: Icon, labelKey }) => (
              <button
                key={id}
                onClick={() => setActiveView(id)}
                className={cn(
                  'flex w-full items-center gap-3 rounded-lg px-3 py-2.5 text-sm transition-all',
                  activeView === id
                    ? 'bg-accent font-medium text-foreground'
                    : 'text-muted-foreground hover:bg-accent/50 hover:text-foreground',
                )}
              >
                <Icon className="h-[18px] w-[18px] shrink-0" />
                <span>{t(labelKey)}</span>
              </button>
            ))}
          </div>
        </div>

        {/* 右侧内容区 */}
        <div className="custom-scrollbar flex-1 overflow-y-auto">
          {activeView === 'general' && <GeneralSettingsPage />}
          {activeView === 'appearance' && <AppearancePage />}
          {activeView === 'personalization' && <PersonalizationPage />}
          {activeView === 'diagnostics' && <DiagnosticsPage />}
          {activeView === 'linux' && IS_LINUX && <LinuxSettingsPage />}
        </div>
      </div>
    </div>
  )
}
