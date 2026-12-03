/**
 * 主题注册表 + 切换逻辑
 *
 * 用法：
 *   import { applyTheme, getTheme, themeList } from '@/themes'
 *   applyTheme('dark')
 */
import type { SystemColorScheme, ThemeDefinition, ThemeId, ThemePreference } from './types'
import light from './light'
import dark from './dark'
import claude from './claude'
import { getCurrentWindow, type Theme } from '@tauri-apps/api/window'
import { IS_MAC } from '@/lib/platform'

export const THEME_IDS = ['light', 'dark', 'claude'] as const satisfies readonly ThemeId[]

/** 所有已注册主题（新增主题只需在此添加一行） */
const themes: Record<ThemeId, ThemeDefinition> = {
  light,
  dark,
  claude,
}

/** 主题列表（用于 UI 渲染） */
export const themeList: ThemeDefinition[] = Object.values(themes)

export function isThemeId(value: unknown): value is ThemeId {
  return typeof value === 'string' && (THEME_IDS as readonly string[]).includes(value)
}

/**
 * 归一化持久化的主题偏好；兼容历史 `'teal-dark'` / `'teal'` / `'system'`，脏数据回落 `'auto'`。
 */
export function normalizeThemePreference(value: unknown): ThemePreference {
  if (value === 'auto' || value === 'system') return 'auto'
  if (isThemeId(value)) return value
  if (value === 'teal-dark') return 'dark'
  if (value === 'teal') return 'light'
  return 'auto'
}

/** 将主题偏好与系统深浅色解析为实际应用的 ThemeId。 */
export function resolveThemeId(
  preference: ThemePreference,
  systemScheme: SystemColorScheme,
): ThemeId {
  if (preference === 'auto') {
    return systemScheme === 'dark' ? 'dark' : 'light'
  }
  return preference
}

/** 获取主题定义，找不到则回退 light */
export function getTheme(id: string): ThemeDefinition {
  return isThemeId(id) ? themes[id] : themes.light
}

/** 当前已应用的主题 ID */
let currentThemeId: ThemeId = 'light'

/** 获取当前主题 ID */
export function getCurrentThemeId(): ThemeId {
  return currentThemeId
}

/** 默认字体（与 index.css body 一致） */
// mac：系统字体和苹方优先（否则装了 Office 的 Mac 会先命中微软雅黑）；Windows 保持原样。
const DEFAULT_FONT_BODY = IS_MAC
  ? '-apple-system, BlinkMacSystemFont, "PingFang SC", "Microsoft YaHei", "Segoe UI", Roboto, sans-serif'
  : '"Microsoft YaHei", "Segoe UI", -apple-system, BlinkMacSystemFont, Roboto, sans-serif'

function getWindowLabel(): string | null {
  try {
    return getCurrentWindow().label ?? null
  } catch {
    // 不在 Tauri 里（浏览器预览或单测）
    return null
  }
}

/**
 * 外观同步只做在主窗口里。更新通知与语音悬浮窗是透明窗口：给它们设 color-scheme 可能让
 * WebKit 把透明底画成深色底；它们也没有原生菜单，没有 setTheme 权限。
 */
function isMainWindow(): boolean {
  return getWindowLabel() === 'main'
}

function shouldSyncColorScheme(): boolean {
  const label = getWindowLabel()
  if (label !== null) return label === 'main'
  return !document.documentElement.classList.contains('update-notification-preview')
}

/** 同步主窗口原生外观；传 `null` 表示跟随系统，解除手动主题锁定。 */
export async function syncNativeWindowTheme(theme: Theme | null): Promise<void> {
  if (!isMainWindow()) return
  try {
    await getCurrentWindow().setTheme(theme)
  } catch {
    // 设置失败只影响原生滚动条/菜单的深浅色，不影响页面本身
  }
}

/**
 * 跨平台同步主窗口的原生外观（滚动条、表单控件、原生菜单与窗口装饰）。
 * 跟随系统模式下 `setTheme` 必须传 `null`，避免覆盖后阻断系统切换事件。
 */
function syncMainWindowAppearance(isDark: boolean, followSystem: boolean): void {
  if (shouldSyncColorScheme()) {
    document.documentElement.style.colorScheme = isDark ? 'dark' : 'light'
  }
  if (isMainWindow()) {
    void syncNativeWindowTheme(followSystem ? null : (isDark ? 'dark' : 'light'))
  }
}

/**
 * 应用主题：将 CSS 变量注入 :root，切换 dark class，设置字体并同步主窗口原生外观
 * @returns 实际应用的主题 ID
 */
export function applyTheme(id: string, options?: { followSystem?: boolean }): ThemeId {
  const resolvedId: ThemeId = isThemeId(id) ? id : 'light'
  const theme = themes[resolvedId]
  const root = document.documentElement

  // 注入全局变量
  const allVars = { ...theme.vars, ...(theme.extras || {}) }
  for (const [key, value] of Object.entries(allVars)) {
    root.style.setProperty(key, value)
  }

  // 切换字体
  document.body.style.fontFamily = theme.fonts?.body || DEFAULT_FONT_BODY

  // 切换 dark class（Tailwind dark: 前缀）
  if (theme.isDark) {
    root.classList.add('dark')
  } else {
    root.classList.remove('dark')
  }

  // 切换主题标识 class（方便主题特定 CSS）
  for (const t of themeList) {
    root.classList.remove(`theme-${t.id}`)
  }
  root.classList.add(`theme-${resolvedId}`)

  syncMainWindowAppearance(theme.isDark, Boolean(options?.followSystem))

  currentThemeId = resolvedId
  return resolvedId
}

export type { SystemColorScheme, ThemeDefinition, ThemeId, ThemePreference }
