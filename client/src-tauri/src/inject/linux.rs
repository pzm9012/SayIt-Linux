//! Linux 文字插入（X11 会话）：写剪贴板 → XTEST 模拟 Ctrl+V → 延时还原剪贴板。
//!
//! 与 Windows/mac 的对应关系：
//! - Windows 先试 WM_PASTE 直发控件、再退 SendInput Ctrl+V；Linux 没有「跨进程直发
//!   粘贴消息」的通用通道，统一用 XTEST 合成 Ctrl+V（终端里的 TUI 也能用：粘贴由
//!   终端程序自己处理，不需要 conhost 那条特殊路径）。
//! - 剪贴板保护：插入前拍文本快照，粘贴后 500 ms 若剪贴板仍是注入文本就还原
//!   （对照 mac 的 pasteboard_changeCount / Windows 的 ClipboardRestoreGuard）。
//! - 没有「抢前台」：悬浮窗不激活，焦点一直在目标程序。插入前若前台程序已经不是
//!   录音开始时那个（用户切走了），不硬往新窗口里插，交给兜底卡片。
//! - 终端程序粘贴用 Ctrl+Shift+V（GNOME Terminal / Konsole 等把 Ctrl+V 留给了别的
//!   语义或没有绑定，Shift 区分「输入 Ctrl 字符」与「粘贴」是终端惯例）。
//!
//! Wayland 会话没有 XTEST：Phase 2 接入 fcitx5 的 CommitText 后走 D-Bus 上屏，
//! 无 fcitx5 时降级为「复制到剪贴板」结果卡片（Phase 3 Portal 范围）。

use super::InjectResult;
use crate::commands::system::write_log_line;
use crate::platform::linux::{clipboard, x11};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// 每次粘贴递增。旧的还原线程看到新一代粘贴就放弃，避免覆盖新内容。
static PASTE_GENERATION: AtomicU64 = AtomicU64::new(0);

/// 还原前等多久。目标程序在处理 Ctrl+V 事件时才读剪贴板，Electron / 浏览器异步读，
/// 太早还原会让它读到旧内容（与 mac 的 500 ms 对齐）。
const RESTORE_DELAY: Duration = Duration::from_millis(500);

/// 用 Ctrl+Shift+V 粘贴的终端程序（process_name，来自 /proc/<pid>/comm）。
/// 长名用 contains 匹配；短名必须精确——contains("st") 会命中 steam /
/// systemsettings 这类无关进程，给它们发 Ctrl+Shift+V。
const TERMINAL_PROCESSES: &[&str] = &[
    "alacritty", "kitty", "wezterm", "konsole", "gnome-terminal-",
    "foot", "footclient", "ghostty", "urxvt", "urxvtd", "xterm",
    "terminator", "tilix", "qterminal", "lxterminal", "xfce4-terminal", "deepin-terminal",
    "ptyxis", "yakuake",
];
/// 过短、contains 会误伤的终端名走精确匹配。
///
/// `/proc/<pid>/comm` 只保留 15 字节，所以更长的名字**永远**不会命中：
/// 以前列表里的 "gnome-terminal-server"（20 字节）是死条目，"gnome-terminal-"
/// 本身就覆盖了它。
const TERMINAL_EXACT_NAMES: &[&str] = &["st", "st-256color", "console", "kgx"];

fn result(ok: bool, strategy: &str, reason: Option<&str>, detail: String) -> InjectResult {
    InjectResult {
        ok,
        strategy: Some(strategy.to_string()),
        reason: reason.map(str::to_string),
        detail: Some(detail),
        uncertain: false,
    }
}

fn is_terminal_process(process_name: &str) -> bool {
    let name = process_name.to_lowercase();
    if TERMINAL_EXACT_NAMES.iter().any(|n| name == *n) {
        return true;
    }
    TERMINAL_PROCESSES.iter().any(|token| name.contains(token))
}

/// 试 fcitx5 的 CommitText。失败时把原因和**当时的 fcitx5 上下文快照**一起写进
/// 日志——「桥不可达」与「有桥但没有聚焦输入上下文」的诊断结论完全不同：
/// 前者是插件/进程问题，后者说明目标应用没接 fcitx5（换应用或检查 IM 模块）。
fn try_fcitx5_commit(text: &str, stage: &str) -> bool {
    match crate::platform::linux::fcitx5::commit_text(text) {
        Ok(()) => {
            write_log_line(&format!(
                "[RUST] [inject] fcitx5 commit ok stage={stage} textLen={}", text.len()
            ));
            true
        }
        Err(reason) => {
            // 超时说明桥本身没回应：再去 GetContext 只会再等一个 300ms，
            // 把注入路径从 300ms 拖成 600ms。
            let snapshot = if reason.contains("timeout") {
                "bridge timeout".to_string()
            } else {
                crate::platform::linux::fcitx5::get_context()
                    .map(|c| format!(
                        "hasFocus={} program={:?} isPassword={} hasSurrounding={}",
                        c.has_focus, c.program, c.is_password, c.has_surrounding
                    ))
                    .unwrap_or_else(|| "bridge unreachable".to_string())
            };
            write_log_line(&format!(
                "[RUST] [inject] fcitx5 commit failed stage={stage} reason={reason} {snapshot}"
            ));
            false
        }
    }
}

/// 策略 3：Wayland 上无 fcitx5 可用时的兜底——文本保留在剪贴板（wayland-data-control
/// 后端由后台进程持续提供内容，不随失焦丢失），前端展示「已复制」结果卡。
fn clipboard_only_result(paste_id: u64, text: &str, text_len_hint: usize) -> InjectResult {
    if let Err(why) = clipboard::set_text(text) {
        return result(
            false,
            "clipboard_only",
            Some("clipboard_blocked"),
            format!("pasteId={paste_id} {why}"),
        );
    }
    result(
        false,
        "clipboard_only",
        Some("no_fcitx5_wayland"),
        format!("pasteId={paste_id} textLen={text_len_hint}"),
    )
}

/// 粘贴后延时还原剪贴板（独立线程，不拖慢插字）。
/// 还原条件：剪贴板当前文本仍是我们写入的那份（用户或目标程序改写过就不动）。
fn schedule_restore(paste_id: u64, written_text: String, snapshot: clipboard::ClipboardSnapshot) {
    let scheduled_at = Instant::now();
    std::thread::spawn(move || {
        std::thread::sleep(RESTORE_DELAY);
        let elapsed_ms = scheduled_at.elapsed().as_millis();
        if PASTE_GENERATION.load(Ordering::Acquire) != paste_id {
            write_log_line(&format!(
                "[RUST] [inject] clipboard restore skipped pasteId={paste_id} reason=superseded elapsedMs={elapsed_ms}"
            ));
            return;
        }
        let current = clipboard::get_text();
        if current.as_deref() != Some(written_text.as_str()) {
            write_log_line(&format!(
                "[RUST] [inject] clipboard restore skipped pasteId={paste_id} reason=clipboard_changed elapsedMs={elapsed_ms}"
            ));
            return;
        }
        let restored = clipboard::restore(&snapshot);
        write_log_line(&format!(
            "[RUST] [inject] clipboard restore finished pasteId={paste_id} restored={restored} hadSnapshot={} elapsedMs={elapsed_ms}",
            !snapshot.is_empty(),
        ));
    });
}

fn do_inject(text: &str, target_pid: u32, restore_clipboard: bool) -> InjectResult {
    // 空串：什么上屏策略都不该跑。否则会往剪贴板写空串、再合成一次 Ctrl+V，
    // 把用户原本的剪贴板内容和目标程序里选中的内容一起毁掉。
    if text.is_empty() {
        return result(false, "noop", Some("empty_text"), "textLen=0".to_string());
    }
    let paste_id = PASTE_GENERATION.fetch_add(1, Ordering::AcqRel) + 1;

    // 先确认前台还是录音开始时那个程序：转写要几秒，用户完全可能已经切到别的
    // 窗口。这个校验必须在**任何**上屏策略之前——包括策略 1：CommitText 是交给
    // fcitx5 当前聚焦的输入上下文，切窗后它会直接落到新窗口里。
    let client = x11::X11Client::connect().ok();
    let info = client
        .as_ref()
        .map(|client| client.active_window_info())
        .unwrap_or_default();
    let frontmost_pid = info.pid;
    if target_pid > 0 && frontmost_pid > 0 && frontmost_pid != target_pid {
        write_log_line(&format!(
            "[RUST] [inject] foreground changed pasteId={paste_id} target_pid={target_pid} frontmost_pid={frontmost_pid} frontmost={}",
            info.process_name
        ));
        return result(
            false,
            "clipboard_paste",
            Some("foreground_changed"),
            format!("pasteId={paste_id} targetPid={target_pid} frontmostPid={frontmost_pid}"),
        );
    }

    // ── 策略 1：Fcitx5 原生提交（X11 & Wayland 通用，第一优先级）──
    // 在运行 Fcitx5 的环境里，XTEST 逐字敲击/剪贴板粘贴都会被 IME 拦截或改写；
    // CommitText 直接经输入上下文上屏，绕开 IME 状态，无乱码无吞字。
    // 超时 300ms；桥未装 / fcitx5 未运行 / 无聚焦输入框时落空，走剪贴板链路。
    if try_fcitx5_commit(text, "x11_focus") {
        return result(
            true,
            "fcitx5_commit",
            None,
            format!("pasteId={paste_id} textLen={}", text.len()),
        );
    }

    // ── 策略 2/3：剪贴板 + 粘贴（X11）；Wayland 无 fcitx5 时只保留剪贴板 ──
    // XTEST 合成按键需要 X 连接；Wayland 纯会话连不上。
    let Some(client) = client else {
        // Wayland：把文本留在剪贴板（arboard 的 wayland-data-control 后端由后台
        // 进程持续提供内容，不随失焦丢失），前端展示「已复制到剪贴板」结果卡。
        write_log_line(&format!(
            "[RUST] [inject] no x11 session pasteId={paste_id} strategy=clipboard_only"
        ));
        return clipboard_only_result(paste_id, text, text.len());
    };

    // Wayland 会话下，XWayland 的 _NET_ACTIVE_WINDOW 若为空说明焦点在 Wayland 原生
    // 窗口上——XTEST 合成按键到不了那里（只能进 XWayland 客户端），盲发会假成功。
    // 此时保留剪贴板，交给前端「已复制」结果卡；真正上屏靠 fcitx5 桥（策略 1）。
    if frontmost_pid == 0 && info.window_class.is_empty() && info.window_title.is_empty() {
        if crate::platform::linux::SessionKind::detect()
            == crate::platform::linux::SessionKind::Wayland
        {
            write_log_line(&format!(
                "[RUST] [inject] wayland-native target pasteId={paste_id} strategy=clipboard_only"
            ));
            return clipboard_only_result(paste_id, text, text.len());
        }
    }

    let snapshot = if restore_clipboard {
        clipboard::snapshot()
    } else {
        clipboard::ClipboardSnapshot::Empty
    };

    if let Err(why) = clipboard::set_text(text) {
        write_log_line(&format!("[RUST] [inject] clipboard write failed pasteId={paste_id} {why}"));
        return result(false, "clipboard", Some("clipboard_blocked"), format!("pasteId={paste_id} {why}"));
    }
    let clipboard_matches = clipboard::get_text().as_deref() == Some(text);
    write_log_line(&format!(
        "[RUST] [inject] clipboard write ok pasteId={paste_id} utf8Len={} clipboardMatches={clipboard_matches} restoreRequested={restore_clipboard}",
        text.len(),
    ));

    // XTEST 发 Ctrl+V；终端发 Ctrl+Shift+V。
    let paste_result = if is_terminal_process(&info.process_name) {
        client.fake_combo(&[0xA2, 0xA0], 0x56) // LeftCtrl + LeftShift + V
    } else {
        client.fake_combo(&[0xA2], 0x56) // LeftCtrl + V
    };

    match paste_result {
        Ok(()) => {
            // 只有粘贴真的发出去了才排还原：合成 Ctrl+V 失败时还原会把刚写进去的
            // 文本也清掉，用户拿到的是一张「失败」卡 + 空剪贴板，连手动粘贴都不行。
            if restore_clipboard {
                schedule_restore(paste_id, text.to_string(), snapshot);
            }
            result(
                true,
                "clipboard_paste",
                None,
                format!(
                    "pasteId={paste_id} pid={frontmost_pid} process={} terminal={} textLen={}",
                    info.process_name,
                    is_terminal_process(&info.process_name),
                    text.len()
                ),
            )
        }
        Err(why) => {
            write_log_line(&format!("[RUST] [inject] ctrl+v failed pasteId={paste_id} {why}"));
            result(false, "clipboard_paste", Some("post_event_failed"), format!("pasteId={paste_id} {why}"))
        }
    }
}

/// `target_hwnd_val`：录音开始时探测到的前台窗口 pid（Linux 上 hwnd 字段装的就是 pid）。
pub fn inject_text_to_hwnd(text: &str, target_hwnd_val: isize, _focus_hwnd_val: isize, restore_clipboard: bool) -> InjectResult {
    do_inject(text, target_hwnd_val.max(0) as u32, restore_clipboard)
}

pub fn inject_text(text: &str, restore_clipboard: bool) -> InjectResult {
    // 空串不必采上下文、不必试桥：下面的策略只会把空文本写进剪贴板。
    if text.is_empty() {
        return result(false, "noop", Some("empty_text"), "textLen=0".to_string());
    }
    let ctx = crate::context::capture_context("inject");
    if ctx.pid == 0 {
        // X11 拿不到前台窗口 = 焦点在 Wayland 原生窗口上（_NET_ACTIVE_WINDOW 为空）。
        // 但 fcitx5 的 CommitText 不依赖 X11 前台窗口——它直接用 fcitx5 里聚焦的
        // 输入上下文上屏，正是 Wayland 场景的正解。必须先试桥，不能直接放弃。
        if try_fcitx5_commit(text, "no_x11_focus") {
            return result(
                true,
                "fcitx5_commit",
                None,
                format!("textLen={} source=no_x11_focus", text.len()),
            );
        }
        // 桥也不可用（未装插件/无聚焦 IC）：把文本留在剪贴板，前端展示
        // 「已复制」结果卡，至少能手动粘贴，而不是只报"无法上屏"。
        let paste_id = PASTE_GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
        write_log_line(&format!(
            "[RUST] [inject] no x11 focus and no fcitx5 bridge pasteId={paste_id} strategy=clipboard_only"
        ));
        return clipboard_only_result(paste_id, text, text.len());
    }
    // Linux 的闸门（inject::linux::editability_gate）只会返回 Caret /
    // ProcessAllowlist / LinuxOptimistic，三条都是「可编辑」，所以这里对 Linux
    // 永远不进拒绝分支；保留判断是为了与 Windows/macOS 共用同一条上屏路径。
    let gate = super::editability_gate(&ctx);
    if !gate.is_editable() {
        return InjectResult {
            ok: false,
            strategy: Some("overlay_fallback".to_string()),
            reason: Some("not_editable".to_string()),
            detail: Some(super::describe_editability(&ctx, gate)),
            uncertain: false,
        };
    }
    do_inject(text, ctx.pid, restore_clipboard)
}

/// 只写剪贴板（结果卡的「复制」、不可输入时的兜底）。复制是用户要的，正常进剪贴板历史。
pub fn copy_to_clipboard(text: &str) -> Result<(), String> {
    clipboard::set_text(text)
}

// ─── 「这里能不能打字」的 Linux 判据 ───

/// 按进程名 / 窗口类放行的常用程序（对应 Windows 的进程名白名单，mac 版同款思路）。
/// Electron / Qt / 自绘界面的程序拿不到 caret 信号，只能靠这一层。
const EDITABLE_APP_TOKENS: &[&str] = &[
    // 浏览器
    "chrome", "chromium", "firefox", "edge", "brave", "opera", "vivaldi", "epiphany",
    // 编辑器 / IDE
    "code", "code-oss", "cursor", "windsurf", "kiro", "jetbrains", "sublime", "zed",
    "notion", "obsidian",
    // 聊天 / 办公
    "wechat", "weixin", "qq", "wework", "lark", "feishu", "dingtalk", "slack",
    "teams", "telegram", "discord", "libreoffice", "soffice",
    // 终端
    "alacritty", "kitty", "wezterm", "konsole", "gnome-terminal", "foot", "ghostty",
];

fn is_allowlisted(process_name: &str, window_class: &str) -> bool {
    let process = process_name.to_lowercase();
    let class = window_class.to_lowercase();
    EDITABLE_APP_TOKENS
        .iter()
        .any(|token| process.contains(token) || class.contains(token))
}

/// Linux 上非常乐观：X11 没有跨进程 UIA，判据只有 caret / 进程白名单两路，多数程序
/// 两路都拿不到信号。Ctrl+V 打到不能输入的地方只会「嘟」一声，误判成不可编辑会让
/// 每次口述都退回兜底卡片手动粘贴 —— 只有拿到明确的否定信号才拒绝。
pub fn editability_gate(ctx: &crate::context::AppContext) -> super::EditableGate {
    use super::EditableGate;
    if ctx.has_caret && ctx.is_enabled {
        return EditableGate::Caret;
    }
    if is_allowlisted(&ctx.process_name, &ctx.window_class) {
        return EditableGate::ProcessAllowlist;
    }
    EditableGate::LinuxOptimistic
}
