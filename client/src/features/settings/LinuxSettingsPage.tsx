import { useEffect, useState } from 'react'
import { Card, CardContent } from '@/components/ui/card'
import { Switch } from '@/components/ui/switch'
import { useT } from '@/i18n/useT'
import * as bridge from '@/services/bridge'
import { refreshRecorderSettings } from '@/services/recorder'
import { getSetting, setSetting } from '@/services/store'
import { invoke } from '@tauri-apps/api/core'

/**
 * Linux 专属设置页。
 *
 * 只放「其它平台没有、或语义不同」的项：
 * - 再次申请快捷键：Wayland 的全局快捷键由桌面门户（Portal GlobalShortcuts）管理，
 *   绑定持久化在 KDE 侧。用户拒绝过一次、或在系统设置里清掉了绑定，就需要重新发起
 *   一次申请——否则只能重启应用碰运气。
 * - 显示听写状态：Wayland 下状态显示在 fcitx5 候选栏（悬浮窗 show 会抢走目标应用
 *   焦点，上屏必然失败），但并非所有人都想要候选栏里多这一行字。
 */
export default function LinuxSettingsPage() {
  const t = useT()
  /** null = 还没从存储读回，先不渲染开关，避免「默认值 → 已保存值」闪一下 */
  const [showStatus, setShowStatus] = useState<boolean | null>(null)
  const [requested, setRequested] = useState(false)
  /** Portal 侧实际绑定的组合键：id → 人类可读的键（空串 = 未绑定）。 */
  const [bindings, setBindings] = useState<Record<string, string>>({})

  const refreshBindings = async () => {
    const list = await invoke<{ id: string; keys: string }[]>('portal_shortcut_bindings').catch(() => [])
    const next: Record<string, string> = {}
    for (const item of list ?? []) next[String(item.id)] = String(item.keys || '')
    setBindings(next)
  }

  useEffect(() => {
    let cancelled = false
    void getSetting<boolean>('linuxShowDictationStatus', true)
      .then((value) => { if (!cancelled) setShowStatus(Boolean(value)) })
      .catch(() => { if (!cancelled) setShowStatus(true) })
    void refreshBindings()
    return () => { cancelled = true }
  }, [])

  const toggleShowStatus = async (next: boolean) => {
    const previous = showStatus
    setShowStatus(next)
    try {
      await setSetting('linuxShowDictationStatus', next)
      await refreshRecorderSettings()
      // 关掉时把候选栏里残留的「录音中 / 转写中」清掉，否则会一直挂着上一次的字。
      if (!next) await bridge.fcitx5SetStatus('').catch(() => { })
    } catch {
      setShowStatus(previous)
    }
  }

  const requestShortcuts = async () => {
    // reapply_shortcuts：先通过 KGlobalAccel 清掉 KDE 侧旧绑定（否则门户认为已经绑好、
    // 直接返回不弹窗），再重配键盘钩子并重建 Portal session。
    await invoke('reapply_shortcuts').catch(() => { })
    setRequested(true)
    // 绑定要等用户在门户对话框里确认后才写回，这里先刷新一次（会显示未绑定）。
    void refreshBindings()
  }

  const hfKeys = bindings['toggle-hands-free'] ?? ''
  const aiKeys = bindings['toggle-ai-cleanup'] ?? ''

  return (
    <div className="space-y-6 p-6">
      <h1 className="text-xl font-semibold">{t('linux.title')}</h1>

      <Card>
        <CardContent className="p-6">
          <div className="flex items-start justify-between gap-6">
            <div>
              <p className="text-sm font-medium">{t('linux.shortcuts.title')}</p>
              <p className="mt-1 text-xs text-muted-foreground">{t('linux.shortcuts.desc')}</p>
              <p className="mt-2 text-sm">
                {t('linux.shortcuts.current', {
                  keys: hfKeys || t('linux.shortcuts.unbound'),
                })}
              </p>
              {aiKeys && (
                <p className="mt-1 text-xs text-muted-foreground">
                  {t('linux.shortcuts.aiCurrent', { keys: aiKeys })}
                </p>
              )}
            </div>
            <button
              onClick={() => void requestShortcuts()}
              className="shrink-0 rounded-md border border-border px-3 py-1.5 text-sm transition-colors hover:bg-accent focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
            >
              {t('linux.shortcuts.button')}
            </button>
          </div>
          {requested && (
            <p className="mt-3 text-xs text-muted-foreground">{t('linux.shortcuts.done')}</p>
          )}
        </CardContent>
      </Card>

      <Card>
        <CardContent className="p-6">
          <div className="flex items-center justify-between gap-6">
            <div>
              <p className="text-sm font-medium">{t('linux.status.title')}</p>
              <p className="mt-1 text-xs text-muted-foreground">{t('linux.status.desc')}</p>
            </div>
            <Switch
              checked={showStatus ?? true}
              onChange={() => void toggleShowStatus(!(showStatus ?? true))}
              hidden={showStatus === null}
            />
          </div>
        </CardContent>
      </Card>
    </div>
  )
}
