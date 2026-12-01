//! Linux 前台上下文：X11 EWMH（pid / 进程名 / WM_CLASS / 窗口标题）+ XRandR 显示器坐标。
//!
//! X11 拿不到跨进程的控件级信息（焦点元素 / caret / 正文），这些能力在 Linux 上由
//! Fcitx5 桥接提供（Phase 2，`GetContext`）：正文前后文、选区、密码框判定、
//! `has_caret`（输入焦点）。此处只填窗口级 AppContext 字段 —— 前端按应用规则
//! 匹配吃的就是 processName / windowTitle / windowClass，足够路由。
//!
//! Wayland 纯会话（无 XWayland 或连不上）返回只带 reason 的空上下文，
//! 按应用规则平滑降级为全局默认规则。

use super::{AppContext, MonitorBounds};
use x11rb::protocol::xproto::ConnectionExt as _;

pub fn capture_context_with_text(reason: &str, include_text_context: bool) -> AppContext {
    let started = std::time::Instant::now();
    let mut ctx = AppContext {
        reason: reason.to_string(),
        timestamp: chrono::Utc::now().timestamp_millis(),
        ..Default::default()
    };

    // 纯 Wayland（无 XWayland、DISPLAY 为空）连不上 X11，但 fcitx5 桥仍能给出
    // program / 密码框 / 前后文——那是 Wayland 下唯一的上下文来源。以前这里直接
    // `return ctx`，把密码框判定和正文一起丢了。
    let client = crate::platform::linux::x11::X11Client::connect().ok();
    let info = client
        .as_ref()
        .map(|client| client.active_window_info())
        .unwrap_or_default();
    // _NET_ACTIVE_WINDOW 为空 = 焦点在 Wayland 原生窗口上（X11 看不到）。
    // 此时**不能直接返回**：fcitx5 仍能给出 program / 密码框 / 前后文，
    // 那是 Wayland 下唯一可用的上下文来源（此前这里 return 掉，导致
    // Wayland 场景下 is_password / 正文/光标信号全部丢失）。
    let x11_has_window =
        !(info.pid == 0 && info.window_class.is_empty() && info.window_title.is_empty());

    if x11_has_window {
        ctx.hwnd = info.pid.to_string();
        ctx.pid = info.pid;
        ctx.process_name = info.process_name;
        ctx.window_title = info.window_title;
        ctx.window_class = info.window_class;
        // Linux 上窗口级探测即视为可用输入目标（正文/密码框信号由 fcitx5 提供）
        ctx.is_enabled = true;
    }

    // ── Fcitx5 桥优先：has_focus → 输入焦点在（caret 信号）、密码框屏蔽、前后文 ──
    // 窗口级字段（标题/类名/pid）仍以 EWMH 为准（fcitx5 的 program 常是 app id，
    // 与前端的按应用规则匹配用的 processName 不一定一致）。
    if let Some(fctx) = crate::platform::linux::fcitx5::get_context() {
        if fctx.has_focus {
            if !x11_has_window {
                // Wayland 原生窗口：用 fcitx5 的 program 顶上 processName，
                // 让前端「按应用规则」仍能匹配；pid 保持 0（Wayland 拿不到）。
                ctx.process_name = fctx.program.clone();
                ctx.is_enabled = true;
            }
            ctx.has_caret = true;
            ctx.is_password = fctx.is_password;
            if fctx.is_password {
                // 密码框：绝不让正文发往云端 AI —— 清空上下文并标注原因。
                ctx.text_context = None;
                if include_text_context {
                    ctx.text_context_diag = Some(super::text_diag("password", None, started));
                }
                return ctx;
            }
            // 用户关掉「上下文感知」时只填窗口级/焦点/密码框字段，绝不把编辑器
            // 正文读出来返回（契约见 context/mod.rs 的 include_text_context）。
            if include_text_context && fctx.has_surrounding {
                ctx.text_context = Some(super::TextContext {
                    source: "fcitx5_surrounding".to_string(),
                    text_before: fctx.text_before,
                    selected_text: fctx.selected_text,
                    text_after: fctx.text_after,
                    selection_truncated: fctx.selection_truncated,
                });
                ctx.text_context_diag = Some(super::text_diag("captured", None, started));
                return ctx;
            }
        }
    }

    if include_text_context {
        // 稳定原因码沿用 Windows 契约：无 fcitx5（或无聚焦）时无正文通道
        let code = if x11_has_window { "no_text_pattern" } else { "no_foreground" };
        ctx.text_context_diag = Some(super::text_diag(code, None, started));
    }
    ctx
}

/// 前台窗口所在显示器的几何（CRTC，物理像素）。
///
/// 走共享连接：悬浮窗显示期间每 400ms 会被调一次（指针优先时的兜底），而新建一条
/// X 连接要额外做版本协商、设备查询、键位表与修饰表读取。
pub fn capture_foreground_monitor() -> Option<MonitorBounds> {
    crate::platform::linux::x11::with_shared_client(foreground_monitor_with).flatten()
}

fn foreground_monitor_with(
    client: &crate::platform::linux::x11::X11Client,
) -> Option<MonitorBounds> {
    let window = client.active_window()?;
    let geometry = client.conn().get_geometry(window).ok()?.reply().ok()?;
    let pos = client
        .conn()
        .translate_coordinates(window, client.root(), 0, 0)
        .ok()?
        .reply()
        .ok()?;
    // 用窗口中心点匹配所在显示器（左上角可能落在多屏缝隙里）。
    let center_x = pos.dst_x as i32 + geometry.width as i32 / 2;
    let center_y = pos.dst_y as i32 + geometry.height as i32 / 2;
    client
        .monitors()
        .into_iter()
        .find(|m| m.left <= center_x && center_x < m.right && m.top <= center_y && center_y < m.bottom)
        .or_else(|| client.monitors().into_iter().next())
}

/// 鼠标指针所在显示器的几何。悬浮窗跟着指针走（与 Windows 行为一致）。
pub fn capture_cursor_monitor() -> Option<MonitorBounds> {
    crate::platform::linux::x11::with_shared_client(|client| {
        let (x, y) = client.pointer_position()?;
        client
            .monitors()
            .into_iter()
            .find(|m| m.left <= x && x < m.right && m.top <= y && y < m.bottom)
            .or_else(|| client.monitors().into_iter().next())
    })
    .flatten()
}
