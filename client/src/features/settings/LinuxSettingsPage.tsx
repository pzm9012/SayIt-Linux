import { useEffect, useRef, useState } from 'react'
import { invoke } from '@tauri-apps/api/core'
import { Keyboard, Type } from 'lucide-react'
import { Button } from '@/components/ui/button'
import { Switch } from '@/components/ui/switch'
import { useT } from '@/i18n/useT'
import * as bridge from '@/services/bridge'
import { refreshRecorderSettings } from '@/services/recorder'
import { getSetting, setSetting } from '@/services/store'
import { SettingsGroup, SettingsPage, SettingsRow } from './SettingsLayout'

/**
 * Linux 专属设置页。
 *
 * 只放「其它平台没有、或语义不同」的项：
 * - 再次申请快捷键：Wayland 的全局快捷键由桌面门户（Portal GlobalShortcuts）管理，
 *   绑定持久化在 KDE 侧。用户拒绝过一次、或在系统设置里清掉了绑定，就需要重新发起
 *   一次申请——否则只能重启应用碰运气。
 * - 显示听写状态：Wayland 下状态显示在 fcitx5 候选栏（悬浮窗 show 会抢走目标应用
 *   焦点，上屏必然失败），但并非所有人都想要候选栏里多这一行字。
 * - 句尾不保留句号：语音输入常把中文句末的「。」也念出来，部分用户不想要它。
 */
export default function LinuxSettingsPage() {
  const t = useT()
  /** null = 还没从存储读回，先不渲染开关，避免「默认值 → 已保存值」闪一下 */
  const [showStatus, setShowStatus] = useState<boolean | null>(null)
  const [stripPeriod, setStripPeriod] = useState<boolean | null>(null)
  const [requesting, setRequesting] = useState(false)
  const [requested, setRequested] = useState(false)
  const [failed, setFailed] = useState(false)
  /** x11 / wayland；空 = 还没取到。X11 下「再次申请」没有意义（快捷键是直接抓键）。 */
  const [sessionType, setSessionType] = useState('')
  /** Portal 侧实际绑定的组合键：id → 人类可读的键（空串 = 未绑定）。 */
  const [bindings, setBindings] = useState<Record<string, string>>({})
  const unmountedRef = useRef(false)
  const refreshTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null)
  const hintTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null)

  const refreshBindings = async () => {
    const list = await invoke<{ id: string; keys: string }[]>('portal_shortcut_bindings').catch(() => [])
    if (unmountedRef.current) return
    const next: Record<string, string> = {}
    for (const item of list ?? []) next[String(item.id)] = String(item.keys || '')
    setBindings(next)
  }

  useEffect(() => {
    unmountedRef.current = false
    let cancelled = false
    void getSetting<boolean>('linuxShowDictationStatus', true)
      .then((value) => { if (!cancelled) setShowStatus(Boolean(value)) })
      .catch(() => { if (!cancelled) setShowStatus(true) })
    void getSetting<boolean>('linuxStripTrailingPeriod', false)
      .then((value) => { if (!cancelled) setStripPeriod(Boolean(value)) })
      .catch(() => { if (!cancelled) setStripPeriod(false) })
    void bridge.getPlatformPermissions()
      .then((permissions) => { if (!cancelled) setSessionType(String(permissions?.sessionType || '')) })
      .catch(() => { })
    void refreshBindings()
    // 用户在 KDE 门户对话框选好键、关闭弹窗后，焦点回到 SayIt 时立刻重读最新绑定。
    const handleFocus = () => { if (!cancelled) void refreshBindings() }
    window.addEventListener('focus', handleFocus)
    return () => {
      cancelled = true
      unmountedRef.current = true
      window.removeEventListener('focus', handleFocus)
      if (refreshTimerRef.current) clearTimeout(refreshTimerRef.current)
      if (hintTimerRef.current) clearTimeout(hintTimerRef.current)
    }
  }, [])

  const toggleShowStatus = async (next: boolean) => {
    setShowStatus(next)
    try {
      await setSetting('linuxShowDictationStatus', next)
      await refreshRecorderSettings()
      // 关掉时把候选栏里残留的「录音中 / 转写中」清掉，否则会一直挂着上一次的字。
      if (!next) await bridge.fcitx5SetStatus('').catch(() => { })
    } catch {
      setShowStatus(!next)
    }
  }

  const toggleStripPeriod = async (next: boolean) => {
    setStripPeriod(next)
    try {
      await setSetting('linuxStripTrailingPeriod', next)
    } catch {
      setStripPeriod(!next)
    }
  }

  const requestShortcuts = async () => {
    if (requesting) return
    // reapply_shortcuts：先通过 KGlobalAccel 清掉 KDE 侧旧绑定（否则门户认为已经绑好、
    // 直接返回不弹窗），再重配键盘钩子并重建 Portal session。
    setRequesting(true)
    setRequested(false)
    setFailed(false)
    try {
      await invoke('reapply_shortcuts')
    } catch {
      if (!unmountedRef.current) setFailed(true)
      return
    } finally {
      if (!unmountedRef.current) setRequesting(false)
    }
    if (unmountedRef.current) return
    setRequested(true)
    // 提示几秒后自动消失，切走再回来不会一直挂着。
    if (hintTimerRef.current) clearTimeout(hintTimerRef.current)
    hintTimerRef.current = setTimeout(() => setRequested(false), 6000)
    // 重绑是异步派发到主线程的，立刻刷新读到的是旧值（通常显示未绑定）；
    // 等门户把新绑定写回后再读一次。
    if (refreshTimerRef.current) clearTimeout(refreshTimerRef.current)
    refreshTimerRef.current = setTimeout(() => { void refreshBindings() }, 1500)
  }

  const isX11 = sessionType === 'x11'
  const hfKeys = bindings['toggle-hands-free'] ?? ''

  return (
    <SettingsPage title={t('linux.title')}>
      <SettingsGroup icon={Keyboard} title={t('settings.groups.shortcuts')}>
        {isX11 ? (
          <SettingsRow
            titleId="linux-shortcuts-x11"
            title={t('linux.shortcuts.title')}
            description={t('linux.shortcuts.x11')}
          />
        ) : (
          <SettingsRow
            titleId="linux-shortcuts-wayland"
            title={t('linux.shortcuts.title')}
            description={t('linux.shortcuts.desc')}
            control={(
              <Button variant="outline" size="xs" disabled={requesting} onClick={() => void requestShortcuts()}>
                {t('linux.shortcuts.button')}
              </Button>
            )}
          >
            <p className="text-sm">
              {t('linux.shortcuts.current', { keys: hfKeys || t('linux.shortcuts.unbound') })}
            </p>
            {requested && (
              <p className="mt-1 text-xs text-muted-foreground">{t('linux.shortcuts.done')}</p>
            )}
            {failed && (
              <p className="mt-1 text-xs text-destructive">{t('linux.shortcuts.failed')}</p>
            )}
          </SettingsRow>
        )}
      </SettingsGroup>

      <SettingsGroup icon={Type} title={t('linux.dictation.title')}>
        <SettingsRow
          titleId="linux-status-label"
          title={t('linux.status.title')}
          description={t('linux.status.desc')}
          control={(
            <Switch
              checked={showStatus ?? true}
              onChange={() => void toggleShowStatus(!(showStatus ?? true))}
              labelledBy="linux-status-label"
              hidden={showStatus === null}
            />
          )}
        />
        <SettingsRow
          titleId="linux-strip-period-label"
          title={t('linux.stripPeriod.title')}
          description={t('linux.stripPeriod.desc')}
          control={(
            <Switch
              checked={stripPeriod ?? false}
              onChange={() => void toggleStripPeriod(!(stripPeriod ?? false))}
              labelledBy="linux-strip-period-label"
              hidden={stripPeriod === null}
            />
          )}
        />
      </SettingsGroup>
    </SettingsPage>
  )
}
