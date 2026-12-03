//! Linux 桌面集成（X11 / KDE Wayland + Fcitx5），移植方案见 docs/LINUX.md。
//!
//! 与 `macos` 子模块同一隔离模式：所有底层系统交互收口在这里，业务模块只通过
//! 各自的 `#[cfg(target_os = "linux")]` 分支调用。各子模块职责：
//!
//! - [`x11`]：X11 会话的键盘事件源（XInput2 原始事件 / XGrabKey）、XTEST 合成按键、
//!   EWMH 前台窗口读取、XRandR 显示器坐标。
//! - [`keymap`]：X11 KeySym / evdev 键码 → 统一 Windows VK 键 ID 的映射。
//! - [`webkit`]：WebKitGTK permission-request 处理（`getUserMedia` 麦克风自动放行）。
//! - [`audio`]：PipeWire (`wpctl`) / PulseAudio (`pactl`) 静音恢复与采集端点枚举。
//! - [`clipboard`]：剪贴板读写与快照恢复（arboard，Wayland 走 data-control 协议）。
//! - [`fcitx5`]：D-Bus 客户端，对接 fcitx5-sayit 插件（文本上屏 / 预编辑 / 上下文）。
//! - [`wayland`]：Wayland 会话的 Portal GlobalShortcuts（组合键注册 / 重绑 / 事件分发）。
//! - [`evdev`]：物理键盘/鼠标只读监听（Wayland 可选后端，单修饰键 PTT 与物理键态）。
//! - [`notify`]：启动故障的用户提示（`notify-send` / `zenity` 回退）。
//! - [`theme`]：XDG Desktop Portal `color-scheme` 读取与变更监听。

pub mod audio;
pub mod capture;
pub mod clipboard;
#[cfg(target_os = "linux")]
pub mod evdev;
pub mod fcitx5;
pub mod keymap;
pub mod notify;
pub mod theme;
pub mod wayland;
pub mod webkit;
pub mod x11;

/// X11 与 Wayland 会话探测。未知时按 x11 处理（XWayland 下 X11 工具仍可用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionKind {
    X11,
    Wayland,
    Unknown,
}

impl SessionKind {
    /// 读取 `XDG_SESSION_TYPE`；兼容旧环境读取 `WAYLAND_DISPLAY` / `DISPLAY` 兜底。
    pub fn detect() -> Self {
        match std::env::var("XDG_SESSION_TYPE").unwrap_or_default().to_lowercase().as_str() {
            "x11" => SessionKind::X11,
            "wayland" => SessionKind::Wayland,
            _ => {
                if std::env::var_os("WAYLAND_DISPLAY").is_some() {
                    SessionKind::Wayland
                } else if std::env::var_os("DISPLAY").is_some() {
                    SessionKind::X11
                } else {
                    SessionKind::Unknown
                }
            }
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SessionKind::X11 => "x11",
            SessionKind::Wayland => "wayland",
            SessionKind::Unknown => "unknown",
        }
    }
}

/// 桌面环境（`XDG_CURRENT_DESKTOP`，如 "KDE" / "GNOME"），供诊断输出。
pub fn desktop_environment() -> String {
    std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default()
}
