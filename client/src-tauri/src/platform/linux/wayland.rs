//! Wayland 会话支持：Portal GlobalShortcuts（org.freedesktop.portal.GlobalShortcuts）。
//!
//! Wayland 原生应用的按键**不经过 XWayland**，X11 钩子的抓键在 Wayland 原生应用
//! 聚焦时不可达。KDE Plasma 6 官方支持的全局快捷键通道是 portal：应用注册快捷键
//! （含首选触发键），用户在 KDE 弹出的对话框里确认/调整绑定（按应用持久化到
//! kglobalaccel），按下时 portal 广播 `Activated`——与 X11 钩子发同一组事件，
//! 前端无感知差别。
//!
//! v1 注册免提开关与 AI 整理开关（与 `KeyboardHookManager::start` 收到的设置一致）；
//! 首选触发键要把设置值转成 GTK 加速器（"Control+D" → "<Ctrl>d"）。设置值有两种
//! 历史格式：前端 `eventToAccelerator` 产出的 **Tauri accelerator**（`Super+D`），
//! 以及早期向导/导入配置里的 DOM `event.code`（`ControlLeft+KeyD`）——解析器两种
//! 都认，只留一种会让 Wayland 下的组合键在三条路径上同时落空。
//! **单修饰键**（如默认的右 Alt）无法表达为加速器，留空让用户在 KDE 对话框里绑定
//! 组合键——真正的单修饰键支持是 evdev 后端。

use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
use ashpd::WindowIdentifier;
use tauri::Emitter;

use super::SessionKind;

const SHORTCUT_HANDS_FREE: &str = "toggle-hands-free";
const SHORTCUT_AI_CLEANUP: &str = "toggle-ai-cleanup";

/// 快捷键设置 → GTK 加速器字符串（Portal 的 `preferred_trigger` 用 GTK 表示法）。
///
/// 必须同时认两种历史格式：
/// - **Tauri accelerator**：免提 / AI 开关的实际存储格式，前端 `eventToAccelerator`
///   生成的 `Control+D` / `Super+Space` / `Alt+Shift+3`；
/// - **DOM `event.code`**：早期向导与导入配置里出现过的 `ControlLeft+KeyD`。
///
/// ⚠️ 只认后一种时，Wayland 下组合键会被三条路径同时丢弃（global_shortcut 跳过、
/// evdev 只认单键、这里解析失败），用户录好的组合键完全失效。
///
/// 单修饰键 / 鼠标键 / 表达不了的组合返回 None（Portal 不接受，交给 evdev / X11 钩子）。
fn setting_to_gtk_accel(setting: &str) -> Option<String> {
    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut meta = false;
    let mut main: Option<String> = None;

    for part in setting.split('+') {
        let part = part.trim();
        if part.is_empty() {
            return None;
        }
        match part {
            // 修饰键：accelerator 名与 DOM code 都收
            "Control" | "Ctrl" | "CommandOrControl" | "ControlLeft" | "ControlRight" => ctrl = true,
            "Alt" | "Option" | "AltLeft" | "AltRight" => alt = true,
            "Shift" | "ShiftLeft" | "ShiftRight" => shift = true,
            "Super" | "Meta" | "Command" | "Cmd" | "Win" | "MetaLeft" | "MetaRight" => meta = true,
            "MButton" | "XButton1" | "XButton2" | "BrowserBack" | "BrowserForward" => return None,
            _ => {
                if main.is_some() {
                    return None; // 两个主键的设置表达不了
                }
                main = Some(main_key_to_accel_name(part)?);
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

/// 主键名 → GTK 键名。同时收 `KeyD` / `Digit3`（DOM）与 `D` / `3`（accelerator）。
fn main_key_to_accel_name(part: &str) -> Option<String> {
    if let Some(letter) = part.strip_prefix("Key") {
        if letter.len() == 1 && letter.chars().all(|c| c.is_ascii_alphabetic()) {
            return Some(letter.to_ascii_lowercase());
        }
        return None;
    }
    if let Some(digit) = part.strip_prefix("Digit") {
        if digit.len() == 1 && digit.chars().all(|c| c.is_ascii_digit()) {
            return Some(digit.to_string());
        }
        return None;
    }

    let chars: Vec<char> = part.chars().collect();
    if chars.len() == 1 {
        let c = chars[0];
        if c.is_ascii_alphabetic() {
            return Some(c.to_ascii_lowercase().to_string());
        }
        if c.is_ascii_digit() {
            return Some(c.to_string());
        }
        // GTK 的键名用 keysym 名而不是字符：`<Ctrl>;` 之类识别不了。
        return Some(
            match c {
                '`' => "grave",
                '-' => "minus",
                '=' => "equal",
                '[' => "bracketleft",
                ']' => "bracketright",
                '\\' => "backslash",
                ';' => "semicolon",
                '\'' => "apostrophe",
                ',' => "comma",
                '.' => "period",
                '/' => "slash",
                ' ' => "space",
                _ => return None,
            }
            .to_string(),
        );
    }

    // 命名键：accelerator 名与 DOM code 的并集。
    Some(match part {
        "Space" => "space".to_string(),
        "Return" | "Enter" => "Return".to_string(),
        "Escape" => "Escape".to_string(),
        "Tab" => "Tab".to_string(),
        "Backspace" => "BackSpace".to_string(),
        "Delete" => "Delete".to_string(),
        "Insert" => "Insert".to_string(),
        "Up" | "ArrowUp" => "Up".to_string(),
        "Down" | "ArrowDown" => "Down".to_string(),
        "Left" | "ArrowLeft" => "Left".to_string(),
        "Right" | "ArrowRight" => "Right".to_string(),
        "Home" => "Home".to_string(),
        "End" => "End".to_string(),
        "PageUp" | "Page_Up" => "Page_Up".to_string(),
        "PageDown" | "Page_Down" => "Page_Down".to_string(),
        "Print" | "PrintScreen" => "Print".to_string(),
        "Pause" => "Pause".to_string(),
        // F1..F24
        f if is_function_key(f) => f.to_string(),
        _ => return None,
    })
}

fn is_function_key(name: &str) -> bool {
    let Some(digits) = name.strip_prefix('F') else { return false };
    if digits.is_empty() || digits.len() > 2 || !digits.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    matches!(digits.parse::<u8>(), Ok(1..=24))
}

/// 当前 Portal 想要的快捷键设置。后台循环监听它，变化即重建 session。
static PORTAL_SETTINGS: once_cell::sync::OnceCell<tokio::sync::watch::Sender<(String, String)>> =
    once_cell::sync::OnceCell::new();

/// 注册 Portal 全局快捷键并监听（main.rs setup 的 Wayland 分支调用）。
///
/// **分工**：Wayland 下组合键统一由 Portal 负责，`global_shortcut` 插件（X11 抓取）
/// 对 Wayland 原生窗口不可达，两条链路同时注册还会让 XWayland 窗口下按一次触发两次。
/// 单键（PTT/免提单修饰键）不属于 Portal：GTK 加速器表达不了单个修饰键，由 evdev
/// 或 X11 钩子处理——所以这里只登记能转成加速器的组合。
pub fn start_global_shortcuts(app: tauri::AppHandle, hf_setting: &str, ai_setting: &str) {
    if SessionKind::detect() != SessionKind::Wayland {
        crate::commands::system::write_log_line(
            "[portal] not a wayland session; shortcuts via X11 hook / global-shortcut plugin",
        );
        return;
    }
    if PORTAL_SETTINGS.get().is_some() {
        update_global_shortcuts(hf_setting, ai_setting);
        return;
    }
    // 初值直接进 channel：以前建完 channel 又 send 一次同样的值，watch 的 dirty
    // 位让循环首轮立刻多绑一次（每次启动都白弹一次确认/重建 session）。
    let (tx, rx) = tokio::sync::watch::channel((hf_setting.to_string(), ai_setting.to_string()));
    if PORTAL_SETTINGS.set(tx).is_err() {
        return;
    }
    spawn_portal_loop(app, rx);
}

/// 设置变更后重新绑定（`shortcuts_changed` 调用）。
///
/// 以前 Portal 只在启动时绑定一次，改完快捷键必须重启应用才生效；现在把新设置推给
/// 后台循环，旧 session 会被关掉、按新设置重建。
pub fn update_global_shortcuts(hf_setting: &str, ai_setting: &str) {
    if let Some(tx) = PORTAL_SETTINGS.get() {
        let _ = tx.send((hf_setting.to_string(), ai_setting.to_string()));
    }
}

/// 这个设置要不要交给 Portal。
///
/// - 组合键：**总是**交给 Portal。evdev 只处理单键，组合键只有 Portal 这一条路。
/// - 单修饰键 / 鼠标键 / 无法识别的键：表达不成 GTK 加速器。
///   - evdev 在场时由它独占，不能再让 Portal 抢同一按键（一次按下触发两次开关）；
///   - evdev 不在场时仍然建 session：Portal 会请用户在 KDE 对话框里指定一个组合键，
///     这是 Wayland 无 evdev、又用单键设置时唯一的可用路径。
fn portal_takes_setting(setting: &str, evdev_active: bool) -> bool {
    if setting.trim().is_empty() {
        return false;
    }
    setting_to_gtk_accel(setting).is_some() || !evdev_active
}

/// 计划中的一条 Portal 快捷方式。
///
/// 单独建这个结构而不是直接产出 `NewShortcut`：ashpd 的类型字段全私有、没有
/// 任何访问器，用它就没法给「哪些设置归 Portal」写单测。
#[derive(Debug, PartialEq, Eq)]
struct PortalShortcut {
    id: &'static str,
    description: &'static str,
    /// `Some` = 组合键的首选触发键；`None` = 单键设置，留给用户在 KDE 对话框里绑定。
    preferred_trigger: Option<String>,
}

impl PortalShortcut {
    fn into_new_shortcut(self) -> NewShortcut {
        let mut shortcut = NewShortcut::new(self.id, self.description);
        if let Some(trigger) = self.preferred_trigger {
            shortcut = shortcut.preferred_trigger(trigger.as_str());
        }
        shortcut
    }
}

/// 按当前设置与 evdev 状态生成要注册的快捷方式计划。
fn portal_shortcut_plan(
    hf_setting: &str,
    ai_setting: &str,
    evdev_active: bool,
) -> Vec<PortalShortcut> {
    let mut plan = Vec::new();
    for (setting, id, description) in [
        (hf_setting, SHORTCUT_HANDS_FREE, "切换 SayIt 语音免提（开始/停止录音）"),
        (ai_setting, SHORTCUT_AI_CLEANUP, "切换 SayIt AI 整理"),
    ] {
        if !portal_takes_setting(setting, evdev_active) {
            continue;
        }
        plan.push(PortalShortcut {
            id,
            description,
            preferred_trigger: setting_to_gtk_accel(setting),
        });
    }
    plan
}

/// 一次 Portal session 的结束原因。
enum PortalExit {
    /// 事件流结束（compositor 重启 session 等），应重绑。
    StreamEnded,
    /// 设置变了，应立刻按新设置重绑。
    SettingsChanged,
}

fn spawn_portal_loop(
    app: tauri::AppHandle,
    mut rx: tokio::sync::watch::Receiver<(String, String)>,
) {
    tauri::async_runtime::spawn(async move {
        let mut failures: u64 = 0;
        loop {
            // borrow_and_update 清掉 dirty 位：否则下面的 rx.changed() 立刻返回，
            // 首轮就会多一次「设置变了」的重绑。
            let (hf, ai) = rx.borrow_and_update().clone();
            // evdev 在场时单键归它，组合键仍归 Portal；两者都没有就什么都不做。
            let evdev_active = crate::platform::linux::evdev::has_readable_keyboards();
            let plan = portal_shortcut_plan(&hf, &ai, evdev_active);
            if plan.is_empty() {
                crate::commands::system::write_log_line(&format!(
                    "[portal] nothing to bind (hf={hf:?} ai={ai:?} evdev={evdev_active}); waiting for settings change"
                ));
                if rx.changed().await.is_err() {
                    return;
                }
                continue;
            }

            // session 的创建/关闭都在 run_portal_session 内部完成：它自己监听设置变化，
            // 保证任何退出路径都会先 close()。以前用外层 select! 直接取消 Future，
            // session.close() 永远不执行，重绑后旧 session 一直挂在 portal 上。
            let shortcuts: Vec<_> = plan
                .into_iter()
                .map(PortalShortcut::into_new_shortcut)
                .collect();
            crate::commands::system::write_log_line(&format!(
                "[portal] binding hf={hf:?} ai={ai:?} evdev={evdev_active}"
            ));
            let exit = match run_portal_session(&app, shortcuts, &mut rx).await {
                Ok(exit) => {
                    failures = 0;
                    exit
                }
                Err(error) => {
                    failures += 1;
                    // portal 后端不支持 GlobalShortcuts 时会一直失败，
                    // 只在首次与之后每次翻倍时记一条，避免刷日志。
                    if failures == 1 || failures.is_power_of_two() {
                        crate::commands::system::write_log_line(&format!(
                            "[portal] attempt #{failures} failed: {error}"
                        ));
                    }
                    PortalExit::StreamEnded
                }
            };

            match exit {
                PortalExit::SettingsChanged => continue,
                PortalExit::StreamEnded => {}
            }

            // 正常结束（如 compositor 重启了 session）等 10s 再绑；出错按 1s、2s、
            // 4s… 退避，上限 60s。期间设置再变就立刻重来。
            let delay = if failures == 0 {
                10
            } else {
                (1u64 << (failures - 1).min(6)).min(60)
            };
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(delay)) => {}
                changed = rx.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
            }
        }
    });
}

/// 建立一次 Portal session 并守着它。
///
/// 只收「已经算好的」shortcut 计划：绑定哪些、带不带首选触发键由调用方决定，
/// 这里不关心设置字符串本身（日志由调用方打）。
/// 让 KDE 忘掉本应用已经绑定的全局快捷键。
///
/// Portal 的 `BindShortcuts` 对「已经绑过」的 shortcut id 不会再弹窗（KDE 把绑定
/// 持久化在 `kglobalshortcutsrc` 里），所以「再次申请快捷键」必须先通过 KGlobalAccel
/// 删掉旧条目，否则用户点完什么都看不到。只影响本应用自己的两个 id。
pub async fn forget_kde_bindings(app_id: &str) -> Result<usize, String> {
    let conn = zbus::Connection::session()
        .await
        .map_err(|e| format!("session bus connect: {e}"))?;
    let mut cleared = 0;
    for id in [SHORTCUT_HANDS_FREE, SHORTCUT_AI_CLEANUP] {
        // KGlobalAccel 卡住时不能让「重新申请」的 invoke 一直挂着（按钮会一直转）。
        let reply = tokio::time::timeout(
            std::time::Duration::from_millis(1500),
            conn.call_method(
                Some("org.kde.kglobalaccel"),
                "/kglobalaccel",
                Some("org.kde.KGlobalAccel"),
                "unregister",
                &(app_id, id),
            ),
        )
        .await
        .map_err(|_| format!("unregister {id}: timeout"))?
        .map_err(|e| format!("unregister {id}: {e}"))?;
        let removed: bool = reply.body().deserialize().unwrap_or(false);
        if removed {
            cleared += 1;
        }
    }
    Ok(cleared)
}

async fn run_portal_session(
    app: &tauri::AppHandle,
    shortcuts: Vec<NewShortcut>,
    rx: &mut tokio::sync::watch::Receiver<(String, String)>,
) -> Result<PortalExit, String> {
    use futures_util::StreamExt;

    debug_assert!(!shortcuts.is_empty(), "caller filters empty plans");

    let portal = GlobalShortcuts::new()
        .await
        .map_err(|e| format!("portal connect: {e}"))?;
    let session = portal
        .create_session()
        .await
        .map_err(|e| format!("create session: {e}"))?;

    let outcome = async {
        // bind_shortcuts 只把绑定请求发出去（返回 Request，不等用户在对话框里确认）；
        // 绑定按应用持久化到 KGlobalAccel，后续启动不再弹框。
        //
        // 注：ashpd 0.9 的 Request 没有公开的「等待用户响应」入口（prepare_response
        // 是 crate 内私有），所以拿不到对话框取消的结论；好在用户取消时不会产生任何
        // Activated 事件，循环会安静地等下一次设置变更或 session 结束，不会反复弹窗。
        let _request = portal
            .bind_shortcuts(&session, &shortcuts, &WindowIdentifier::None)
            .await
            .map_err(|e| format!("bind shortcuts: {e}"))?;
        crate::commands::system::write_log_line(&format!(
            "[portal] global shortcuts bound ({} entries); user can adjust bindings in the KDE dialog",
            shortcuts.len()
        ));

        let mut activated = portal
            .receive_activated()
            .await
            .map_err(|e| format!("subscribe activated: {e}"))?;
        loop {
            tokio::select! {
                event = activated.next() => {
                    let Some(event) = event else { return Ok(PortalExit::StreamEnded) };
                    // 设置页正在录制快捷键：此时按键只是「要被绑定的东西」，
                    // 不能顺手把录音开起来。
                    if crate::keyboard::shortcut_capture_active() {
                        continue;
                    }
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
                changed = rx.changed() => {
                    if changed.is_err() {
                        return Ok(PortalExit::StreamEnded);
                    }
                    return Ok(PortalExit::SettingsChanged);
                }
            }
        }
    }
    .await;

    // 结束路径统一在这里关闭 session：正常结束、设置变更、出错都会走到。
    let _ = session.close().await;
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combo_settings_convert_to_gtk_accel() {
        assert_eq!(
            setting_to_gtk_accel("ControlLeft+KeyD").as_deref(),
            Some("<Ctrl>d")
        );
        assert_eq!(
            setting_to_gtk_accel("AltLeft+ShiftRight+Digit3").as_deref(),
            Some("<Alt><Shift>3")
        );
        assert_eq!(setting_to_gtk_accel("MetaLeft+KeyK").as_deref(), Some("<Super>k"));
        assert_eq!(setting_to_gtk_accel("F9").as_deref(), Some("F9"));
    }

    /// 前端 `eventToAccelerator` 生成的 Tauri accelerator 格式：只认 DOM code 的话，
    /// Wayland 下这些组合会被 global_shortcut / evdev / Portal 三边同时跳过。
    #[test]
    fn accelerator_settings_convert_to_gtk_accel() {
        for (setting, expected) in [
            ("Control+D", "<Ctrl>d"),
            ("Super+Space", "<Super>space"),
            ("Alt+Shift+3", "<Alt><Shift>3"),
            ("Control+Up", "<Ctrl>Up"),
            ("Control+Return", "<Ctrl>Return"),
            ("Super+F5", "<Super>F5"),
            ("Control+Shift+S", "<Ctrl><Shift>s"),
        ] {
            assert_eq!(setting_to_gtk_accel(setting).as_deref(), Some(expected), "{setting}");
        }
    }

    /// Portal 的接管范围：组合键永远归它；单键只在 evdev 不在场时兜底
    /// （否则与 evdev 双触发；完全没有兜底时 Wayland + 无 evdev 的用户无路可走）。
    #[test]
    fn portal_ownership_follows_setting_shape_and_evdev() {
        // 组合键：有没有 evdev 都归 Portal（evdev 只处理单键）
        assert!(portal_takes_setting("Super+D", true));
        assert!(portal_takes_setting("Super+D", false));
        assert!(portal_takes_setting("Control+Shift+S", false));

        // 单修饰键：evdev 在场时交给 evdev，不在场时 Portal 兜底
        assert!(!portal_takes_setting("AltRight", true));
        assert!(portal_takes_setting("AltRight", false));
        assert!(portal_takes_setting("XButton1", false));

        // 空设置永远不进 Portal
        assert!(!portal_takes_setting("", true));
        assert!(!portal_takes_setting("   ", false));
    }

    #[test]
    fn shortcut_plan_covers_mixed_settings() {
        // evdev 在场：只把 AI 组合键交给 Portal
        let plan = portal_shortcut_plan("AltRight", "Super+J", true);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].id, SHORTCUT_AI_CLEANUP);
        assert_eq!(plan[0].preferred_trigger.as_deref(), Some("<Super>j"));

        // evdev 不在场：单键也进，但没有首选触发键（靠 KDE 对话框绑定）
        let plan = portal_shortcut_plan("AltRight", "", false);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].id, SHORTCUT_HANDS_FREE);
        assert_eq!(plan[0].preferred_trigger, None);

        // 组合键进 Portal 时带上首选触发键
        let plan = portal_shortcut_plan("Super+D", "", false);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].preferred_trigger.as_deref(), Some("<Super>d"));

        // 两个都空：什么都不绑
        assert!(portal_shortcut_plan("", "", false).is_empty());
    }

    #[test]
    fn bare_modifiers_and_mouse_buttons_have_no_accel() {
        // 单修饰键无法表达为 GTK 加速器——KDE 对话框里由用户绑定组合键
        assert_eq!(setting_to_gtk_accel("AltRight"), None);
        assert_eq!(setting_to_gtk_accel("ControlRight"), None);
        assert_eq!(setting_to_gtk_accel("XButton1"), None);
        assert_eq!(setting_to_gtk_accel(""), None);
    }
}
