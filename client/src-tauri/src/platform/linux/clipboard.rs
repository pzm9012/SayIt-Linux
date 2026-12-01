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
//! 快照保文本**或图片**：只保文本的话，用户先复制了一张图片再口述，注入结束后的
//! 「恢复」会因为读不到文本而当成「原本为空」，图片被永久覆盖。

use std::sync::{Mutex, OnceLock};

/// 这个错误是否说明「常驻实例本身坏了」，需要重建连接。
///
/// `ContentNotAvailable` 是**正常**结果（剪贴板为空，或当前是图片而我们在读文本），
/// 把它当成断连去重建实例，会把实例里正持有的图片数据一起丢掉——「恢复快照」
/// 刚写回的图片会在下一次 `get_text()` 时被销毁。
fn needs_reconnect(error: &arboard::Error) -> bool {
    matches!(error, arboard::Error::Unknown { .. })
}

/// 注入前的剪贴板快照。
pub enum ClipboardSnapshot {
    Text(String),
    Image(arboard::ImageData<'static>),
    /// 原本为空，或读不到（此时不做任何还原，比乱清空安全）。
    Empty,
}

impl ClipboardSnapshot {
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }
}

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
    match guard.as_mut()?.get_text() {
        Ok(text) => Some(text),
        // 空剪贴板 / 当前是图片：不是故障，绝不能重建实例。
        Err(error) if !needs_reconnect(&error) => None,
        Err(_) => {
            // 常驻连接失效（X11 断开 / compositor 重启）：重建一次再试。
            *guard = arboard::Clipboard::new().ok();
            guard.as_mut()?.get_text().ok()
        }
    }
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

/// 写入前的剪贴板快照（文本优先，其次图片）。
pub fn snapshot() -> ClipboardSnapshot {
    let mut guard = cell().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_none() {
        *guard = arboard::Clipboard::new().ok();
    }
    let Some(clipboard) = guard.as_mut() else { return ClipboardSnapshot::Empty };
    match clipboard.get_text() {
        Ok(text) if !text.is_empty() => return ClipboardSnapshot::Text(text),
        Ok(_) => {}
        Err(error) if needs_reconnect(&error) => {
            // 连接坏了：重建一次再判断（与 get_text 的判据一致）。
            *guard = arboard::Clipboard::new().ok();
            let Some(clipboard) = guard.as_mut() else { return ClipboardSnapshot::Empty };
            if let Ok(text) = clipboard.get_text() {
                if !text.is_empty() {
                    return ClipboardSnapshot::Text(text);
                }
            }
            return snapshot_image(clipboard);
        }
        Err(_) => {}
    }
    snapshot_image(clipboard)
}

/// 读图片快照（超大图片不快照：一张 8K 截图几十 MB，为一个 500ms 的还原窗口
/// 常驻内存不划算；放弃快照只会让那张图被文本覆盖，与修改前一致）。
fn snapshot_image(clipboard: &mut arboard::Clipboard) -> ClipboardSnapshot {
    if let Ok(image) = clipboard.get_image() {
        const MAX_SNAPSHOT_BYTES: usize = 64 * 1024 * 1024;
        if image.bytes.len() > MAX_SNAPSHOT_BYTES {
            return ClipboardSnapshot::Empty;
        }
        // get_image 返回的已经是 owned 数据，直接搬走即可。
        return ClipboardSnapshot::Image(arboard::ImageData {
            width: image.width,
            height: image.height,
            bytes: image.bytes,
        });
    }
    ClipboardSnapshot::Empty
}

/// 写回图片（快照还原用）。失败时重建一次连接再试。
fn set_image(image: &arboard::ImageData<'static>) -> bool {
    let mut guard = cell().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_none() {
        *guard = arboard::Clipboard::new().ok();
    }
    // 借用而不是 clone：快照最大 64 MiB，`clone` 会整份深拷贝（还可能拷两次）。
    let borrowed = || arboard::ImageData {
        width: image.width,
        height: image.height,
        bytes: std::borrow::Cow::Borrowed(image.bytes.as_ref()),
    };
    if guard.as_mut().is_some_and(|c| c.set_image(borrowed()).is_ok()) {
        return true;
    }
    *guard = arboard::Clipboard::new().ok();
    guard.as_mut().is_some_and(|c| c.set_image(borrowed()).is_ok())
}

/// 恢复注入前的剪贴板内容。
///
/// 快照为空时不做动作：那既可能是「原本为空」也可能是「读不到」，
/// 盲目清空用户剪贴板比保留注入文本更糟。
pub fn restore(snapshot: &ClipboardSnapshot) -> bool {
    match snapshot {
        ClipboardSnapshot::Text(text) => set_text(text).is_ok(),
        ClipboardSnapshot::Image(image) => set_image(image),
        ClipboardSnapshot::Empty => true,
    }
}
