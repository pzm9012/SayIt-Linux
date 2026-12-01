import { describe, expect, it, vi } from 'vitest'

// 这个文件按 Linux 跑。IS_LINUX 在模块加载时就决定了加速器的归一化口径，
// 所以要在导入前替换掉平台判定。
vi.mock('@/lib/platform', () => ({ IS_MAC: false, IS_LINUX: true }))

import {
  getAcceleratorShortcutValidationError,
  pttShortcutConflictsWithAccelerator,
} from '../shortcutKeys'

describe('Linux 快捷键校验', () => {
  // 回归：Super+D 能录下来，却被当成 Windows 的 Win 键组合一律拦掉
  it('Super 组合可以绑定', () => {
    for (const combo of ['Super+D', 'Super+Space', 'Super+Shift+K', 'Super+Comma']) {
      expect(getAcceleratorShortcutValidationError(combo), combo).toBeNull()
    }
  })

  // Windows 专属的保留组合与 Linux 无关，但跨平台误配仍要拦
  it('Ctrl+Alt+Delete / Alt+F4 这类系统组合照样拦下', () => {
    for (const combo of ['Control+Alt+Delete', 'Alt+F4', 'Alt+Tab', 'Control+Escape']) {
      expect(getAcceleratorShortcutValidationError(combo), combo).not.toBeNull()
    }
  })

  // 回归：归一化把 Super 并成了 CommandOrControl（Linux 上它解析为 Ctrl），
  // 于是 Super+D 与 Ctrl+D 被当成同一个组合而误报冲突。
  it('Super 组合不与被当成 Ctrl 的 PTT 组合冲突', () => {
    expect(pttShortcutConflictsWithAccelerator('ControlLeft+KeyD', 'Super+D')).toBe(false)
    expect(pttShortcutConflictsWithAccelerator('ControlLeft+KeyD', 'Control+D')).toBe(true)
  })
})
