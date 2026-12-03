import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

const state = vi.hoisted(() => ({
  isTauri: true,
  windowLabel: 'main',
  windowTheme: 'light' as 'light' | 'dark' | null,
  systemTheme: 'light' as 'light' | 'dark' | null,
  mediaMatches: false,
  settings: new Map<string, unknown>(),
  setThemeCalls: [] as Array<'light' | 'dark' | null>,
  mediaListeners: new Set<(event: { matches: boolean }) => void>(),
  windowThemeListeners: new Set<(event: { payload: 'light' | 'dark' }) => void>(),
  portalListeners: new Set<(event: { payload: { scheme: 'light' | 'dark'; source: 'portal' | 'window' } }) => void>(),
}))

vi.mock('@tauri-apps/api/core', () => ({
  isTauri: vi.fn(() => state.isTauri),
}))

vi.mock('@tauri-apps/api/window', () => ({
  getCurrentWindow: vi.fn(() => ({
    label: state.windowLabel,
    theme: vi.fn(async () => state.windowTheme),
    setTheme: vi.fn(async (theme: 'light' | 'dark' | null) => {
      state.setThemeCalls.push(theme)
      // 模拟原生窗口行为：固定主题时 window.theme() 会返回被锁定的值，传 null 时恢复系统主题
      if (theme === 'light' || theme === 'dark') {
        state.windowTheme = theme
      } else {
        state.windowTheme = state.systemTheme ?? (state.mediaMatches ? 'dark' : 'light')
      }
    }),
    onThemeChanged: vi.fn(async (cb: (event: { payload: 'light' | 'dark' }) => void) => {
      state.windowThemeListeners.add(cb)
      return () => {
        state.windowThemeListeners.delete(cb)
      }
    }),
  })),
}))

vi.mock('@/services/store', () => ({
  getSetting: vi.fn(async (key: string, fallback?: unknown) =>
    state.settings.has(key) ? state.settings.get(key) : fallback,
  ),
  setSetting: vi.fn(async (key: string, value: unknown) => {
    state.settings.set(key, value)
  }),
}))

vi.mock('@/services/bridge', () => ({
  SYSTEM_THEME_CHANGED_EVENT: 'system-theme-changed',
  getSystemTheme: vi.fn(async () => state.systemTheme),
  listen: vi.fn(
    async (
      event: string,
      cb: (event: { payload: { scheme: 'light' | 'dark'; source: 'portal' | 'window' } }) => void,
    ) => {
      if (event === 'system-theme-changed') {
        state.portalListeners.add(cb)
      }
      return () => {
        state.portalListeners.delete(cb)
      }
    },
  ),
}))

interface FakeRoot {
  classSet: Set<string>
  styleProps: Map<string, string>
  classList: {
    add: (...tokens: string[]) => void
    remove: (...tokens: string[]) => void
    contains: (token: string) => boolean
  }
  style: {
    colorScheme: string
    setProperty: (key: string, value: string) => void
    getPropertyValue: (key: string) => string
  }
}

function createFakeDom() {
  const classSet = new Set<string>()
  const styleProps = new Map<string, string>()

  const root: FakeRoot = {
    classSet,
    styleProps,
    classList: {
      add: (...tokens: string[]) => tokens.forEach((t) => classSet.add(t)),
      remove: (...tokens: string[]) => tokens.forEach((t) => classSet.delete(t)),
      contains: (token: string) => classSet.has(token),
    },
    style: {
      colorScheme: '',
      setProperty: (key: string, value: string) => styleProps.set(key, value),
      getPropertyValue: (key: string) => styleProps.get(key) ?? '',
    },
  }

  const fakeDocument = {
    documentElement: root,
    body: {
      style: {
        fontFamily: '',
      },
    },
  }

  const fakeWindow = {
    matchMedia: vi.fn(() => ({
      get matches() {
        return state.mediaMatches
      },
      addEventListener: (_type: string, cb: (event: { matches: boolean }) => void) => {
        state.mediaListeners.add(cb)
      },
      removeEventListener: (_type: string, cb: (event: { matches: boolean }) => void) => {
        state.mediaListeners.delete(cb)
      },
    })),
  }

  vi.stubGlobal('document', fakeDocument)
  vi.stubGlobal('window', fakeWindow)

  return { root, fakeDocument, fakeWindow }
}

function emitMediaChange(dark: boolean) {
  state.mediaMatches = dark
  for (const cb of state.mediaListeners) {
    cb({ matches: dark })
  }
}

function emitWindowThemeChange(scheme: 'light' | 'dark') {
  for (const cb of state.windowThemeListeners) {
    cb({ payload: scheme })
  }
}

function emitPortalThemeChange(scheme: 'light' | 'dark') {
  state.systemTheme = scheme
  for (const cb of state.portalListeners) {
    cb({ payload: { scheme, source: 'portal' } })
  }
}

import {
  applyTheme,
  normalizeThemePreference,
  resolveThemeId,
} from '@/themes'
import {
  cycleQuickTheme,
  detectSystemColorScheme,
  disposeThemeListeners,
  getActiveThemeId,
  getSystemColorScheme,
  getThemePreference,
  getThemeSnapshot,
  initTheme,
  nextQuickThemePreference,
  subscribeTheme,
  switchTheme,
} from '../theme'

describe('主题偏好与解析纯函数', () => {
  it('normalizeThemePreference 兼容历史主题、auto/system 并兜底脏值', () => {
    expect(normalizeThemePreference('auto')).toBe('auto')
    expect(normalizeThemePreference('system')).toBe('auto')
    expect(normalizeThemePreference('light')).toBe('light')
    expect(normalizeThemePreference('dark')).toBe('dark')
    expect(normalizeThemePreference('claude')).toBe('claude')
    expect(normalizeThemePreference('teal-dark')).toBe('dark')
    expect(normalizeThemePreference('teal')).toBe('light')

    for (const bad of ['', null, undefined, 123, {}, 'unknown']) {
      expect(normalizeThemePreference(bad)).toBe('auto')
    }
  })

  it('resolveThemeId 在 auto 下跟随系统，显式主题不受系统影响', () => {
    expect(resolveThemeId('auto', 'dark')).toBe('dark')
    expect(resolveThemeId('auto', 'light')).toBe('light')
    expect(resolveThemeId('light', 'dark')).toBe('light')
    expect(resolveThemeId('dark', 'light')).toBe('dark')
    expect(resolveThemeId('claude', 'dark')).toBe('claude')
  })

  it('nextQuickThemePreference 按 auto → light → dark → auto 循环（claude → dark）', () => {
    expect(nextQuickThemePreference('auto')).toBe('light')
    expect(nextQuickThemePreference('light')).toBe('dark')
    expect(nextQuickThemePreference('dark')).toBe('auto')
    expect(nextQuickThemePreference('claude')).toBe('dark')
  })
})

describe('主题 store 与系统联动', () => {
  let fakeRoot: FakeRoot

  beforeEach(() => {
    state.isTauri = true
    state.windowLabel = 'main'
    state.windowTheme = 'light'
    state.systemTheme = 'light'
    state.mediaMatches = false
    state.settings.clear()
    state.setThemeCalls = []
    state.mediaListeners.clear()
    state.windowThemeListeners.clear()
    state.portalListeners.clear()
    fakeRoot = createFakeDom().root
  })

  afterEach(() => {
    disposeThemeListeners()
    vi.unstubAllGlobals()
  })

  it('冷启动默认 auto 跟随系统深色：应用 dark 变量、.dark 类，主窗口 setTheme(null)', async () => {
    state.systemTheme = 'dark'

    const applied = await initTheme()

    expect(applied).toBe('dark')
    expect(getThemePreference()).toBe('auto')
    expect(getActiveThemeId()).toBe('dark')
    expect(getSystemColorScheme()).toBe('dark')
    expect(fakeRoot.classList.contains('dark')).toBe(true)
    expect(fakeRoot.classList.contains('theme-dark')).toBe(true)
    expect(fakeRoot.style.colorScheme).toBe('dark')
    expect(fakeRoot.style.getPropertyValue('--background')).toBe('0 0% 12%')
    expect(state.setThemeCalls).toEqual([null, null])
  })

  it('冷启动默认 auto 跟随系统浅色：移除 .dark 并同步 colorScheme', async () => {
    state.systemTheme = 'light'

    const applied = await initTheme()

    expect(applied).toBe('light')
    expect(getThemePreference()).toBe('auto')
    expect(getActiveThemeId()).toBe('light')
    expect(fakeRoot.classList.contains('dark')).toBe(false)
    expect(fakeRoot.classList.contains('theme-light')).toBe(true)
    expect(fakeRoot.style.colorScheme).toBe('light')
  })

  it('getSystemTheme 返回 null 时依次回退窗口主题与 matchMedia', async () => {
    state.systemTheme = null
    state.windowTheme = 'dark'
    expect(await detectSystemColorScheme()).toBe('dark')

    state.windowTheme = null
    state.mediaMatches = true
    expect(await detectSystemColorScheme()).toBe('dark')

    state.isTauri = false
    state.mediaMatches = false
    expect(await detectSystemColorScheme()).toBe('light')
  })

  it('切换显式主题时锁住窗口外观并持久化；切回 auto 时先 setTheme(null) 再读真实系统主题', async () => {
    state.systemTheme = 'light'
    await initTheme()
    state.setThemeCalls = []

    await switchTheme('dark')
    expect(getThemePreference()).toBe('dark')
    expect(getActiveThemeId()).toBe('dark')
    expect(state.settings.get('theme')).toBe('dark')
    expect(state.setThemeCalls).toEqual(['dark'])
    // 窗口曾被锁定在 dark，此时真实系统仍然是 light
    expect(state.windowTheme).toBe('dark')

    state.systemTheme = null
    await switchTheme('auto')
    expect(state.setThemeCalls).toEqual(['dark', null, null])
    expect(getThemePreference()).toBe('auto')
    expect(getActiveThemeId()).toBe('light')
    expect(fakeRoot.classList.contains('dark')).toBe(false)
    expect(state.settings.get('theme')).toBe('auto')
  })

  it('响应 matchMedia / onThemeChanged / Linux Portal 动态事件实时切换并通知订阅者', async () => {
    state.systemTheme = 'light'
    await initTheme()

    const listener = vi.fn()
    const unsubscribe = subscribeTheme(listener)

    emitMediaChange(true)
    expect(getActiveThemeId()).toBe('dark')
    expect(fakeRoot.classList.contains('dark')).toBe(true)
    expect(listener).toHaveBeenCalledTimes(1)

    emitWindowThemeChange('light')
    expect(getActiveThemeId()).toBe('light')
    expect(fakeRoot.classList.contains('dark')).toBe(false)
    expect(listener).toHaveBeenCalledTimes(2)

    emitPortalThemeChange('dark')
    expect(getActiveThemeId()).toBe('dark')
    expect(fakeRoot.classList.contains('dark')).toBe(true)
    expect(listener).toHaveBeenCalledTimes(3)

    unsubscribe()
  })

  it('显式主题下忽略 matchMedia/window 回声，仅保留 Portal 的系统偏好更新', async () => {
    state.systemTheme = 'light'
    await initTheme()
    await switchTheme('claude')

    emitMediaChange(true)
    emitWindowThemeChange('dark')
    expect(getActiveThemeId()).toBe('claude')
    expect(getSystemColorScheme()).toBe('light')

    emitPortalThemeChange('dark')
    expect(getActiveThemeId()).toBe('claude')
    expect(getSystemColorScheme()).toBe('dark')
  })

  it('cycleQuickTheme 与 getThemeSnapshot 引用稳定且 getActiveThemeId 永不返回 auto', async () => {
    state.systemTheme = 'light'
    await initTheme()

    const snap1 = getThemeSnapshot()
    const snap2 = getThemeSnapshot()
    expect(snap1).toBe(snap2)
    expect(snap1.preference).toBe('auto')
    expect(getActiveThemeId()).toBe('light')

    await cycleQuickTheme()
    expect(getThemeSnapshot().preference).toBe('light')
    await cycleQuickTheme()
    expect(getThemeSnapshot().preference).toBe('dark')
    await cycleQuickTheme()
    expect(getThemeSnapshot().preference).toBe('auto')
  })

  it('透明子窗口（update-notification / overlay）不修改 colorScheme 也不调用 setTheme', () => {
    state.windowLabel = 'update-notification'
    applyTheme('dark')
    expect(fakeRoot.classList.contains('dark')).toBe(true)
    expect(fakeRoot.style.colorScheme).toBe('')
    expect(state.setThemeCalls).toEqual([])

    state.windowLabel = 'overlay'
    applyTheme('light')
    expect(fakeRoot.classList.contains('dark')).toBe(false)
    expect(fakeRoot.style.colorScheme).toBe('')
    expect(state.setThemeCalls).toEqual([])
  })
})
