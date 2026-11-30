//! Fcitx5 D-Bus 桥接客户端（对接 addons/fcitx5-sayit 插件）。
//!
//! 桥接解决 Linux 桌面的五大难题（契约见 docs/LINUX.md 的 D-Bus 契约一节）：
//! 无乱码直接上屏（CommitText）、流式预编辑（UpdatePreedit）、光标前后文读取
//! （GetContext）、密码框自动规避（Password 能力位）、录音期吞 Esc（SetDictationState
//! + HotkeyTriggered 信号）。
//!
//! 服务：`org.sayit.Fcitx5Bridge`（fcitx5 进程持有），路径 `/org/sayit/Fcitx5Bridge`，
//! 接口 `org.sayit.Fcitx5Bridge1`。插件未安装 / fcitx5 未运行时所有调用优雅失败，
//! 上层回落剪贴板粘贴或空上下文，不影响其它功能。

#![allow(dead_code)] // 诊断页预留接口

use once_cell::sync::OnceCell;
use std::sync::Arc;
use std::time::Duration;

const SERVICE: &str = "org.sayit.Fcitx5Bridge";
const PATH: &str = "/org/sayit/Fcitx5Bridge";
const IFACE: &str = "org.sayit.Fcitx5Bridge1";

/// 上屏 / 预编辑调用的超时：文本注入卡 300ms 以上用户体验会明显劣化。
const CALL_TIMEOUT: Duration = Duration::from_millis(300);

static CONNECTION: OnceCell<Arc<zbus::Connection>> = OnceCell::new();

/// Fcitx5 GetContext 的结果。
#[derive(Debug, Default, Clone)]
pub struct BridgeContext {
    pub has_focus: bool,
    pub program: String,
    pub is_password: bool,
    pub has_surrounding: bool,
    pub text_before: String,
    pub selected_text: String,
    pub text_after: String,
}

async fn connect_async() -> Result<Arc<zbus::Connection>, String> {
    if let Some(conn) = CONNECTION.get() {
        return Ok(conn.clone());
    }
    let conn = zbus::Connection::session()
        .await
        .map_err(|e| format!("session bus connect: {e}"))?;
    let conn = Arc::new(conn);
    // 只有桥接插件在线才缓存连接；否则每次调用重连一次，直到插件装好。
    let probe = async {
        let proxy = build_proxy(&conn).await.map_err(|e| zbus::Error::Failure(e))?;
        proxy
            .call::<_, (), (bool, String)>("Ping", &())
            .await
            .map(|_| ())
    };
    if let Err(error) = probe.await {
        return Err(error.to_string());
    }
    let _ = CONNECTION.set(conn.clone());
    Ok(conn)
}

async fn build_proxy(
    conn: &zbus::Connection,
) -> Result<zbus::Proxy<'_>, String> {
    zbus::ProxyBuilder::new(conn)
        .destination(SERVICE)
        .map_err(|e| format!("proxy destination: {e}"))?
        .path(PATH)
        .map_err(|e| format!("proxy path: {e}"))?
        .interface(IFACE)
        .map_err(|e| format!("proxy interface: {e}"))?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .map_err(|e| format!("proxy build: {e}"))
}

/// 同步调用（注入/上下文采集都在同步命令上下文里跑）。超时视为不可用。
async fn call_with_timeout<F, T>(future: F, timeout: Duration) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, String>>,
{
    match tokio::time::timeout(timeout, future).await {
        Ok(result) => result,
        Err(_) => Err("fcitx5 bridge timeout".to_string()),
    }
}

async fn commit_text_async(text: &str) -> Result<(), String> {
    let conn = connect_async().await?;
    let proxy = build_proxy(&conn).await?;
    // 先清掉候选栏里的状态（"✨ 转写中…"）：否则提交后输入面板还挂着预编辑/
    // 候选，某些应用会把它当成未完成的输入。放在同一个连接里串行执行，
    // 避免异步 set_status 与 CommitText 竞争。
    let _ = proxy.call::<_, String, ()>("SetStatus", &String::new()).await;
    let (ok, reason): (bool, String) = proxy
        .call("CommitText", &(text,))
        .await
        .map_err(|e| format!("CommitText: {e}"))?;
    if ok {
        Ok(())
    } else {
        Err(reason)
    }
}

/// 提交文本到当前聚焦输入框（绕开 IME 状态，无乱码）。插件不可用 / 无焦点时 Err。
pub fn commit_text(text: &str) -> Result<(), String> {
    let text = text.to_string();
    tauri::async_runtime::block_on(call_with_timeout(
        commit_text_async(&text),
        CALL_TIMEOUT,
    ))
}

async fn update_preedit_async(text: &str, active: bool) -> Result<(), String> {
    let conn = connect_async().await?;
    let proxy = build_proxy(&conn).await?;
    proxy
        .call::<_, (String, bool), bool>("UpdatePreedit", &(text.to_string(), active))
        .await
        .map_err(|e| format!("UpdatePreedit: {e}"))?;
    Ok(())
}

/// 流式预编辑（部分结果实时预览）。失败静默（best-effort）。
pub fn update_preedit(text: &str, active: bool) -> Result<(), String> {
    let text = text.to_string();
    tauri::async_runtime::block_on(call_with_timeout(
        update_preedit_async(&text, active),
        Duration::from_millis(200),
    ))
}

async fn get_context_async() -> Result<BridgeContext, String> {
    let conn = connect_async().await?;
    let proxy = build_proxy(&conn).await?;
    let (has_focus, program, is_password, has_surrounding, before, selected, after): (
        bool,
        String,
        bool,
        bool,
        String,
        String,
        String,
    ) = proxy
        .call("GetContext", &())
        .await
        .map_err(|e| format!("GetContext: {e}"))?;
    Ok(BridgeContext {
        has_focus,
        program,
        is_password,
        has_surrounding,
        text_before: before,
        selected_text: selected,
        text_after: after,
    })
}

/// 读取聚焦输入上下文的程序名 / 密码框标志 / 前后文。桥接不可用返回 None。
pub fn get_context() -> Option<BridgeContext> {
    tauri::async_runtime::block_on(call_with_timeout(get_context_async(), CALL_TIMEOUT)).ok()
}

async fn set_status_async(text: &str) -> Result<(), String> {
    let conn = connect_async().await?;
    let proxy = build_proxy(&conn).await?;
    proxy
        .call::<_, String, ()>("SetStatus", &text.to_string())
        .await
        .map_err(|e| format!("SetStatus: {e}"))
}

/// 在 fcitx5 的候选栏显示 SayIt 状态（"🎤 录音中" / "✨ 转写中"），空串清除。
///
/// 用候选栏而不是悬浮窗：Wayland 下任何 toplevel 窗口 show 时都会被合成器激活，
/// 抢走目标应用焦点，fcitx5 随即关掉它的输入上下文，上屏报 no_focused_ic。
/// 候选栏是输入法自身 UI，不参与焦点竞争。失败静默（桥不在/无聚焦上下文时正常）。
pub fn set_status(text: &str) {
    let text = text.to_string();
    tauri::async_runtime::spawn(async move {
        if let Err(error) = set_status_async(&text).await {
            log::debug!("[fcitx5] SetStatus({text:?}) failed: {error}");
        }
    });
}

/// 通知插件当前录音状态（决定是否吞 Esc）。fire-and-forget，不阻塞调用方。
pub fn set_dictation_state(recording: bool, intercept_escape: bool) {
    let task = async move {
        let result = async {
            let conn = connect_async().await?;
            let proxy = build_proxy(&conn).await?;
            proxy
                .call::<_, (bool, bool), ()>(
                    "SetDictationState",
                    &(recording, intercept_escape),
                )
                .await
                .map_err(|e| format!("SetDictationState: {e}"))?;
            Ok::<(), String>(())
        };
        if let Err(error) = result.await {
            log::debug!("[fcitx5] SetDictationState({recording}) failed: {error}");
        }
    };
    tauri::async_runtime::spawn(task);
}

/// 桥接是否在线（供权限/诊断页查询）。
pub fn connected() -> bool {
    CONNECTION.get().is_some()
}

/// 启动信号订阅（main.rs setup 时调用）：HotkeyTriggered → Esc 取消动作；
/// FocusChanged → 日志记录（上下文在录音时现采，无需主动刷新）。
///
/// 桥可能**晚于**应用上线（用户在系统设置里重新应用虚拟键盘后，KWin 才拉起带插件的
/// fcitx5），因此连接带退避重试（上限 1 分钟）；流意外结束（如 fcitx5 重启）后重建。
pub fn init(app: tauri::AppHandle) {
    let task = async move {
        use futures_util::StreamExt;
        let mut backoff_ms = 2_000_u64;
        loop {
            let subscribed = async {
                let conn = connect_async().await?;
                let proxy = build_proxy(&conn).await?;
                proxy
                    .receive_signal("HotkeyTriggered")
                    .await
                    .map_err(|e| format!("subscribe: {e}"))
            }
            .await;
            match subscribed {
                Ok(mut stream) => {
                    log::info!("[fcitx5] signal subscription active");
                    backoff_ms = 2_000;
                    while let Some(message) = stream.next().await {
                        let Ok(action) = message.body().deserialize::<String>() else { continue };
                        if action == "escape_cancel" {
                            crate::keyboard::emit_escape_action_for_bridge(&app);
                        } else {
                            log::info!("[fcitx5] hotkey triggered: {action}");
                        }
                    }
                    log::warn!("[fcitx5] signal stream ended; resubscribing");
                }
                Err(error) => {
                    log::info!(
                        "[fcitx5] bridge not available ({error}); retrying in {backoff_ms}ms"
                    );
                }
            }
            tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
            backoff_ms = (backoff_ms * 2).min(60_000);
        }
    };
    tauri::async_runtime::spawn(task);
}
