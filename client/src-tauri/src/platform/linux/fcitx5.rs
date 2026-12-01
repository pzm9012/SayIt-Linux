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
//!
//! 连接与发送顺序：
//! - 连接缓存可**作废**（`fcitx5 -rd` 重启后旧连接是死的，缓存住就等于永久离线）；
//! - 状态类调用（SetStatus / SetDictationState）走单一发送队列串行执行，
//!   否则快速起停时后发的 `false`/空状态可能先到，插件停在「录音中 + 吞 Esc」。

#![allow(dead_code)] // 诊断页预留接口

use once_cell::sync::OnceCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const SERVICE: &str = "org.sayit.Fcitx5Bridge";
const PATH: &str = "/org/sayit/Fcitx5Bridge";
const IFACE: &str = "org.sayit.Fcitx5Bridge1";

/// 上屏 / 预编辑调用的超时：文本注入卡 300ms 以上用户体验会明显劣化。
const CALL_TIMEOUT: Duration = Duration::from_millis(300);

/// 退出时解除 Esc 拦截的预算：进程退出不该被 D-Bus 拖住，宁可失败交给插件 TTL。
const DISARM_TIMEOUT: Duration = Duration::from_millis(250);

static CONNECTION: OnceCell<tokio::sync::Mutex<Option<Arc<zbus::Connection>>>> = OnceCell::new();
/// 桥是否在线（`connected()` 要同步返回，不能去 await 连接锁）。
static BRIDGE_ONLINE: AtomicBool = AtomicBool::new(false);

/// 插件是否只认旧签名（无 peer 参数 / 无 selectionTruncated）。
///
/// 第一次撞到签名不匹配就记住，之后不再每次调用都白跑一趟新签名。
static PLUGIN_LEGACY: AtomicBool = AtomicBool::new(false);

/// 这个错误是不是「对方不认这个签名」，而不是「连接没了」或一次语义失败。
///
/// 不能把所有 `MethodError` 都算进来：`Failed`/`UnknownObject` 这类是瞬时或环境
/// 问题，误判会让 `PLUGIN_LEGACY` 粘住，本进程余生都对着新插件发旧签名。
fn is_signature_error(error: &zbus::Error) -> bool {
    match error {
        // 入参签名不被接受（新客户端 → 旧插件）。
        zbus::Error::MethodError(name, _, _) => {
            let name = name.as_str();
            name.ends_with("UnknownMethod")
                || name.ends_with("InvalidArgs")
                || name.ends_with("InvalidSignature")
        }
        // 返回值反序列化失败（新客户端按 8 元组读 7 元组，反之亦然）。
        zbus::Error::InvalidReply | zbus::Error::Variant(_) => true,
        _ => false,
    }
}

fn connection_cell() -> &'static tokio::sync::Mutex<Option<Arc<zbus::Connection>>> {
    CONNECTION.get_or_init(|| tokio::sync::Mutex::new(None))
}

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
    /// 选区超过插件侧上限、已被丢弃（前端据此不要走「替换选区」）。
    pub selection_truncated: bool,
}

/// 这个 zbus 错误是否说明「连接本身已经不可用」（而不是一次语义失败）。
fn invalidates_connection(error: &zbus::Error) -> bool {
    match error {
        // 会话总线断开 / 写管道关闭。
        zbus::Error::InputOutput(_) => true,
        // org.freedesktop.DBus.Error.ServiceUnknown：插件随 fcitx5 一起没了。
        zbus::Error::FDO(inner) => matches!(
            **inner,
            zbus::fdo::Error::ServiceUnknown(_) | zbus::fdo::Error::Disconnected(_) | zbus::fdo::Error::Failed(_)
        ),
        zbus::Error::MethodError(name, _, _) => {
            let name = name.as_str();
            name.ends_with("ServiceUnknown") || name.ends_with("NoReply") || name.ends_with("Disconnected")
        }
        _ => false,
    }
}

/// 作废连接缓存：下次调用重新建连 + 重新 Ping，`connected()` 也随之为 false。
async fn invalidate_connection() {
    BRIDGE_ONLINE.store(false, Ordering::SeqCst);
    *connection_cell().lock().await = None;
}

/// 失败收尾：连接类错误顺便作废缓存，其余只格式化。
async fn fail<T>(context: &str, error: zbus::Error) -> Result<T, String> {
    if invalidates_connection(&error) {
        invalidate_connection().await;
    }
    Err(format!("{context}: {error}"))
}

/// 统一处理 D-Bus 调用结果：连接类错误顺便作废缓存。
async fn unwrap_call<T>(context: &str, result: zbus::Result<T>) -> Result<T, String> {
    match result {
        Ok(value) => Ok(value),
        Err(error) => {
            if invalidates_connection(&error) {
                invalidate_connection().await;
            }
            Err(format!("{context}: {error}"))
        }
    }
}

async fn connect_async() -> Result<Arc<zbus::Connection>, String> {
    let mut guard = connection_cell().lock().await;
    if let Some(conn) = guard.as_ref() {
        return Ok(conn.clone());
    }
    let conn = Arc::new(
        zbus::Connection::session()
            .await
            .map_err(|e| format!("session bus connect: {e}"))?,
    );
    // 只有桥接插件在线才缓存连接；否则每次调用重连一次，直到插件装好。
    let probe = async {
        let proxy = build_proxy(&conn).await.map_err(zbus::Error::Failure)?;
        proxy
            .call::<_, (), (bool, String)>("Ping", &())
            .await
            .map(|_| ())
    };
    match probe.await {
        Ok(()) => {
            *guard = Some(conn.clone());
            BRIDGE_ONLINE.store(true, Ordering::SeqCst);
            Ok(conn)
        }
        Err(error) => {
            BRIDGE_ONLINE.store(false, Ordering::SeqCst);
            Err(error.to_string())
        }
    }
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
    let _ = unwrap_call("SetStatus", proxy.call::<_, String, ()>("SetStatus", &String::new()).await).await;
    let (ok, reason): (bool, String) =
        unwrap_call("CommitText", proxy.call("CommitText", &(text,)).await).await?;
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
    let shown = unwrap_call(
        "UpdatePreedit",
        proxy
            .call::<_, (String, bool), bool>("UpdatePreedit", &(text.to_string(), active))
            .await,
    )
    .await?;
    if shown {
        Ok(())
    } else {
        // 插件侧 false = 没有聚焦的输入上下文；调用方不必再等，按失败处理。
        Err("no_focused_ic".to_string())
    }
}

/// 流式预编辑（部分结果实时预览）。失败静默（best-effort）。
///
/// async：以前是同步函数里 `block_on`，而 Tauri 的同步命令跑在主线程上——
/// 每个 partial 结果都可能把 UI 卡住最多 200ms。
pub async fn update_preedit(text: &str, active: bool) -> Result<(), String> {
    call_with_timeout(
        update_preedit_async(text, active),
        Duration::from_millis(200),
    )
    .await
}

async fn get_context_async() -> Result<BridgeContext, String> {
    let conn = connect_async().await?;
    let proxy = build_proxy(&conn).await?;

    if !PLUGIN_LEGACY.load(Ordering::Relaxed) {
        match proxy
            .call::<_, (), (bool, String, bool, bool, String, String, String, bool)>(
                "GetContext",
                &(),
            )
            .await
        {
            Ok((has_focus, program, is_password, has_surrounding, before, selected, after, truncated)) => {
                return Ok(BridgeContext {
                    has_focus,
                    program,
                    is_password,
                    has_surrounding,
                    text_before: before,
                    selected_text: selected,
                    text_after: after,
                    selection_truncated: truncated,
                });
            }
            Err(error) if is_signature_error(&error) => {
                // 旧插件（AppImage 用户手动装的那种）：记住降级，下次直接走旧签名。
                PLUGIN_LEGACY.store(true, Ordering::Relaxed);
                log::info!("[fcitx5] plugin predates GetContext v2; switching to legacy signature");
            }
            Err(error) => return fail("GetContext", error).await,
        }
    }

    let (has_focus, program, is_password, has_surrounding, before, selected, after): (
        bool,
        String,
        bool,
        bool,
        String,
        String,
        String,
    ) = match proxy.call("GetContext", &()).await {
        Ok(value) => value,
        Err(error) => return fail("GetContext", error).await,
    };
    Ok(BridgeContext {
        has_focus,
        program,
        is_password,
        has_surrounding,
        text_before: before,
        selected_text: selected,
        text_after: after,
        selection_truncated: false,
    })
}

/// 读取聚焦输入上下文的程序名 / 密码框标志 / 前后文。桥接不可用返回 None。
pub fn get_context() -> Option<BridgeContext> {
    tauri::async_runtime::block_on(call_with_timeout(get_context_async(), CALL_TIMEOUT)).ok()
}

/// 状态类调用：串行队列的一条消息。
enum Outbound {
    Status(String),
    Dictation { recording: bool, intercept_escape: bool },
}

static OUTBOUND: OnceCell<tokio::sync::mpsc::UnboundedSender<Outbound>> = OnceCell::new();

/// 状态类调用的单一发送队列。
///
/// 以前每次调用各 spawn 一个任务、各建一个 proxy：快速起停时两条消息在总线上
/// 没有顺序保证，后发的 `false` 可能先到，插件就停在「录音中 + 吞 Esc」。
/// 一个消费者按 FIFO 逐条 await，顺序天然成立。
fn outbound() -> &'static tokio::sync::mpsc::UnboundedSender<Outbound> {
    OUTBOUND.get_or_init(|| {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<Outbound>();
        tauri::async_runtime::spawn(async move {
            while let Some(item) = receiver.recv().await {
                let result = call_with_timeout(
                    async move {
                        match item {
                            Outbound::Status(text) => set_status_async(&text).await,
                            Outbound::Dictation { recording, intercept_escape } => {
                                set_dictation_state_async(recording, intercept_escape).await
                            }
                        }
                    },
                    CALL_TIMEOUT,
                )
                .await;
                if let Err(error) = result {
                    log::debug!("[fcitx5] outbound call failed: {error}");
                }
            }
        });
        sender
    })
}

async fn set_status_async(text: &str) -> Result<(), String> {
    let conn = connect_async().await?;
    let proxy = build_proxy(&conn).await?;
    unwrap_call("SetStatus", proxy.call::<_, String, ()>("SetStatus", &text.to_string()).await).await?;
    Ok(())
}

/// 在 fcitx5 的候选栏显示 SayIt 状态（"🎤 录音中" / "✨ 转写中"），空串清除。
///
/// 用候选栏而不是悬浮窗：Wayland 下任何 toplevel 窗口 show 时都会被合成器激活，
/// 抢走目标应用焦点，fcitx5 随即关掉它的输入上下文，上屏报 no_focused_ic。
/// 候选栏是输入法自身 UI，不参与焦点竞争。失败静默（桥不在/无聚焦上下文时正常）。
pub fn set_status(text: &str) {
    let _ = outbound().send(Outbound::Status(text.to_string()));
}

async fn set_dictation_state_async(recording: bool, intercept_escape: bool) -> Result<(), String> {
    let conn = connect_async().await?;
    let proxy = build_proxy(&conn).await?;

    if !PLUGIN_LEGACY.load(Ordering::Relaxed) {
        // 把本连接的唯一总线名一起发过去：插件监听它，SayIt 崩溃/被 kill 时
        // 名字消失即刻解除 Esc 拦截，不必等 TTL。
        let peer = conn.unique_name().map(|name| name.to_string()).unwrap_or_default();
        match proxy
            .call::<_, (bool, bool, &str), ()>(
                "SetDictationState",
                &(recording, intercept_escape, peer.as_str()),
            )
            .await
        {
            Ok(()) => return Ok(()),
            Err(error) if is_signature_error(&error) => {
                // 旧插件只认 (bb)：记住降级，否则每次调用都要多跑一趟失败请求。
                PLUGIN_LEGACY.store(true, Ordering::Relaxed);
                log::info!("[fcitx5] plugin predates SetDictationState v2; using legacy signature");
            }
            Err(error) => return fail("SetDictationState", error).await,
        }
    }

    match proxy
        .call::<_, (bool, bool), ()>("SetDictationState", &(recording, intercept_escape))
        .await
    {
        Ok(()) => Ok(()),
        Err(error) => fail("SetDictationState", error).await,
    }
}

/// 通知插件当前录音状态（决定是否吞 Esc）。入队即返回，不阻塞调用方。
pub fn set_dictation_state(recording: bool, intercept_escape: bool) {
    let _ = outbound().send(Outbound::Dictation { recording, intercept_escape });
}

/// 退出时**同步**解除 Esc 拦截。
///
/// 不能用 spawn：`RunEvent::Exit` 一返回进程就销毁运行时，排队中的 D-Bus 消息
/// 直接丢，插件会带着 dictationActive=true 留到 TTL 到期（用户按 Esc 没反应）。
/// 这里用独立线程 + 独立 current_thread runtime + 全新连接：既不依赖即将销毁的
/// 全局运行时，也不受缓存连接所属运行时影响。整体上限 [`DISARM_TIMEOUT`]。
pub fn disarm_blocking() {
    let worker = std::thread::spawn(|| {
        let result = (|| -> Result<(), String> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("runtime: {e}"))?;
            runtime.block_on(call_with_timeout(
                async {
                    let conn = zbus::Connection::session()
                        .await
                        .map_err(|e| format!("session bus connect: {e}"))?;
                    let proxy = build_proxy(&conn).await?;
                    // 这里是全新连接、独立 runtime：**不能**用 unwrap_call（它会去抢
                    // 全局 CONNECTION 锁，而那个锁属于即将销毁的主运行时）。
                    if PLUGIN_LEGACY.load(Ordering::Relaxed) {
                        proxy
                            .call::<_, (bool, bool), ()>("SetDictationState", &(false, false))
                            .await
                            .map_err(|e| format!("SetDictationState: {e}"))?;
                        return Ok(());
                    }
                    // 退出时也要带上自己的唯一名，否则插件会把它当成「没收到 peer」。
                    let peer = conn.unique_name().map(|name| name.to_string()).unwrap_or_default();
                    match proxy
                        .call::<_, (bool, bool, &str), ()>(
                            "SetDictationState",
                            &(false, false, peer.as_str()),
                        )
                        .await
                    {
                        Ok(()) => Ok(()),
                        Err(error) if is_signature_error(&error) => {
                            // 旧插件：退回 (bb) 签名。
                            proxy
                                .call::<_, (bool, bool), ()>(
                                    "SetDictationState",
                                    &(false, false),
                                )
                                .await
                                .map_err(|e| format!("SetDictationState: {e}"))
                        }
                        Err(error) => Err(format!("SetDictationState: {error}")),
                    }
                },
                DISARM_TIMEOUT,
            ))
        })();
        if let Err(error) = result {
            log::warn!("[fcitx5] disarm on exit failed: {error}");
        }
    });
    let _ = worker.join();
}

/// 桥接是否在线（供权限/诊断页查询）。
pub fn connected() -> bool {
    BRIDGE_ONLINE.load(Ordering::SeqCst)
}

/// 启动信号订阅（main.rs setup 时调用）：HotkeyTriggered → Esc 取消动作。
///
/// 桥可能**晚于**应用上线（用户在系统设置里重新应用虚拟键盘后，KWin 才拉起带插件的
/// fcitx5），因此连接带退避重试（上限 1 分钟）；流意外结束（如 fcitx5 重启）后
/// 作废连接缓存再重建，否则会拿死连接反复重试。
pub fn init(app: tauri::AppHandle) {
    let task = async move {
        use futures_util::StreamExt;
        let mut backoff_ms = 2_000_u64;
        loop {
            let subscribed = async {
                let conn = connect_async().await?;
                let proxy = build_proxy(&conn).await?;
                let stream = proxy
                    .receive_signal("HotkeyTriggered")
                    .await
                    .map_err(|e| format!("subscribe: {e}"))?;
                Ok::<_, String>((stream, conn))
            }
            .await;
            match subscribed {
                Ok((mut stream, conn)) => {
                    log::info!("[fcitx5] signal subscription active");
                    backoff_ms = 2_000;
                    // fcitx5 重启时 session bus 本身不断，hotkey 流也不会结束——
                    // 只靠 `stream.next()` 收尾的话 BRIDGE_ONLINE 会一直是 true
                    //（Wayland 悬浮窗被永久抑制、界面上零反馈）。订阅
                    // NameOwnerChanged 才能实时感知桥的来去。
                    let mut owner_changes = match zbus::fdo::DBusProxy::new(&conn).await {
                        Ok(dbus) => dbus
                            .receive_name_owner_changed_with_args(&[(0, SERVICE)])
                            .await
                            .ok(),
                        Err(error) => {
                            log::warn!("[fcitx5] cannot watch bridge name: {error}");
                            None
                        }
                    };

                    loop {
                        let owner_change = async {
                            match owner_changes.as_mut() {
                                Some(stream) => stream.next().await,
                                None => std::future::pending().await,
                            }
                        };
                        tokio::select! {
                            message = stream.next() => {
                                let Some(message) = message else { break };
                                let Ok(action) = message.body().deserialize::<String>() else { continue };
                                if action == "escape_cancel" {
                                    crate::keyboard::emit_escape_action_for_bridge(&app);
                                } else {
                                    log::info!("[fcitx5] hotkey triggered: {action}");
                                }
                            }
                            change = owner_change => {
                                let Some(change) = change else { break };
                                let Ok(args) = change.args() else { continue };
                                if args.name() != SERVICE {
                                    continue;
                                }
                                // 无论出现还是消失，都作废连接缓存：下次调用重新 Ping，
                                // BRIDGE_ONLINE 跟着回到真实值。
                                invalidate_connection().await;
                                if args.new_owner().is_none() {
                                    log::warn!("[fcitx5] bridge disappeared; marked offline");
                                } else {
                                    // 桥重新出现可能是插件刚被升级：清掉「旧插件」
                                    // 标记，下次调用重新按新签名试一次。
                                    PLUGIN_LEGACY.store(false, Ordering::Relaxed);
                                    log::info!("[fcitx5] bridge appeared; reconnecting");
                                }
                                break;
                            }
                        }
                    }

                    log::warn!("[fcitx5] signal stream ended; resubscribing");
                    // fcitx5 重启后旧连接已死，不清掉就会一直从这里重试同一个坏连接。
                    invalidate_connection().await;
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
