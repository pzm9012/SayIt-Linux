//! evdev 物理键盘事件源支持（Wayland 会话的可选后端）。
//!
//! Wayland 原生应用的按键**不经过 XWayland**：Portal GlobalShortcuts 覆盖「组合键
//! 触发」，但**单修饰键 PTT**（如默认的右 Alt）与按键物理状态需要直读内核 evdev。
//!
//! 特征与取舍（docs/LINUX.md 的快捷键一节同源）：
//! - **只读监听**，绝不 `EVIOCGRAB`——合成器（KWin）也要读同一设备，grab 会锁死输入；
//!   因此事件无法"吞掉"，热键本身会照常透传给前台应用（单修饰键 PTT 场景下通常无感）；
//! - **需要读权限**：把用户加入 `input` 组（`sudo usermod -aG input $USER` 后重新
//!   登录）即自动启用——无需任何配置；不可读时优雅跳过，不影响其它路径；
//! - 启用后 **完全替代** X11 事件路径（否则同一物理键经两条通道进入状态机会双重
//!   触发）；XWayland 的 Esc / 卡片抓键随之失效——Wayland 原生应用由 fcitx5 桥吞
//!   Esc，XWayland 应用在录音期间按 Esc 会同时到达 SayIt 与目标应用（已知取舍）；
//! - 仅 Wayland 会话启用；X11 会话继续使用可消费事件的 X11 钩子。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use evdev::Key;

/// 物理键状态表：evdev code → 是否按下（聚合所有键盘/鼠标设备）。
/// 512 覆盖 evdev code 空间（KEY_MAX=0x2ff）。
static KEY_STATES: OnceLock<Mutex<[bool; 512]>> = OnceLock::new();
static EVDEV_ACTIVE: AtomicBool = AtomicBool::new(false);

fn key_states() -> &'static Mutex<[bool; 512]> {
    KEY_STATES.get_or_init(|| Mutex::new([false; 512]))
}

/// 事件源是否已激活（keyboard/mod.rs 据此分发物理键态查询）。
pub fn is_active() -> bool {
    EVDEV_ACTIVE.load(Ordering::SeqCst)
}

fn set_key_state(code: u16, down: bool) {
    if (code as usize) < 512 {
        let mut states = key_states().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        states[code as usize] = down;
    }
}

/// VK 是否物理按着（evdev 激活时 `is_ptt_member_physically_down` / 看门狗用）。
pub fn is_physically_down(vk: u32) -> bool {
    if !is_active() {
        return false;
    }
    let Some(code) = vk_to_evdev_code(vk) else {
        return false;
    };
    key_states().lock().unwrap_or_else(|poisoned| poisoned.into_inner())[code as usize]
}

/// VK → evdev code 反查表（`vk_for_evdev` 正向表全量反转 + 鼠标键）。
fn vk_to_evdev_code(vk: u32) -> Option<u16> {
    static REVERSE: OnceLock<HashMap<u32, u16>> = OnceLock::new();
    let map = REVERSE.get_or_init(|| {
        let mut map = HashMap::new();
        for code in 0u16..512 {
            if let Some(v) = super::keymap::vk_for_evdev(code) {
                map.entry(v).or_insert(code);
            }
        }
        map
    });
    map.get(&vk).copied()
}

/// 枚举键盘类设备（capability 含 KEY_A 的 evdev 节点）。
/// 返回 (路径, 设备名)；打开失败（权限）的节点自动跳过。
pub fn keyboard_devices() -> Vec<(PathBuf, String)> {
    let mut devices = Vec::new();
    let input_dir = Path::new("/dev/input");
    let Ok(entries) = std::fs::read_dir(input_dir) else {
        return devices;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(device) = evdev::Device::open(&path) else {
            continue; // 无读权限（未加入 input 组）或非事件节点
        };
        let is_keyboard = device
            .supported_keys()
            .is_some_and(|keys| keys.contains(Key::KEY_A));
        if !is_keyboard {
            continue;
        }
        let name = device.name().unwrap_or("<unnamed>").to_string();
        devices.push((path, name));
    }
    devices
}

/// 是否存在可读的键盘设备（决定 Wayland 会话是否启用 evdev 事件源）。
pub fn has_readable_keyboards() -> bool {
    !keyboard_devices().is_empty()
}

/// 标记事件源激活（keyboard/linux.rs 的 evdev 循环启动时调用一次）。
pub(crate) fn mark_active() {
    EVDEV_ACTIVE.store(true, Ordering::SeqCst);
}

/// 标记事件源已停止，并清空按键表。
///
/// 不清表的话，钩子重启后 `is_physically_down` 会读到上一代遗留的「按下」状态，
/// 成员看门狗据此误判组合仍在按住，导致下一次单键被拼成完整组合。
pub(crate) fn mark_inactive() {
    EVDEV_ACTIVE.store(false, Ordering::SeqCst);
    let mut states = key_states().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    states.fill(false);
}

/// 事件循环里对单个 KEY/Button 事件的记账（down / up / repeat 归一化在调用方）。
pub(crate) fn apply_key_event(code: u16, down: bool) {
    set_key_state(code, down);
}
