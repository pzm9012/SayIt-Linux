//! Linux 桌面深浅色偏好集成：XDG Desktop Portal (`org.freedesktop.appearance` `color-scheme`)。
//!
//! Wayland / KDE Plasma 6 / GNOME 下，WebKitGTK 与 GTK3 的 `prefers-color-scheme` 或窗口主题
//! 并不总能及时反映系统级暗色模式开关；通过 `ashpd::desktop::settings::Settings` 直读并订阅
//! Portal 信号，使 SayIt 的「跟随系统」模式能准确初始化并实时响应系统外观切换。

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ashpd::desktop::settings::{ColorScheme, Settings};
use futures_util::StreamExt;
use tauri::{Emitter, Manager};

static WATCHER_STARTED: AtomicBool = AtomicBool::new(false);

fn color_scheme_to_str(scheme: ColorScheme) -> Option<&'static str> {
    match scheme {
        ColorScheme::PreferDark => Some("dark"),
        ColorScheme::PreferLight => Some("light"),
        ColorScheme::NoPreference => None,
        #[allow(unreachable_patterns)]
        _ => None,
    }
}

/// 通过 XDG Desktop Portal 读取当前系统深浅色偏好。
/// 带 800ms 超时保护，Portal 不可用、超时或返回 `NoPreference` 时返回 `None`。
pub async fn read_portal_color_scheme() -> Option<&'static str> {
    let result = tokio::time::timeout(Duration::from_millis(800), async {
        let settings = Settings::new().await.ok()?;
        let scheme = settings.color_scheme().await.ok()?;
        color_scheme_to_str(scheme)
    })
    .await;
    result.ok().flatten()
}

/// 启动 Portal `color-scheme` 变化监听（进程内只启动一次）。
pub fn start_theme_watcher(app: tauri::AppHandle) {
    if WATCHER_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }

    tauri::async_runtime::spawn(async move {
        let mut failures: u64 = 0;
        loop {
            let delay = match run_portal_theme_watch(&app).await {
                Ok(()) => {
                    failures = 0;
                    10
                }
                Err(error) => {
                    failures += 1;
                    // Portal 后端缺失或不支持 Settings 接口时只记首次与 2 的幂次失败，避免刷日志。
                    if failures == 1 || failures.is_power_of_two() {
                        crate::commands::system::write_log_line(&format!(
                            "[portal-theme] attempt #{failures} failed: {error}"
                        ));
                    }
                    (1u64 << (failures - 1).min(6)).min(60)
                }
            };
            tokio::time::sleep(Duration::from_secs(delay)).await;
        }
    });
}

async fn run_portal_theme_watch(app: &tauri::AppHandle) -> Result<(), String> {
    let settings = Settings::new()
        .await
        .map_err(|e| format!("settings portal connect: {e}"))?;
    let mut stream = settings
        .receive_color_scheme_changed()
        .await
        .map_err(|e| format!("subscribe color_scheme_changed: {e}"))?;

    while let Some(scheme) = stream.next().await {
        let resolved = match color_scheme_to_str(scheme) {
            Some(s) => s,
            None => app
                .get_webview_window("main")
                .and_then(|w| w.theme().ok())
                .map(crate::commands::system::theme_to_str)
                .unwrap_or("light"),
        };
        let _ = app.emit(
            "system-theme-changed",
            serde_json::json!({ "scheme": resolved, "source": "portal" }),
        );
    }

    Ok(())
}
