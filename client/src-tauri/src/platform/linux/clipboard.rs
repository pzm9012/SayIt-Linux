//! 剪贴板读写与快照恢复（arboard）。
//!
//! X11 上 arboard 走 X11 剪贴板协议；Wayland 上启用 `wayland-data-control` feature，
//! 走 wl-data-control 协议。
//!
//! ⚠️ `arboard::Clipboard` 必须**常驻复用**：每次 set_text 新建一个临时实例再
//! drop，等于立刻销毁 Selection / data-control 的持有者——剪贴板管理器不在时，
//! 写进去的内容会随之消失（Wayland 尤其明显）。这里用全局 `OnceLock` 持有，
//! 出错时重建一次。
//!
//! 快照只保文本（inject/linux.rs 的恢复也只还原文本）：粘贴目标程序要的是文本，
//! 全格式字节快照在 Linux 下没有对应通道。

use std::sync::{Mutex, OnceLock};

/// 恢复快照：注入前的剪贴板文本。None = 原本为空或读不到。
pub type ClipboardSnapshot = Option<String>;

static CLIPBOARD: OnceLock<Mutex<Option<arboard::Clipboard>>> = OnceLock::new();

fn cell() -> &'static Mutex<Option<arboard::Clipboard>> {
    CLIPBOARD.get_or_init(|| Mutex::new(None))
}

/// 读取当前剪贴板文本。工具不可用 / 无内容时返回 None。
pub fn get_text() -> Option<String> {
    let mut guard = cell().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_none() {
        *guard = arboard::Clipboard::new().ok();
    }
    guard.as_mut()?.get_text().ok()
}

/// 写入文本。返回 Ok(()) 表示已写入。
pub fn set_text(text: &str) -> Result<(), String> {
    let mut guard = cell().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_none() {
        *guard = Some(
            arboard::Clipboard::new().map_err(|e| format!("clipboard open: {e}"))?,
        );
    }
    let clipboard = guard.as_mut().ok_or_else(|| "clipboard unavailable".to_string())?;
    if clipboard.set_text(text.to_string()).is_ok() {
        return Ok(());
    }
    // 常驻连接可能因 X11 断开 / compositor 重启而失效：重建一次再试。
    *guard = None;
    let mut fresh = arboard::Clipboard::new().map_err(|e| format!("clipboard reopen: {e}"))?;
    fresh
        .set_text(text.to_string())
        .map_err(|e| format!("clipboard set: {e}"))?;
    *guard = Some(fresh);
    Ok(())
}

/// 写入前的文本快照。
pub fn snapshot() -> ClipboardSnapshot {
    get_text()
}

/// 恢复注入前的剪贴板内容。
///
/// 快照为 `None` 时不做动作：那既可能是「原本为空」也可能是「读不到」，
/// 盲目清空用户剪贴板比保留注入文本更糟。
pub fn restore(snapshot: &ClipboardSnapshot) -> bool {
    match snapshot {
        Some(text) => set_text(text).is_ok(),
        None => true,
    }
}
