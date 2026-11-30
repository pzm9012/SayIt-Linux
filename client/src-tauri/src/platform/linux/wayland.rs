//! Wayland 会话支持：Portal GlobalShortcuts（org.freedesktop.portal.GlobalShortcuts）。
//!
//! Wayland 原生应用的按键**不经过 XWayland**，X11 钩子的抓键在 Wayland 原生应用
//! 聚焦时不可达。KDE Plasma 6 官方支持的全局快捷键通道是 portal：应用注册快捷键
//! （含首选触发键），用户在 KDE 弹出的对话框里确认/调整绑定（按应用持久化到
//! kglobalaccel），按下时 portal 广播 `Activated`——与 X11 钩子发同一组事件，
//! 前端无感知差别。
//!
//! v1 注册免提开关与 AI 整理开关（与 `KeyboardHookManager::start` 收到的设置一致）；
//! 首选触发键从 DOM 风格设置转换（"ControlLeft+KeyD" → "<Ctrl>d"）。**单修饰键**
//! （如默认的右 Alt）无法表达为加速器，留空让用户在 KDE 对话框里绑定组合键——
//! 真正的单修饰键支持是 evdev 后端（Phase 3 后续）。

use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
use ashpd::WindowIdentifier;
use tauri::Emitter;

use super::SessionKind;

const SHORTCUT_HANDS_FREE: &str = "toggle-hands-free";
const SHORTCUT_AI_CLEANUP: &str = "toggle-ai-cleanup";

/// DOM 风格组合键（如 "ControlLeft+KeyD"）→ GTK 加速器格式（"<Ctrl>d"）。
/// portal 的 preferred_trigger 用 GTK 表示法。单修饰键 / 鼠标键 / 无法识别的键
/// 返回 None（用户在 KDE 对话框里自行绑定）。
fn dom_setting_to_gtk_accel(setting: &str) -> Option<String> {
    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut meta = false;
    let mut main: Option<String> = None;

    for code in setting.split('+') {
        if code.is_empty() {
            return None;
        }
        match code {
            "ControlLeft" | "ControlRight" => ctrl = true,
            "AltLeft" | "AltRight" => alt = true,
            "ShiftLeft" | "ShiftRight" => shift = true,
            "MetaLeft" | "MetaRight" => meta = true,
            "MButton" | "XButton1" | "XButton2" | "BrowserBack" | "BrowserForward" => return None,
            _ => {
                if main.is_some() {
                    return None; // 两个主键的设置表达不了
                }
                main = Some(dom_main_key_to_accel_name(code)?);
            }
        }
    }

    let main = main?;
    let mut accel = String::new();
    if ctrl {
        accel.push_str("<Ctrl>");
    }
    if alt {
        accel.push_str("<Alt>");
    }
    if shift {
        accel.push_str("<Shift>");
    }
    if meta {
        accel.push_str("<Super>");
    }
    accel.push_str(&main);
    Some(accel)
}

/// DOM 主键名 → GTK 加速器的键名。只覆盖常用集合，未识别的返回 None。
fn dom_main_key_to_accel_name(code: &str) -> Option<String> {
    if let Some(letter) = code.strip_prefix("Key") {
        let chars = letter.chars().collect::<Vec<_>>();
        if chars.len() == 1 && chars[0].is_ascii_alphabetic() {
            return Some(chars[0].to_lowercase().to_string());
        }
        return None;
    }
    if let Some(digit) = code.strip_prefix("Digit") {
        let chars = digit.chars().collect::<Vec<_>>();
        if chars.len() == 1 && chars[0].is_ascii_digit() {
            return Some(digit.to_string());
        }
        return None;
    }
    Some(match code {
        "F1" | "F2" | "F3" | "F4" | "F5" | "F6" | "F7" | "F8" | "F9" | "F10" | "F11" | "F12" => {
            code.to_string()
        }
        "Space" => "space".to_string(),
        "Enter" => "Return".to_string(),
        "Escape" => "Escape".to_string(),
        "Tab" => "Tab".to_string(),
        "Backspace" => "BackSpace".to_string(),
        "Delete" => "Delete".to_string(),
        "ArrowUp" => "Up".to_string(),
        "ArrowDown" => "Down".to_string(),
        "ArrowLeft" => "Left".to_string(),
        "ArrowRight" => "Right".to_string(),
        "Home" => "Home".to_string(),
        "End" => "End".to_string(),
        "PageUp" => "Page_Up".to_string(),
        "PageDown" => "Page_Down".to_string(),
        _ => return None,
    })
}

/// 注册 Portal 全局快捷键并监听（main.rs setup 的 Wayland 分支调用）。
/// 会话断开 / portal 异常时自动重建（对话框确认只发生一次，之后 KGlobalAccel 持久化）。
pub fn start_global_shortcuts(app: tauri::AppHandle, hf_setting: &str, ai_setting: &str) {
    if SessionKind::detect() != SessionKind::Wayland {
        crate::commands::system::write_log_line(
            "[portal] not a wayland session; shortcuts via X11 hook / global-shortcut plugin",
        );
        return;
    }
    // evdev 能读键盘时（用户在 input 组）它已经是 Wayland 下的事件源：再注册 Portal
    // 会让同一个物理键经两条通道各触发一次 toggle（刚开又关，看起来像没反应）。
    // 与 keyboard/linux.rs 的 `use_evdev` 判据保持一致。
    if crate::platform::linux::evdev::has_readable_keyboards() {
        crate::commands::system::write_log_line(
            "[portal] evdev keyboard source active; skipping GlobalShortcuts to avoid double trigger",
        );
        return;
    }
    let hf = hf_setting.to_string();
    let ai = ai_setting.to_string();
    let task = async move {
        let mut attempts: u64 = 0;
        loop {
            attempts += 1;
            match run_portal_session(&app, &hf, &ai).await {
                Ok(()) => {
                    attempts = 0;
                    crate::commands::system::write_log_line(
                        "[portal] shortcut stream ended; restarting session",
                    );
                }
                Err(error) => {
                    // portal 不可用的环境（后端不支持 GlobalShortcuts）会一直失败，
                    // 只在首次与之后每分钟记一条，避免刷日志。
                    if attempts == 1 || attempts % 6 == 0 {
                        crate::commands::system::write_log_line(&format!(
                            "[portal] attempt #{attempts} failed: {error} (retrying every 10s)"
                        ));
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
        }
    };
    tauri::async_runtime::spawn(task);
}

async fn run_portal_session(
    app: &tauri::AppHandle,
    hf_setting: &str,
    ai_setting: &str,
) -> Result<(), String> {
    use futures_util::StreamExt;

    let portal = GlobalShortcuts::new()
        .await
        .map_err(|e| format!("portal connect: {e}"))?;
    let session = portal
        .create_session()
        .await
        .map_err(|e| format!("create session: {e}"))?;

    let mut hands_free = NewShortcut::new(SHORTCUT_HANDS_FREE, "切换 SayIt 语音免提（开始/停止录音）");
    if let Some(trigger) = dom_setting_to_gtk_accel(hf_setting) {
        hands_free = hands_free.preferred_trigger(trigger.as_str());
    }
    let mut shortcuts = vec![hands_free];
    if !ai_setting.is_empty() {
        let mut sc = NewShortcut::new(SHORTCUT_AI_CLEANUP, "切换 SayIt AI 整理");
        if let Some(trigger) = dom_setting_to_gtk_accel(ai_setting) {
            sc = sc.preferred_trigger(trigger.as_str());
        }
        shortcuts.push(sc);
    }

    // bind_shortcuts 的 Future 在用户于 KDE 对话框中确认后才 resolve；
    // 绑定按应用持久化（KGlobalAccel），后续启动不再弹框。
    portal
        .bind_shortcuts(&session, &shortcuts, &WindowIdentifier::None)
        .await
        .map_err(|e| format!("bind shortcuts: {e}"))?;
    crate::commands::system::write_log_line(&format!(
        "[portal] global shortcuts bound (hands_free={hf_setting:?} ai={ai_setting:?}); user can adjust bindings in the KDE dialog"
    ));

    let mut activated = portal
        .receive_activated()
        .await
        .map_err(|e| format!("subscribe activated: {e}"))?;
    while let Some(event) = activated.next().await {
        match event.shortcut_id() {
            SHORTCUT_HANDS_FREE => {
                let _ = app.emit(
                    "toggle-hands-free",
                    serde_json::json!({ "source": "portal", "vk": 0 }),
                );
            }
            SHORTCUT_AI_CLEANUP => {
                let _ = app.emit(
                    "toggle-ai-cleanup",
                    serde_json::json!({ "source": "portal", "vk": 0 }),
                );
            }
            other => {
                log::info!("[portal] unknown shortcut activated: {other}");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combo_settings_convert_to_gtk_accel() {
        assert_eq!(
            dom_setting_to_gtk_accel("ControlLeft+KeyD").as_deref(),
            Some("<Ctrl>d")
        );
        assert_eq!(
            dom_setting_to_gtk_accel("AltLeft+ShiftRight+Digit3").as_deref(),
            Some("<Alt><Shift>3")
        );
        assert_eq!(dom_setting_to_gtk_accel("MetaLeft+KeyK").as_deref(), Some("<Super>k"));
        assert_eq!(dom_setting_to_gtk_accel("F9").as_deref(), Some("F9"));
    }

    #[test]
    fn bare_modifiers_and_mouse_buttons_have_no_accel() {
        // 单修饰键无法表达为 GTK 加速器——KDE 对话框里由用户绑定组合键
        assert_eq!(dom_setting_to_gtk_accel("AltRight"), None);
        assert_eq!(dom_setting_to_gtk_accel("ControlRight"), None);
        assert_eq!(dom_setting_to_gtk_accel("XButton1"), None);
        assert_eq!(dom_setting_to_gtk_accel(""), None);
    }
}
