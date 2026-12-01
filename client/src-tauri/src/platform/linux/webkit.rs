//! WebKitGTK 平台集成：`getUserMedia` 麦克风权限放行 + NVIDIA DMABUF 渲染兜底。
//!
//! 两处都是 Linux 上 WebKitGTK 的已知避坑点（docs/LINUX.md 第七节）：
//! 1. wry 0.54 的 WebKitGTK 后端没有处理 `permission-request` 信号，`getUserMedia`
//!    默认被 WebKit 拒绝，录音链路完全无声。这里补挂处理器对采集请求放行。
//! 2. NVIDIA 专有驱动 + WebKitGTK 的 DMABUF 渲染器会出现主窗口/悬浮窗黑窗甚至崩溃，
//!    启动极早期（GTK 初始化前）设置 `WEBKIT_DISABLE_DMABUF_RENDERER=1` 规避。

use tauri::WebviewWindow;

/// 挂 WebKitGTK 的 `permission-request` 处理器：麦克风/摄像头采集（UserMedia）自动放行。
///
/// 必须在窗口显示前调用（`prepare_main_window` 的 linux 分支）；经 `with_webview`
/// 拿到底层 `webkit2gtk::WebView`（与 wry 0.54 内部同版本，见 Cargo.toml 的核对注释）。
pub fn setup_permissions(main_window: &WebviewWindow) {
    // 该 crate 没有 prelude 模块，trait 直接从顶层导出（auto::traits::*）。
    use webkit2gtk::{PermissionRequestExt, UserMediaPermissionRequestExt, WebViewExt};
    // gtk-rs 0.20：ObjectExt(is) / Cast(downcast_ref) 只在 glib::prelude 导出，
    // 根模块不再 re-export（webkit2gtk 3.x 对应 gtk-rs 0.20）。
    use webkit2gtk::glib::prelude::*;
    let result = main_window.with_webview(|webview| {
        let webview = webview.inner();
        webview.connect_permission_request(|_, request| {
            if request.is::<webkit2gtk::UserMediaPermissionRequest>() {
                // 只放行音频采集；视频（摄像头）请求显式拒绝——SayIt 只需要麦克风，
                // 不给摄像头任何激活路径（用户实测中见过一次摄像头权限提示）。
                let media = request.downcast_ref::<webkit2gtk::UserMediaPermissionRequest>();
                let audio_only = media.is_some_and(|m| {
                    m.is_for_audio_device() && !m.is_for_video_device()
                });
                if audio_only {
                    log::info!("[webkit] user-media (audio) permission request allowed");
                    request.allow();
                } else {
                    log::info!("[webkit] user-media video request denied (audio-only app)");
                    request.deny();
                }
                true
            } else {
                // 其余请求类型（如 Geolocation）交给 WebKit 默认策略（默认拒绝）。
                false
            }
        });
    });
    if let Err(error) = result {
        log::warn!("[webkit] failed to attach permission-request handler: {error}");
    }
}

/// NVIDIA 专有驱动环境下兜底关闭 WebKitGTK 的 DMABUF 渲染器。
///
/// 在 `main()` 极早期、GTK 初始化之前调用。用户或发行版包装脚本显式设置过
/// `WEBKIT_DISABLE_DMABUF_RENDERER` 时尊重现有值；判断依据是 NVIDIA 驱动版本文件。
/// 返回是否真的关掉了 DMABUF 渲染器（调用方在 logger 初始化之后再打日志——
/// 这里在 `main()` 最顶部，此时 env_logger 还没装好，log::info 会被直接丢掉）。
pub(crate) fn ensure_nvidia_dmabuf_workaround() -> bool {
    if std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_some() {
        return false;
    }
    if std::path::Path::new("/proc/driver/nvidia/version").exists() {
        std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
        return true;
    }
    false
}
