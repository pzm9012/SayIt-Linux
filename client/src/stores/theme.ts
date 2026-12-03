/**
 * 主题状态管理
 * 负责主题偏好持久化、系统主题探测与实时监听（跟随系统 / 手动主题）
 */
import { isTauri } from '@tauri-apps/api/core'
import { getCurrentWindow } from '@tauri-apps/api/window'
import * as bridge from '@/services/bridge'
import { getSetting, setSetting } from '@/services/store'
import {
  applyTheme,
  getCurrentThemeId,
  normalizeThemePreference,
  resolveThemeId,
  syncNativeWindowTheme,
  type SystemColorScheme,
  type ThemeId,
  type ThemePreference,
} from '@/themes'

const THEME_SETTING_KEY = 'theme'
const DEFAULT_PREFERENCE: ThemePreference = 'auto'

export interface ThemeSnapshot {
  preference: ThemePreference
  activeThemeId: ThemeId
  systemScheme: SystemColorScheme
}

const listeners = new Set<() => void>()

let snapshot: ThemeSnapshot = {
  preference: DEFAULT_PREFERENCE,
  activeThemeId: getCurrentThemeId(),
  systemScheme: 'light',
}

let listenersInstalled = false
let teardownCallbacks: Array<() => void> = []

function isSchemeString(value: unknown): value is SystemColorScheme {
  return value === 'light' || value === 'dark'
}

function readMatchMediaScheme(): SystemColorScheme {
  if (typeof window !== 'undefined' && typeof window.matchMedia === 'function') {
    return window.matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light'
  }
  return 'light'
}

function updateSnapshot(next: ThemeSnapshot): void {
  if (
    snapshot.preference === next.preference &&
    snapshot.activeThemeId === next.activeThemeId &&
    snapshot.systemScheme === next.systemScheme
  ) {
    return
  }
  snapshot = next
  listeners.forEach((listener) => listener())
}

function applyResolvedTheme(
  preference: ThemePreference,
  systemScheme: SystemColorScheme,
): ThemeId {
  const targetId = resolveThemeId(preference, systemScheme)
  const applied = applyTheme(targetId, { followSystem: preference === 'auto' })
  updateSnapshot({
    preference,
    activeThemeId: applied,
    systemScheme,
  })
  return applied
}

function handleSystemSchemeSignal(
  scheme: SystemColorScheme,
  source: 'matchMedia' | 'window' | 'portal',
): void {
  // 手动固定主题期间，matchMedia / window.onThemeChanged 可能收到自身 setTheme() 引发的回声；
  // 只有 Portal 信号直接反映 OS 设置，因此更新 systemScheme 缓存并在 auto 模式下立即生效。
  if (snapshot.preference !== 'auto') {
    if (source === 'portal') {
      updateSnapshot({ ...snapshot, systemScheme: scheme })
    }
    return
  }
  applyResolvedTheme('auto', scheme)
}

/** 快捷切换顺序：auto → light → dark → auto；claude → dark */
export function nextQuickThemePreference(current: ThemePreference): ThemePreference {
  if (current === 'auto') return 'light'
  if (current === 'light') return 'dark'
  if (current === 'dark') return 'auto'
  return 'dark'
}

/** 探测当前系统深浅色偏好（Tauri 命令 → 原生窗口主题 → CSS matchMedia）。 */
export async function detectSystemColorScheme(): Promise<SystemColorScheme> {
  if (isTauri()) {
    try {
      const systemTheme = await bridge.getSystemTheme()
      if (isSchemeString(systemTheme)) return systemTheme
    } catch {
      // 回退窗口主题或媒体查询
    }
    try {
      const windowTheme = await getCurrentWindow().theme()
      if (isSchemeString(windowTheme)) return windowTheme
    } catch {
      // 回退媒体查询
    }
  }
  return readMatchMediaScheme()
}

/** 幂等安装系统主题变化监听器（matchMedia + Tauri onThemeChanged + Linux Portal 事件）。 */
export function ensureSystemThemeListeners(): void {
  if (listenersInstalled) return
  listenersInstalled = true

  if (typeof window !== 'undefined' && typeof window.matchMedia === 'function') {
    const media = window.matchMedia('(prefers-color-scheme: dark)')
    const onMediaChange = (event: MediaQueryListEvent) => {
      handleSystemSchemeSignal(event.matches ? 'dark' : 'light', 'matchMedia')
    }
    if (typeof media.addEventListener === 'function') {
      media.addEventListener('change', onMediaChange)
      teardownCallbacks.push(() => media.removeEventListener('change', onMediaChange))
    } else if (typeof media.addListener === 'function') {
      media.addListener(onMediaChange)
      teardownCallbacks.push(() => media.removeListener(onMediaChange))
    }
  }

  if (isTauri()) {
    let disposed = false
    let unlistenWindow: (() => void) | null = null
    let unlistenPortal: (() => void) | null = null

    void getCurrentWindow()
      .onThemeChanged(({ payload }) => {
        if (disposed) return
        if (isSchemeString(payload)) {
          handleSystemSchemeSignal(payload, 'window')
        }
      })
      .then((fn) => {
        if (disposed) fn()
        else unlistenWindow = fn
      })
      .catch(() => {})

    void bridge
      .listen<bridge.SystemThemeChangedPayload>(
        bridge.SYSTEM_THEME_CHANGED_EVENT,
        ({ payload }) => {
          if (disposed || !payload) return
          if (isSchemeString(payload.scheme)) {
            handleSystemSchemeSignal(
              payload.scheme,
              payload.source === 'portal' ? 'portal' : 'window',
            )
          }
        },
      )
      .then((fn) => {
        if (disposed) fn()
        else unlistenPortal = fn
      })
      .catch(() => {})

    teardownCallbacks.push(() => {
      disposed = true
      unlistenWindow?.()
      unlistenPortal?.()
    })
  }
}

/** 清理已安装的系统主题监听器（主要用于单测隔离）。 */
export function disposeThemeListeners(): void {
  const callbacks = teardownCallbacks
  teardownCallbacks = []
  listenersInstalled = false
  for (const fn of callbacks) {
    try {
      fn()
    } catch {
      // ignore
    }
  }
}

/** 初始化主题：从 settings 读取偏好，探测系统深浅色并立即应用。 */
export async function initTheme(): Promise<ThemeId> {
  const saved = await getSetting(THEME_SETTING_KEY, DEFAULT_PREFERENCE).catch(
    () => DEFAULT_PREFERENCE,
  )
  const preference = normalizeThemePreference(saved)
  ensureSystemThemeListeners()
  if (preference === 'auto') {
    await syncNativeWindowTheme(null)
  }
  const systemScheme = await detectSystemColorScheme()
  return applyResolvedTheme(preference, systemScheme)
}

/** 切换主题偏好（支持 `'auto'`）并持久化。 */
export async function switchTheme(preference: ThemePreference): Promise<ThemeId> {
  const normalized = normalizeThemePreference(preference)
  ensureSystemThemeListeners()
  if (normalized === 'auto') {
    // 切回跟随系统前先解除原生窗口的主题锁定，确保随后能探测到真实 OS 主题
    await syncNativeWindowTheme(null)
  }
  const systemScheme =
    normalized === 'auto' ? await detectSystemColorScheme() : snapshot.systemScheme
  const applied = applyResolvedTheme(normalized, systemScheme)
  await setSetting(THEME_SETTING_KEY, normalized)
  return applied
}

/** 侧栏快捷循环切换主题：auto → light → dark → auto（claude → dark）。 */
export async function cycleQuickTheme(): Promise<ThemeId> {
  return switchTheme(nextQuickThemePreference(snapshot.preference))
}

/** 获取用户保存的主题偏好（可能是 `'auto'`）。 */
export function getThemePreference(): ThemePreference {
  return snapshot.preference
}

/** 获取当前实际生效的主题 ID（始终为具体 ThemeId）。 */
export function getActiveThemeId(): ThemeId {
  return snapshot.activeThemeId
}

/** 获取最近一次探测到的系统深浅色。 */
export function getSystemColorScheme(): SystemColorScheme {
  return snapshot.systemScheme
}

/** 获取不可变状态快照（供 useSyncExternalStore 使用）。 */
export function getThemeSnapshot(): ThemeSnapshot {
  return snapshot
}

/** 订阅主题状态变化。 */
export function subscribeTheme(listener: () => void): () => void {
  listeners.add(listener)
  return () => listeners.delete(listener)
}
