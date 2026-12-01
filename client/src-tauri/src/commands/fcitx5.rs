//! Fcitx5 桥接命令（Linux）。
//!
//! 流式预编辑：前端在部分识别结果（onPartialASR）到达时调用，把中间文本经
//! fcitx5-sayit 插件写进目标应用的输入框预编辑区（实时预览，不打字、不污染剪贴板）。
//! `active=false` 清除预编辑（结束流式阶段 / 录音结束时调用）。

/// 更新（或清除）fcitx5 流式预编辑。
///
/// 注意：`crate::platform::linux` 只在 Linux 下编译，所以**每个函数体都必须
/// 带 cfg 分支**——否则 Windows/macOS 构建会直接在此处失败（本文件被
/// `commands/mod.rs` 无条件声明）。
#[tauri::command]
pub async fn fcitx5_update_preedit(text: String, active: bool) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        crate::platform::linux::fcitx5::update_preedit(&text, active).await
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (text, active);
        Ok(())
    }
}

/// 在 fcitx5 候选栏显示/清除 SayIt 状态（录音中、转写中）。空串清除。
/// 桥不可用时静默失败——Wayland 下不再用悬浮窗做状态显示（会抢焦点）。
#[tauri::command]
pub fn fcitx5_set_status(text: String) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        crate::platform::linux::fcitx5::set_status(&text);
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = text;
    }
    Ok(())
}

/// 桥接是否在线（诊断页展示）。
#[tauri::command]
pub fn fcitx5_bridge_available() -> bool {
    #[cfg(target_os = "linux")]
    {
        crate::platform::linux::fcitx5::connected()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}
