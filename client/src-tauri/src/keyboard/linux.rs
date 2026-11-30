//! Linux 键盘事件源（X11 会话）。
//!
//! 与 Windows `low_level_keyboard_proc` / macOS `tap_callback` 一一对应：
//! X11 侧用 XInput2 的 passive grab（同步模式）实现「先看到、再决定是否吞」——
//! 事件命中抓取后先冻结设备，钩子处理后要么吞掉（AllowEvents AsyncDevice），
//! 要么原样回放给前台应用（ReplayDevice）。事件入口把 X keycode 翻译成统一
//! Windows VK 键 ID，之后的 PTT 代次、组合键位图、Esc / 卡片快捷键闸门、看门狗
//! 全部复用 mod.rs 里的实现。
//!
//! 与 macOS 不同的几处：
//! - **修饰键永远放行**（与 mac 同理：X11 的修饰状态在内核/服务端维护，吞掉修饰键
//!   不会让后续按键失去修饰位，只会错乱）。
//! - 抓取是**静态**的：PTT / 免提 / AI 开关的单键用异步抓取（命中即吞）；
//!   Esc 与卡片 Ctrl+C 用同步抓取（逐事件决定吞或回放）。设置变更走
//!   `KeyboardHookManager::reconfigure()`（stop + start），钩子线程重启时重建抓取。
//! - **录制捕获模式**下松开全部抓取，让按键照常进入 WebView 绑定；鼠标侧键改为
//!   抓取上报（对应 Windows 的 WH_MOUSE_LL 捕获路径）。
//! - Wayland 会话不支持 X11 抓取，connect 失败时钩子线程空转等待 stop
//!   （Wayland 侧的 Portal / fcitx5 方案见 docs/LINUX.md）。

use super::*;
use crate::platform::linux::SessionKind;
use crate::platform::linux::x11::{
    self, X11Client, ALL_MODIFIER_VKS, MOD_ALT, MOD_CONTROL, MOD_META, MOD_SHIFT,
};
use std::path::PathBuf;
use std::time::Duration;

/// 当前这一代钩子线程的停止标志。
///
/// 曾经是单个全局 `AtomicBool`：`stop()` 置 true 后旧线程可能还阻塞在
/// `fetch_events()` 里没退出，而紧接着的 `start()` 立刻把它重置为 false——
/// 旧线程从此永不退出，与新线程抢同一批事件，线程与 fd 一起泄漏。
/// 改为每一代各持一个 `Arc<AtomicBool>`，新代不会影响旧代。
static ACTIVE_STOP: std::sync::OnceLock<Mutex<Option<Arc<AtomicBool>>>> = std::sync::OnceLock::new();

/// 钩子线程是否真的在跑（诊断页 hotkeyActive 用，别再硬编码 true）。
static HOOK_ACTIVE: AtomicBool = AtomicBool::new(false);

/// 裕子线程是否存活：事件源就绪期间为 true，线程退出（含异常）自动复位。
pub(crate) fn hook_active() -> bool {
    HOOK_ACTIVE.load(Ordering::SeqCst)
}

/// 进入 hook_thread 时置位、离开时（含 panic 展开）复位。
struct HookActiveGuard;
impl Drop for HookActiveGuard {
    fn drop(&mut self) {
        HOOK_ACTIVE.store(false, Ordering::SeqCst);
    }
}

fn active_stop() -> &'static Mutex<Option<Arc<AtomicBool>>> {
    ACTIVE_STOP.get_or_init(|| Mutex::new(None))
}

/// 让**当前世代**的钩子线程退出（KeyboardHookManager::stop() 调用；轮询间隔内生效）。
pub fn request_hook_thread_stop() {
    let guard = active_stop().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(stop) = guard.as_ref() {
        stop.store(true, Ordering::SeqCst);
    }
}

/// 事件循环轮询间隔。X11 没有跨线程唤醒机制（不像 Windows 的 PostThreadMessage），
/// 用短轮询同时兼顾「事件延迟」与「stop / 录制捕获翻转的响应速度」。
const POLL_INTERVAL_MS: u64 = 10;

/// 钩子线程主体。结构与 macos.rs 的 hook_thread 相同：action 队列 → dispatcher 线程，
/// 成员看门狗，退出时按 FIFO 排入配对的 up 和 Shutdown。
pub(super) fn hook_thread(state: Arc<HookSharedState>, tx: std::sync::mpsc::Sender<u32>) {
    log::info!(
        "X11 keyboard hook thread starting, ptt_setting={} vk_codes={:?}",
        state.ptt_setting, state.ptt_vk_codes
    );

    let (action_tx, action_rx) = std::sync::mpsc::channel::<HookAction>();
    let watchdog_action_tx = action_tx.clone();
    let member_watchdog = spawn_ptt_member_watchdog(state.clone(), action_tx.clone());
    let dispatcher_thread = spawn_dispatcher(state.clone(), action_rx, watchdog_action_tx);

    HOOK_STATE.with(|s| *s.borrow_mut() = Some(state.clone()));
    HOOK_ACTION_TX.with(|s| *s.borrow_mut() = Some(action_tx.clone()));

    HOOK_ACTIVE.store(true, Ordering::SeqCst);
    let _active_guard = HookActiveGuard;

    // 本代自己的停止标志（新 start() 不会重置上一代的，旧线程能自行退出）。
    let stop = Arc::new(AtomicBool::new(false));
    {
        let mut slot = active_stop().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *slot = Some(stop.clone());
    }
    // 与 mac 相同：没有 Windows 式的线程消息 id，用 1 占位告诉 start() 线程已起来。
    let _ = tx.send(1);

    // ── 事件源选择 ──
    // Wayland 会话 + evdev 可读（用户在 input 组）→ 物理事件源：覆盖全部应用、
    // 支持单修饰键 PTT，但事件不可消费（透传，见 evdev.rs 头注释）。
    // 其余情况走 X11 路径（X11 会话 / XWayland 应用；portal 覆盖 Wayland 组合键）。
    let use_evdev = SessionKind::detect() == SessionKind::Wayland
        && crate::platform::linux::evdev::has_readable_keyboards();

    if use_evdev {
        crate::platform::linux::evdev::mark_active();
        crate::commands::system::write_log_line(
            "[evdev] active — physical keyboard events drive the state machine (x11 grabs skipped)",
        );
        let devices = crate::platform::linux::evdev::keyboard_devices();
        let mut handles = Vec::new();
        for (path, name) in devices {
            crate::commands::system::write_log_line(&format!(
                "[evdev] listening {path:?} ({name})"
            ));
            let thread_state = state.clone();
            let thread_action_tx = action_tx.clone();
            let thread_stop = stop.clone();
            handles.push(thread::spawn(move || {
                evdev_device_loop(path, name, thread_state, thread_action_tx, thread_stop);
            }));
        }
        // evdev 线程自己检查本代停止标志（阻塞读上最多滞后一次按键）
        while !stop.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(200));
        }
        for handle in handles {
            // 阻塞读中的线程要等下一次按键才看到停止标志；不 join，避免卡住 stop()。
            // shortcut: 设备线程可能滞留到下一次按键，届时自行退出；改为非阻塞读
            // + poll 可消除滞留，代价是要自己处理 EAGAIN。
            let _ = handle;
        }
        // 停掉后必须复位激活标记与按键表，否则下一代会把旧状态当成真实键态。
        crate::platform::linux::evdev::mark_inactive();
    } else {
    match X11Client::connect() {
        Ok(client) => {
            if let Err(error) = client.select_input_events() {
                crate::commands::system::write_log_line(&format!(
                    "[x11-hook] select_input_events failed: {error}"
                ));
            }
            let mut grabber = HookGrabber::new(&client, &state);
            // Wayland 会话不设 passive grab：KWin/XWayland 会把 X11 grab 当作
            // 「输入被 X 独占」，在 grab 生效期间抑制 Wayland 客户端的键盘焦点——
            // 实测表现为录音期间目标应用（Firefox）丢失输入上下文，fcitx5 的
            // CommitText/候选栏全部拿不到 IC。而 Wayland 应用本来就吞不了键，
            // 抓取除了造成这个副作用没有收益；raw 事件监听足以触发快捷键。
            let grab_plan = if SessionKind::detect() == SessionKind::Wayland {
                GrabPlan::none()
            } else {
                GrabPlan::normal(&state)
            };
            grabber.apply(&client, grab_plan);
            crate::commands::system::write_log_line(&format!(
                "[x11-hook] grabs installed (ptt={:?} hf={:?} ai={:?})",
                state.ptt_vk_codes, state.hf_vk_codes, state.ai_toggle_vk_codes,
            ));

            let mut tracker = ModifierTracker::default();
            let mut last_capture = SHORTCUT_CAPTURE.load(Ordering::SeqCst);
            while !stop.load(Ordering::SeqCst) {
                // 录制捕获模式翻转：松开键盘抓取，改为捕获鼠标侧键。
                let capture = SHORTCUT_CAPTURE.load(Ordering::SeqCst);
                if capture != last_capture {
                    last_capture = capture;
                    // 同上：Wayland 下不做任何抓取（含录制快捷键时的捕获模式）。
                    let plan = if SessionKind::detect() == SessionKind::Wayland {
                        GrabPlan::none()
                    } else if capture {
                        GrabPlan::capture_mode()
                    } else {
                        GrabPlan::normal(&state)
                    };
                    grabber.apply(&client, plan);
                }

                match client.poll_event() {
                    Ok(Some(event)) => {
                        handle_event(&client, &state, event, &mut tracker, &grabber);
                        continue; // 有事件就连续清空，不留轮询延迟
                    }
                    Ok(None) => thread::sleep(Duration::from_millis(POLL_INTERVAL_MS)),
                    Err(error) => {
                        // 连接异常：X 断开（会话注销）时发生。记录并慢轮询等待 stop，
                        // 避免疯狂打日志。
                        log::warn!("X11 poll_for_event failed: {error:?}");
                        crate::commands::system::write_log_line("[x11-hook] connection lost; idling");
                        thread::sleep(Duration::from_millis(500));
                    }
                }
            }

            grabber.apply(&client, GrabPlan::none());
            log::info!("X11 keyboard hook removed");
        }
        Err(error) => {
            // 无 X server 且无 evdev（纯 Wayland 会话，未加入 input 组）。
            // Portal GlobalShortcuts 仍可触发组合键，这里只空转等待 stop。
            crate::commands::system::write_log_line(&format!(
                "[x11-hook] X11 unavailable ({error}); hook idle (portal covers combo shortcuts; add user to input group for evdev)"
            ));
            while !stop.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(200));
            }
        }
    }
    } // end if !use_evdev

    // 收尾与 mac 相同：先等成员看门狗退出，再用回调同一个 sender 排入配对 up 和 Shutdown。
    state.ptt_hook_alive.store(false, Ordering::SeqCst);
    if let Some(handle) = member_watchdog {
        if handle.join().is_err() {
            crate::commands::system::write_log_line("[ptt-lifecycle] member watchdog panicked while stopping");
        }
    }
    HOOK_ACTION_TX.with(|s| {
        if let Some(sender) = s.borrow_mut().take() {
            clear_ptt_members(&state);
            let vk = state.ptt_vk_codes.first().copied().unwrap_or(0);
            let _ = queue_ptt_release(&sender, &state.ptt_active_generation, None, vk, "manager_stop");
            let _ = sender.send(HookAction::Shutdown);
        }
    });
    HOOK_STATE.with(|s| *s.borrow_mut() = None);
    if dispatcher_thread.join().is_err() {
        crate::commands::system::write_log_line("[ptt-lifecycle] dispatcher thread panicked while stopping");
    }
}

// ─── 抓取计划 ───

/// 一组 passive grab / ungrab 操作。
struct GrabPlan {
    /// (vk, x_modifier_mask, sync)
    keys: Vec<(u32, u32, bool)>,
    /// (vk, sync)
    buttons: Vec<(u32, bool)>,
}

impl GrabPlan {
    fn none() -> Self {
        Self { keys: Vec::new(), buttons: Vec::new() }
    }

    /// 常态：PTT/免提/AI 开关单键（异步吞），Esc 与卡片 Ctrl+C（同步、逐事件决定），
    /// 配置为鼠标键的成员（异步吞）。
    fn normal(state: &HookSharedState) -> Self {
        let mut keys = Vec::new();
        let mut buttons = Vec::new();
        let sync_esc = true;

        // PTT 成员：修饰键成员不抓（永远放行，用原始事件记账）；主键按组合修饰位抓。
        for (index, &vk) in state.ptt_vk_codes.iter().enumerate() {
            let is_modifier_member = state.ptt_modifier_mask & (1_u64 << index) != 0;
            if x11::button_for_mouse_vk(vk).is_some() {
                buttons.push((vk, false));
                continue;
            }
            if is_modifier_member {
                continue;
            }
            // 组合里其它成员（修饰键）贡献的 X 修饰位掩码
            let combo_mask = state
                .ptt_vk_codes
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != index && state.ptt_modifier_mask & (1_u64 << i) != 0)
                .filter_map(|(_, &member_vk)| modifier_x_mask(member_vk))
                .fold(0_u32, |acc, mask| acc | mask);
            keys.push((vk, combo_mask, false));
        }

        // 免提 / AI 开关：单键（组合由 global_shortcut 处理），鼠标键走按钮抓取。
        for &vk in state.hf_vk_codes.iter().chain(state.ai_toggle_vk_codes.iter()) {
            if x11::button_for_mouse_vk(vk).is_some() {
                buttons.push((vk, false));
            } else {
                keys.push((vk, 0, false));
            }
        }

        // Esc / 卡片 Ctrl+C：同步抓取，事件到达后再决定吞或回放。
        keys.push((0x1B, 0, sync_esc)); // Esc
        keys.push((0x43, ctrl_x_mask(), sync_esc)); // C

        Self { keys, buttons }
    }

    /// 录制捕获模式：键盘全放行（让 WebView 收到按键去绑定），只抓鼠标键上报。
    fn capture_mode() -> Self {
        Self {
            keys: Vec::new(),
            buttons: vec![(0x04, false), (0x05, false), (0x06, false)],
        }
    }
}

/// 修饰键 VK → X 修饰位（借共享连接的键位表；拿不到时返回 None 跳过该成员）。
fn modifier_x_mask(vk: u32) -> Option<u32> {
    x11::with_shared_client(|client| client.keymap.modifier_mask_for_vk(vk)).flatten()
}

/// 左 Ctrl 的 X 修饰位（卡片 Ctrl+C）。
fn ctrl_x_mask() -> u32 {
    modifier_x_mask(0xA2).unwrap_or(1 << 2) // ControlMask 兜底
}

/// 抓取执行器：按计划 diff 应用 grab / ungrab。
struct HookGrabber {
    current: GrabPlan,
    /// **实际抓取成功**的键 / 按钮。
    ///
    /// raw 事件与抓取后的设备事件是同一物理按键的两条通道：已抓取的键只能由设备
    /// 事件驱动状态机，否则一次按键会跑两遍（PTT 代次、免提布防、消费位图全部错乱，
    /// 组合主键还会因为第二次进来时状态已变而漏给前台应用）。抓取失败（被别的
    /// 客户端先抓）时设备事件不会来，raw 必须继续驱动。
    grabbed_keys: Vec<(u32, u32)>,
    grabbed_buttons: Vec<u32>,
}

impl HookGrabber {
    fn new(_client: &X11Client, _state: &HookSharedState) -> Self {
        Self {
            current: GrabPlan::none(),
            grabbed_keys: Vec::new(),
            grabbed_buttons: Vec::new(),
        }
    }

    /// 这个 VK 此刻是否已被抓取（raw 事件应让位给设备事件）。
    /// 必须连修饰位一起比：Ctrl+Esc 这类带额外修饰的按键不会命中 Esc 的抓取，
    /// 只比 VK 会让它们彻底消失。
    fn holds_key(&self, vk: u32, pressed_mask: u32) -> bool {
        self.grabbed_keys
            .iter()
            .any(|(v, mask)| *v == vk && x11::grab_mask_matches(*mask, pressed_mask))
    }

    fn holds_button(&self, vk: u32, pressed_mask: u32) -> bool {
        self.grabbed_buttons
            .iter()
            .any(|v| *v == vk && x11::grab_mask_matches(0, pressed_mask))
    }

    fn apply(&mut self, client: &X11Client, plan: GrabPlan) {
        // 先松不再需要的，再把整份计划重新抓一遍并记录哪些真的成功。
        for (vk, mask, _) in &self.current.keys {
            if !plan.keys.iter().any(|(v, m, _)| v == vk && m == mask) {
                client.ungrab_key(*vk, *mask);
            }
        }
        for (vk, _) in &self.current.buttons {
            if !plan.buttons.iter().any(|(v, _)| v == vk) {
                client.ungrab_button(*vk);
            }
        }
        self.current = plan;
        self.refresh_grabbed(client);
    }

    /// 按当前计划重新探测「哪些抓取真的成功了」（X11 没有查询抓取状态的廉价接口，
    /// 重抓一次即为探测；失败时保持未抓取，raw 继续兜底）。
    fn refresh_grabbed(&mut self, client: &X11Client) {
        self.grabbed_keys.clear();
        self.grabbed_buttons.clear();
        for (vk, mask, sync) in &self.current.keys {
            if client.grab_key(*vk, *mask, *sync) {
                self.grabbed_keys.push((*vk, *mask));
            }
        }
        for (vk, sync) in &self.current.buttons {
            if client.grab_button(*vk, *sync) {
                self.grabbed_buttons.push(*vk);
            }
        }
    }
}

// ─── 修饰键跟踪（原始事件不带 mods，自己记账）───

#[derive(Default)]
struct ModifierTracker {
    down: [bool; ALL_MODIFIER_VKS.len()],
}

impl ModifierTracker {
    fn flags(&self) -> u32 {
        x11::modifier_flags_from_states(&self.down)
    }

    /// 当前修饰键状态对应的 X 修饰位（判断是否命中 passive grab 用）。
    fn x_mask(&self, keymap: &x11::X11Keymap) -> u32 {
        x11::modifier_mask_from_states(&self.down, keymap)
    }

    fn update(&mut self, vk: u32, down: bool) {
        if let Some(index) = ALL_MODIFIER_VKS.iter().position(|&candidate| candidate == vk) {
            self.down[index] = down;
        }
    }
}

// ─── evdev 物理事件源 ───

/// 单个 evdev 设备的阻塞读循环（Wayland 会话且设备可读时由 hook_thread 启动）。
/// 与 X11 路径同构：键码经 keymap 翻译 → 共享状态机（process_key/process_mouse），
/// 只是 evdev 无法消费事件（can_consume=false），热键透传给前台应用。
fn evdev_device_loop(
    path: PathBuf,
    name: String,
    state: Arc<HookSharedState>,
    action_tx: std::sync::mpsc::Sender<HookAction>,
    stop: Arc<AtomicBool>,
) {
    // 与 hook_thread 相同的线程上下文：thread-local 状态 + action 队列
    HOOK_STATE.with(|s| *s.borrow_mut() = Some(state.clone()));
    HOOK_ACTION_TX.with(|s| *s.borrow_mut() = Some(action_tx.clone()));
    let mut tracker = ModifierTracker::default();

    // 注意用 `::evdev` 指向 extern crate——本模块的 evdev 指 platform 子模块
    let mut device = match ::evdev::Device::open(&path) {
        Ok(device) => device,
        Err(error) => {
            crate::commands::system::write_log_line(&format!(
                "[evdev] open {path:?} failed: {error}"
            ));
            return;
        }
    };
    crate::commands::system::write_log_line(&format!("[evdev] event loop started ({name})"));

    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        // fetch_events 为阻塞读：STOP 后最多滞后到下一次按键
        let events = match device.fetch_events() {
            Ok(events) => events,
            Err(error) => {
                crate::commands::system::write_log_line(&format!(
                    "[evdev] {name} read failed: {error} (device removed?)"
                ));
                break;
            }
        };
        for event in events {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            if event.event_type() != ::evdev::EventType::KEY {
                continue;
            }
            let code = event.code();
            let value = event.value();
            let is_kdown = value != 0; // 1 = 按下，2 = 自动重复（状态机按 repeat 语义处理）
            let is_kup = value == 0;
            crate::platform::linux::evdev::apply_key_event(code, is_kdown);

            let Some(vk) = crate::platform::linux::keymap::vk_for_evdev(code) else {
                continue;
            };
            if is_kdown {
                tracker.update(vk, true);
            } else {
                tracker.update(vk, false);
            }
            let flags = tracker.flags();
            if x11::button_for_mouse_vk(vk).is_some() {
                process_mouse(&state, vk, is_kdown);
            } else {
                let is_modifier = ALL_MODIFIER_VKS.contains(&vk);
                process_key(&state, vk, is_kdown, is_kup, is_modifier, flags, false);
            }
        }
    }

    HOOK_STATE.with(|s| *s.borrow_mut() = None);
    HOOK_ACTION_TX.with(|s| *s.borrow_mut() = None);
    crate::commands::system::write_log_line(&format!("[evdev] event loop exited ({name})"));
}

// ─── 事件分发 ───

fn handle_event(
    client: &X11Client,
    state: &Arc<HookSharedState>,
    event: x11rb::protocol::Event,
    tracker: &mut ModifierTracker,
    grabber: &HookGrabber,
) {
    use x11rb::protocol::Event as XEvent;
    // 与 Windows/macOS 相同的健康埋点：回调耗时上限 + 最近一次回调时间。
    let _timer = CallbackTimer(std::time::Instant::now());
    LAST_CALLBACK_MS.store(now_ms(), Ordering::Relaxed);
    match event {
        // raw 事件只负责「记账 + 未被抓取的键」。已被抓取的键会紧跟一条设备事件，
        // 由它驱动状态机（见 HookGrabber::grabbed_keys 的说明）。
        XEvent::XinputRawKeyPress(ev) => {
            let Some(vk) = client.keymap.vk_for_keycode(ev.detail as u16) else { return };
            tracker.update(vk, true);
            if grabber.holds_key(vk, tracker.x_mask(&client.keymap)) {
                return;
            }
            let is_modifier = ALL_MODIFIER_VKS.contains(&vk);
            process_key(state, vk, true, false, is_modifier, tracker.flags(), false);
        }
        XEvent::XinputRawKeyRelease(ev) => {
            let Some(vk) = client.keymap.vk_for_keycode(ev.detail as u16) else { return };
            tracker.update(vk, false);
            if grabber.holds_key(vk, tracker.x_mask(&client.keymap)) {
                return;
            }
            let is_modifier = ALL_MODIFIER_VKS.contains(&vk);
            process_key(state, vk, false, true, is_modifier, tracker.flags(), false);
        }
        XEvent::XinputRawButtonPress(ev) => {
            let Some(vk) = vk_for_x_button(ev.detail as u8) else { return };
            if grabber.holds_button(vk, tracker.x_mask(&client.keymap)) {
                return;
            }
            process_mouse(state, vk, true);
        }
        XEvent::XinputRawButtonRelease(ev) => {
            let Some(vk) = vk_for_x_button(ev.detail as u8) else { return };
            if grabber.holds_button(vk, tracker.x_mask(&client.keymap)) {
                return;
            }
            process_mouse(state, vk, false);
        }
        // 抓取命中的设备事件（同步抓取的 Esc / Ctrl+C；异步抓取的专属热键）
        XEvent::XinputKeyPress(ev) => {
            let Some(vk) = client.keymap.vk_for_keycode(ev.detail as u16) else {
                client.allow_key_event(true);
                return;
            };
            let flags = x11::effective_mods(ev.mods.effective, &client.keymap);
            let is_modifier = ALL_MODIFIER_VKS.contains(&vk);
            let consumed = process_key(state, vk, true, false, is_modifier, flags, true);
            client.allow_key_event(!consumed);
        }
        XEvent::XinputKeyRelease(ev) => {
            let Some(vk) = client.keymap.vk_for_keycode(ev.detail as u16) else {
                client.allow_key_event(true);
                return;
            };
            let flags = x11::effective_mods(ev.mods.effective, &client.keymap);
            let is_modifier = ALL_MODIFIER_VKS.contains(&vk);
            let consumed = process_key(state, vk, false, true, is_modifier, flags, true);
            client.allow_key_event(!consumed);
        }
        XEvent::XinputButtonPress(ev) => {
            let Some(vk) = vk_for_x_button(ev.detail as u8) else {
                client.allow_button_event(true);
                return;
            };
            let captured = process_mouse(state, vk, true);
            client.allow_button_event(!captured);
        }
        XEvent::XinputButtonRelease(ev) => {
            let Some(vk) = vk_for_x_button(ev.detail as u8) else {
                client.allow_button_event(true);
                return;
            };
            let captured = process_mouse(state, vk, false);
            client.allow_button_event(!captured);
        }
        // 键位表可能变化（setxkbmap / 布局切换）：重建键位映射，重新抓取。
        XEvent::MappingNotify(_) => {
            crate::commands::system::write_log_line(
                "[x11-hook] keyboard mapping changed; next reconfigure rebuilds keymap",
            );
        }
        _ => {}
    }
}

/// X 按钮编号 → 内部 VK（与 Windows 的 VK_MBUTTON/XBUTTON1/XBUTTON2 对齐）。
fn vk_for_x_button(button: u8) -> Option<u32> {
    match button {
        2 => Some(0x04),
        8 => Some(0x05),
        9 => Some(0x06),
        _ => None,
    }
}

fn send_action(action: HookAction) {
    HOOK_ACTION_TX.with(|tx| {
        if let Some(sender) = tx.borrow().as_ref() {
            if sender.send(action).is_err() {
                TRY_SEND_FAIL_COUNT.fetch_add(1, Ordering::Relaxed);
            }
        }
    });
}

fn queue_release(state: &HookSharedState, vk: u32, reason: &'static str) {
    HOOK_ACTION_TX.with(|tx| {
        if let Some(sender) = tx.borrow().as_ref() {
            let _ = queue_ptt_release(sender, &state.ptt_active_generation, None, vk, reason);
        }
    });
}

/// PTT 成员按下：记账，凑齐整个组合时开始一次新的 PTT 代次。
fn press_member(state: &HookSharedState, member_index: usize, vk: u32) {
    let member_bit = 1_u64 << member_index;
    state.ptt_last_down_ms[member_index].store(now_ms(), Ordering::SeqCst);
    let became_complete = press_ptt_member(&state.ptt_pressed_mask, member_index, state.ptt_full_mask);
    if !became_complete || state.hands_free_active.load(Ordering::SeqCst) {
        return;
    }
    if let Some(gen) = begin_ptt_press(&state.ptt_active_generation, &state.ptt_generation) {
        HOOK_ACTION_TX.with(|tx| {
            if let Some(sender) = tx.borrow().as_ref() {
                if sender.send(HookAction::PttDown { vk, gen }).is_err() {
                    let _ = release_ptt_member(&state.ptt_pressed_mask, member_index);
                    state.ptt_consumed_down_mask.fetch_and(!member_bit, Ordering::SeqCst);
                    cancel_ptt_press_start(&state.ptt_active_generation, gen);
                    TRY_SEND_FAIL_COUNT.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
    }
}

/// 单键热键按下时是否带着额外修饰键（带了就整条放行，对应 Windows/mac 的同款闸门）。
fn modifiers_block_down(flags: u32) -> bool {
    flags & (MOD_ALT | MOD_CONTROL | MOD_SHIFT | MOD_META) != 0
}

/// 这一时刻是不是**只有** Ctrl 的 Ctrl+C（卡片「复制」快捷键）。Ctrl+Shift+C 等都不算。
fn only_control_is_down(flags: u32) -> bool {
    flags & MOD_CONTROL != 0 && flags & (MOD_SHIFT | MOD_ALT | MOD_META) == 0
}

/// 一个已归一化的键盘事件。返回 true = 吞掉（仅设备事件/抓取路径可吞）。
/// 逻辑与 Windows 的 `low_level_keyboard_proc` / macos.rs 的 process_key 逐段对应：
/// 录制捕获 → Esc → 卡片 Ctrl+C → PTT / 免提 / AI 开关。
fn process_key(
    state: &Arc<HookSharedState>,
    vk: u32,
    is_kdown: bool,
    is_kup: bool,
    is_modifier: bool,
    flags: u32,
    can_consume: bool,
) -> bool {
    // ── 设置页录制快捷键：先结束仍活动的 PTT，然后一律放行给 webview 去绑定 ──
    if SHORTCUT_CAPTURE.load(Ordering::SeqCst) {
        if is_kdown {
            clear_ptt_members(state);
            if let Some(&ptt_vk) = state.ptt_vk_codes.first() {
                queue_release(state, ptt_vk, "shortcut_capture");
            }
            state.hf_key_down.store(false, Ordering::SeqCst);
        }
        return false;
    }

    // ── 悬浮窗不聚焦：录音中/处理中/结果卡的 Esc 在这里全局捕获 ──
    const VK_ESCAPE: u32 = 0x1B;
    if vk == VK_ESCAPE {
        if is_kdown {
            if ESCAPE_KEY_DOWN.load(Ordering::SeqCst) {
                return can_consume;
            }
            let (mode, token) = active_escape_action();
            if mode != ESCAPE_MODE_OFF {
                if !ESCAPE_KEY_DOWN.swap(true, Ordering::SeqCst) {
                    send_action(HookAction::Escape { mode, token });
                }
                return can_consume;
            }
        }
        if is_kup && ESCAPE_KEY_DOWN.swap(false, Ordering::SeqCst) {
            return can_consume;
        }
    }

    // ── 结果卡的 Ctrl+C（Windows 是 Ctrl+C，mac 是 ⌘C）：只在卡片可见、且前台
    //    还是弹卡时那个程序时接管 ──
    const VK_C: u32 = 0x43;
    if vk == VK_C {
        if is_kdown {
            if CARD_HOTKEY_C_DOWN.load(Ordering::SeqCst) {
                return can_consume;
            }
            let (mask, token) = active_card_hotkeys();
            if mask & CARD_HOTKEY_COPY != 0 && only_control_is_down(flags) && card_hotkey_foreground_matches() {
                CARD_HOTKEY_C_DOWN.store(true, Ordering::SeqCst);
                send_action(HookAction::CardHotkey { action: CARD_HOTKEY_COPY, token });
                return can_consume;
            }
        }
        if is_kup && CARD_HOTKEY_C_DOWN.swap(false, Ordering::SeqCst) {
            return can_consume;
        }
    }

    let mut consumed = false;
    HOOK_STATE.with(|s| {
        let borrowed = s.borrow();
        let Some(state) = borrowed.as_ref() else { return };

        let ptt_member = ptt_member_index(&state.ptt_vk_codes, vk);
        let is_ptt_key = ptt_member.is_some();
        let is_hf_key = !state.hf_vk_codes.is_empty() && state.hf_vk_codes.contains(&vk) && !is_ptt_key;
        let is_ai_toggle_key = !state.ai_toggle_vk_codes.is_empty()
            && state.ai_toggle_vk_codes.contains(&vk)
            && !is_ptt_key
            && !is_hf_key;

        // 单键热键必须裸按才算命中（只看 keydown；keyup 一律照常处理，否则会停不下来）
        let bare_press_violated_gate =
            single_key_requires_bare_press(vk) && modifiers_block_down(flags);

        let should_log_hotkey_down = is_kdown
            && ((ptt_member.is_some_and(|index| state.ptt_pressed_mask.load(Ordering::SeqCst) & (1_u64 << index) == 0)
                && !state.hands_free_active.load(Ordering::SeqCst))
                || (is_hf_key && !state.hf_key_down.load(Ordering::SeqCst)));
        if should_log_hotkey_down {
            send_action(HookAction::Diag {
                vk,
                msg_name: if bare_press_violated_gate { "hotkey-down-with-modifier" } else { "hotkey-down" },
                flags,
                scan_code: 0,
            });
        }

        if let Some(member_index) = ptt_member {
            if is_kdown {
                unsafe { reconcile_stale_ptt_members_before_down(state, member_index) };
            }
            let member_bit = 1_u64 << member_index;
            let is_combo = state.ptt_vk_codes.len() > 1;
            let is_pure_modifier_combo = is_combo && state.ptt_modifier_mask == state.ptt_full_mask;
            let is_main_key = state.ptt_modifier_mask & member_bit == 0;
            let bare_press_violated = !is_combo && bare_press_violated_gate;

            if !is_combo {
                if is_kdown && !bare_press_violated {
                    consumed = true;
                }
            } else if !is_pure_modifier_combo && is_main_key {
                if is_kdown {
                    let consume_this_press = should_consume_combo_main_down(
                        state.ptt_pressed_mask.load(Ordering::SeqCst),
                        state.ptt_consumed_down_mask.load(Ordering::SeqCst),
                        member_bit,
                        state.ptt_modifier_mask,
                    );
                    if consume_this_press {
                        state.ptt_consumed_down_mask.fetch_or(member_bit, Ordering::SeqCst);
                        consumed = true;
                    }
                }
                if is_kup && state.ptt_consumed_down_mask.fetch_and(!member_bit, Ordering::SeqCst) & member_bit != 0 {
                    consumed = true;
                }
            }

            if is_kdown && !bare_press_violated {
                press_member(state, member_index, vk);
            }
            if is_kup && release_ptt_member(&state.ptt_pressed_mask, member_index) {
                queue_release(state, vk, "member_keyup");
            }
        }

        // 免提：首个按下立即触发，repeat 忽略，抬起重新布防
        if is_hf_key {
            if is_kdown && !bare_press_violated_gate {
                consumed = true;
                if begin_hf_press(&state.hf_key_down) {
                    send_action(HookAction::HfToggle { vk });
                }
            }
            if is_kup && end_hf_press(&state.hf_key_down) {
                consumed = true;
            }
        }

        if is_ai_toggle_key {
            if is_kdown && !bare_press_violated_gate {
                consumed = true;
                if begin_hf_press(&state.ai_toggle_key_down) {
                    send_action(HookAction::AiToggle { vk });
                }
            }
            if is_kup && end_hf_press(&state.ai_toggle_key_down) {
                consumed = true;
            }
        }
    });

    consumed && can_consume && !is_modifier
}

/// 鼠标中键 / 侧键。逻辑与 Windows 的 `low_level_mouse_proc` / mac 的 handle_mouse_event 对应。
/// 返回 true = 已捕获（吞掉）。
fn process_mouse(_state: &Arc<HookSharedState>, vk: u32, is_down: bool) -> bool {
    // 录制捕获：吞掉并回报，避免 webview 把侧键当「后退」导航
    if SHORTCUT_CAPTURE.load(Ordering::SeqCst) {
        if is_down {
            SHORTCUT_CAPTURE.store(false, Ordering::SeqCst);
            CONSUME_XUP_VK.store(vk, Ordering::SeqCst);
            send_action(HookAction::MouseCaptured { vk });
        }
        return true;
    }
    if !is_down && CONSUME_XUP_VK.load(Ordering::SeqCst) == vk {
        CONSUME_XUP_VK.store(0, Ordering::SeqCst);
        return true;
    }

    let mut consumed = false;
    HOOK_STATE.with(|s| {
        let borrowed = s.borrow();
        let Some(state) = borrowed.as_ref() else { return };
        let ptt_member = ptt_member_index(&state.ptt_vk_codes, vk);
        let is_ptt_key = ptt_member.is_some();
        let is_hf_key = !state.hf_vk_codes.is_empty() && state.hf_vk_codes.contains(&vk) && !is_ptt_key;
        let is_ai_toggle_key = !state.ai_toggle_vk_codes.is_empty()
            && state.ai_toggle_vk_codes.contains(&vk)
            && !is_ptt_key
            && !is_hf_key;

        if let Some(member_index) = ptt_member {
            consumed = true;
            if is_down {
                press_member(state, member_index, vk);
            }
            if !is_down && release_ptt_member(&state.ptt_pressed_mask, member_index) {
                queue_release(state, vk, "keyup");
            }
        }
        if is_hf_key {
            if is_down {
                consumed = true;
                if begin_hf_press(&state.hf_key_down) {
                    send_action(HookAction::HfToggle { vk });
                }
            }
            if !is_down && end_hf_press(&state.hf_key_down) {
                consumed = true;
            }
        }
        if is_ai_toggle_key {
            if is_down {
                consumed = true;
                if begin_hf_press(&state.ai_toggle_key_down) {
                    send_action(HookAction::AiToggle { vk });
                }
            }
            if !is_down && end_hf_press(&state.ai_toggle_key_down) {
                consumed = true;
            }
        }
    });
    consumed
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11::{MOD_ALT, MOD_CONTROL, MOD_META, MOD_SHIFT};

    #[test]
    fn x_button_mapping_matches_windows_vk_semantics() {
        assert_eq!(vk_for_x_button(2), Some(0x04)); // 中键
        assert_eq!(vk_for_x_button(8), Some(0x05)); // 侧键后退
        assert_eq!(vk_for_x_button(9), Some(0x06)); // 侧键前进
        assert_eq!(vk_for_x_button(1), None); // 左键永远不做热键
        assert_eq!(vk_for_x_button(3), None); // 右键同
        assert_eq!(vk_for_x_button(4), None); // 滚轮
    }

    #[test]
    fn modifiers_block_down_only_when_any_modifier_held() {
        assert!(!modifiers_block_down(0));
        for bit in [MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_META] {
            assert!(modifiers_block_down(bit));
        }
        assert!(modifiers_block_down(MOD_ALT | MOD_SHIFT));
    }

    #[test]
    fn only_control_is_down_excludes_other_modifiers() {
        assert!(only_control_is_down(MOD_CONTROL));
        assert!(!only_control_is_down(0));
        assert!(!only_control_is_down(MOD_SHIFT));
        assert!(!only_control_is_down(MOD_CONTROL | MOD_SHIFT));
        assert!(!only_control_is_down(MOD_CONTROL | MOD_META));
    }

    #[test]
    fn modifier_tracker_updates_from_raw_events() {
        let mut tracker = ModifierTracker::default();
        assert_eq!(tracker.flags(), 0);
        tracker.update(0xA3, true); // ControlRight
        assert_eq!(tracker.flags(), MOD_CONTROL);
        tracker.update(0xA5, true); // AltRight
        assert_eq!(tracker.flags(), MOD_CONTROL | MOD_ALT);
        tracker.update(0xA3, false);
        assert_eq!(tracker.flags(), MOD_ALT);
        tracker.update(0xA5, false);
        assert_eq!(tracker.flags(), 0);
        // 非修饰键不影响状态
        tracker.update(0x43, true);
        assert_eq!(tracker.flags(), 0);
    }
}
