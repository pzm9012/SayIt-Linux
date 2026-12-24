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
//! - 抓取是**静态**的：PTT / 免提 / AI 开关 / 语音动作的单键用异步抓取（命中即吞）；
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
use std::collections::HashSet;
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

/// 钩子线程是否存活：事件源就绪期间为 true，线程退出（含异常）自动复位。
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

/// 可分片中断的睡眠：stop() 之后要 join 本线程，不能傻等满 2s/5s。
fn sleep_unless_stopped(stop: &AtomicBool, total: Duration) {
    const STEP: Duration = Duration::from_millis(100);
    let mut slept = Duration::ZERO;
    while slept < total && !stop.load(Ordering::Relaxed) {
        let chunk = STEP.min(total - slept);
        thread::sleep(chunk);
        slept += chunk;
    }
}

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

    // ⚠️ 不能在这里就置 true：纯 Wayland 且没装 evdev 时事件源根本起不来，
    // 诊断页却会显示「钩子已激活」。放到各分支确认就绪之后再置位。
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
        HOOK_ACTIVE.store(true, Ordering::SeqCst);
        crate::commands::system::write_log_line(
            "[evdev] active — physical keyboard events drive the state machine (x11 grabs skipped)",
        );
        // 设备线程：(路径, 句柄)。Wayland 会话不会因为插拔键盘而重启钩子，
        // 所以要定期重扫 /dev/input（以前只在启动时枚举一次，热插拔后新键盘无效）。
        let mut device_threads: Vec<(PathBuf, thread::JoinHandle<()>)> = Vec::new();
        loop {
            for (path, name, is_keyboard) in crate::platform::linux::evdev::input_devices() {
                if device_threads.iter().any(|(tracked, handle)| *tracked == path && !handle.is_finished()) {
                    continue;
                }
                // 鼠标设备只贡献中键/侧键事件，不能单独充当「键盘事件源」。
                crate::commands::system::write_log_line(&format!(
                    "[evdev] listening {path:?} ({name}, {})",
                    if is_keyboard { "keyboard" } else { "mouse" }
                ));
                let thread_state = state.clone();
                let thread_action_tx = action_tx.clone();
                let thread_stop = stop.clone();
                let thread_path = path.clone();
                let handle = thread::spawn(move || {
                    evdev_device_loop(thread_path, name, thread_state, thread_action_tx, thread_stop);
                });
                device_threads.push((path, handle));
            }
            if stop.load(Ordering::SeqCst) {
                break;
            }
            sleep_unless_stopped(&stop, Duration::from_secs(2));
            // 拔掉的设备节点线程会自行退出；清掉句柄，同路径重新插回时能再起一个。
            device_threads.retain(|(_, handle)| !handle.is_finished());
        }
        for (_, handle) in device_threads {
            // 设备线程用 poll(2) 100ms 超时轮询，最迟这么久就会自己退出；
            // 不 join 的话每次 reconfigure() 都留下一个线程和它的 /dev/input fd。
            if handle.join().is_err() {
                crate::commands::system::write_log_line("[evdev] device thread panicked");
            }
        }
        // 停掉后必须复位激活标记与按键表，否则下一代会把旧状态当成真实键态。
        crate::platform::linux::evdev::mark_inactive();
    } else {
        // X 断线（会话注销、X server 重启）之后不能一直 poll 一条死连接：
        // 断开就作废共享连接、退避重连，并重建键位表与抓取。
        let mut reconnecting = false;
        let mut failures: u32 = 0;
        loop {
            let mut client = match X11Client::connect() {
                Ok(client) => {
                    failures = 0;
                    if reconnecting {
                        // 连上之后不再复位：留下这段状态，下次断开时的日志才是「重连」
                        // 而不是误导性的「X11 unavailable」。
                        crate::commands::system::write_log_line("[x11-hook] reconnected");
                    }
                    client
                }
                Err(error) => {
                    // 纯 Wayland（无 XWayland）会一直失败：首条日志说清楚原因，
                    // 之后安静退避（5s），不刷屏。
                    if !reconnecting {
                        crate::commands::system::write_log_line(&format!(
                            "[x11-hook] X11 unavailable ({error}); retrying (portal covers combo shortcuts; add user to input group for evdev)"
                        ));
                        reconnecting = true;
                    }
                    failures = failures.saturating_add(1);
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    sleep_unless_stopped(&stop, Duration::from_millis(if failures == 1 { 500 } else { 5_000 }));
                    continue;
                }
            };

            let mut ready = true;
            if let Err(error) = client.select_input_events() {
                crate::commands::system::write_log_line(&format!(
                    "[x11-hook] select_input_events failed: {error}"
                ));
                ready = false;
            }
            if ready {
                HOOK_ACTIVE.store(true, Ordering::SeqCst);
            }
            let mut grabber = HookGrabber::new();
            // Wayland 会话不设 passive grab：KWin/XWayland 会把 X11 grab 当作
            // 「输入被 X 独占」，在 grab 生效期间抑制 Wayland 客户端的键盘焦点——
            // 实测表现为录音期间目标应用（Firefox）丢失输入上下文，fcitx5 的
            // CommitText/候选栏全部拿不到 IC。而 Wayland 应用本来就吞不了键，
            // 抓取除了造成这个副作用没有收益；raw 事件监听足以触发快捷键。
            let grab_plan = if SessionKind::detect() == SessionKind::Wayland || !ready {
                // 收不到事件就不能设抓取：passive grab 一旦命中，按键会被扣下等
                // allow_events，而我们永远收不到那条事件——键盘会直接僵住。
                GrabPlan::none()
            } else {
                GrabPlan::normal(&state, &client.keymap)
            };
            grabber.apply(&client, grab_plan);
            crate::commands::system::write_log_line(&format!(
                "[x11-hook] grabs installed (ptt={:?} hf={:?} ai={:?})",
                state.ptt_vk_codes, state.hf_vk_codes, state.ai_toggle_vk_codes,
            ));

            let mut tracker = ModifierTracker::default();
            // 已由设备事件接管的 keycode（按下时记入，抬起时移除）。抓取变动时清空：
            // 中途换掉抓取计划不可能再收到那些键的抬起，留着会让 raw 抬起被永久忽略。
            let mut grabbed_down: HashSet<u16> = HashSet::new();
            let mut last_capture = SHORTCUT_CAPTURE.load(Ordering::SeqCst);
            let mut lost = false;
            while !stop.load(Ordering::SeqCst) {
                // 录制捕获模式翻转：松开键盘抓取，改为捕获鼠标侧键。
                let capture = SHORTCUT_CAPTURE.load(Ordering::SeqCst);
                if capture != last_capture {
                    last_capture = capture;
                    // 同上：Wayland 下不做任何抓取（含录制快捷键时的捕获模式）。
                    let plan = if SessionKind::detect() == SessionKind::Wayland || !ready {
                        GrabPlan::none()
                    } else if capture {
                        GrabPlan::capture_mode()
                    } else {
                        GrabPlan::normal(&state, &client.keymap)
                    };
                    grabber.apply(&client, plan);
                    grabbed_down.clear();
                }

                match client.poll_event() {
                    Ok(Some(event)) => {
                        handle_event(
                            &mut client,
                            &state,
                            event,
                            &mut tracker,
                            &mut grabber,
                            &mut grabbed_down,
                            ready,
                        );
                        // MappingNotify 重建了键位表，抓取也已重放；继续下一个事件。
                        continue; // 有事件就连续清空，不留轮询延迟
                    }
                    Ok(None) => thread::sleep(Duration::from_millis(POLL_INTERVAL_MS)),
                    Err(error) => {
                        // 连接异常：X 断开（会话注销）时发生。跳出循环去重连。
                        log::warn!("X11 poll_for_event failed: {error:?}");
                        crate::commands::system::write_log_line("[x11-hook] connection lost; reconnecting");
                        lost = true;
                        break;
                    }
                }
            }

            grabber.apply(&client, GrabPlan::none());
            HOOK_ACTIVE.store(false, Ordering::SeqCst);
            if stop.load(Ordering::SeqCst) || !lost {
                break;
            }
            // 死连接上的任何查询都会失败：共享连接也必须作废，否则上下文/前台
            // 窗口查询会一直拿旧连接申请。
            x11::reset_shared_client();
            // 标记「这是重连」：否则下一次连不上时会打出误导性的「X11 unavailable」。
            reconnecting = true;
            sleep_unless_stopped(&stop, Duration::from_millis(500));
        }
        log::info!("X11 keyboard hook removed");
    }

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
    fn normal(state: &HookSharedState, keymap: &x11::X11Keymap) -> Self {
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
                .filter_map(|(_, &member_vk)| keymap.modifier_mask_for_vk(member_vk))
                .fold(0_u32, |acc, mask| acc | mask);
            keys.push((vk, combo_mask, false));
        }

        // 免提 / AI 开关 / 语音翻译 / 随便问：单键（组合由 global_shortcut 处理），鼠标键走按钮抓取。
        // 修饰键（默认免提键就是 AltRight）**不能**施加 passive grab：异步抓取在按住的
        // 整个期间独占主键盘，右 Alt/AltGr 组合因此被吞死；而 allow_key_event 的
        // REPLAY 对非冻结的异步抓无效，救不回来。修饰键只走 raw 事件。
        for &vk in state
            .hf_vk_codes
            .iter()
            .chain(state.ai_toggle_vk_codes.iter())
            .chain(state.voice_keys.iter().flat_map(|key| key.vk_codes.iter()))
        {
            push_single_key_grab(vk, &mut keys, &mut buttons);
        }

        // Esc / 卡片 Ctrl+C：同步抓取，事件到达后再决定吞或回放。
        keys.push((0x1B, 0, sync_esc)); // Esc
        keys.push((0x43, ctrl_x_mask(keymap), sync_esc)); // C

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

/// 向抓取计划追加单键/鼠标键异步抓取，自动跳过修饰键、Esc 及已存在的同键条目。
fn push_single_key_grab(
    vk: u32,
    keys: &mut Vec<(u32, u32, bool)>,
    buttons: &mut Vec<(u32, bool)>,
) {
    if x11::button_for_mouse_vk(vk).is_some() {
        if !buttons.iter().any(|&(v, _)| v == vk) {
            buttons.push((vk, false));
        }
    } else if !ALL_MODIFIER_VKS.contains(&vk) && vk != 0x1B {
        if !keys.iter().any(|&(v, m, _)| v == vk && m == 0) {
            keys.push((vk, 0, false));
        }
    }
}

/// 左 Ctrl 的 X 修饰位（卡片 Ctrl+C）。
fn ctrl_x_mask(keymap: &x11::X11Keymap) -> u32 {
    keymap.modifier_mask_for_vk(0xA2).unwrap_or(1 << 2) // ControlMask 兜底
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
    fn new() -> Self {
        Self {
            current: GrabPlan::none(),
            grabbed_keys: Vec::new(),
            grabbed_buttons: Vec::new(),
        }
    }

    /// 这个 VK 此刻是否已被抓取（raw 事件应让位给设备事件）。
    /// 必须连修饰位一起比：Ctrl+Esc 这类带额外修饰的按键不会命中 Esc 的抓取，
    /// 只比 VK 会让它们彻底消失。锁定位（Caps/NumLock）按键位表实测的位忽略。
    fn holds_key(&self, vk: u32, pressed_mask: u32, keymap: &x11::X11Keymap) -> bool {
        self.grabbed_keys.iter().any(|(v, mask)| {
            *v == vk && x11::grab_mask_matches(*mask, pressed_mask, keymap.lock_bits())
        })
    }

    fn holds_button(&self, vk: u32, pressed_mask: u32, keymap: &x11::X11Keymap) -> bool {
        self.grabbed_buttons
            .iter()
            .any(|v| *v == vk && x11::grab_mask_matches(0, pressed_mask, keymap.lock_bits()))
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

/// EV_KEY 的 0/1 才是物理松开/按下。2 是内核自动重复，即使重复延迟超过
/// HF_REPEAT_MAX_GAP_MS 也不能进入「漏 up 自愈」，否则一次长按会触发两次开关。
fn evdev_key_transition(value: i32) -> Option<bool> {
    match value {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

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

    use std::os::fd::AsRawFd;
    let mut poll_fd = libc::pollfd {
        fd: device.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // 本设备按下的键：拔出（ENODEV）时这些位不会再有抬起事件，必须自己清掉，
    // 否则「修饰键按住」的假状态会一直留在全局键态里，影响后续组合判定。
    let mut down_here: HashSet<u16> = HashSet::new();

    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        // 阻塞读会把线程留在内核里：stop() 之后要等下一次按键才看得到停止标志，
        // 每次 reconfigure() 都泄漏一个线程 + 一个设备 fd。poll(2) 带 100ms 超时，
        // 停止信号最多滞后一轮。
        let ready = unsafe { libc::poll(&mut poll_fd, 1, 100) };
        if ready == 0 {
            continue;
        }
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            crate::commands::system::write_log_line(&format!(
                "[evdev] {name} poll failed: {error} (device removed?)"
            ));
            break;
        }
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
            // 自动重复仍算事件源活跃，但不是一次新的物理按下。
            LAST_CALLBACK_MS.store(now_ms(), Ordering::Relaxed);
            let Some(is_kdown) = evdev_key_transition(event.value()) else {
                continue;
            };
            let code = event.code();
            let is_kup = !is_kdown;
            if is_kdown {
                down_here.insert(code);
            } else {
                down_here.remove(&code);
            }
            crate::platform::linux::evdev::apply_key_event(code, is_kdown);

            let Some(vk) = crate::platform::linux::keymap::vk_for_evdev(code) else {
                continue;
            };
            // 修饰位从**全局**键态算，不用本线程的 tracker：修饰键可能按在另一台
            // 设备上（笔记本键盘 + 外接键盘 / 鼠标侧键），单设备 tracker 会漏。
            let flags = evdev_modifier_flags();
            if x11::button_for_mouse_vk(vk).is_some() {
                process_mouse(&state, vk, is_kdown);
            } else {
                let is_modifier = ALL_MODIFIER_VKS.contains(&vk);
                process_key(&state, vk, is_kdown, is_kup, is_modifier, flags, false);
            }
        }
    }

    // 设备消失（读失败/拔出）：把本设备留下的按下位全部复位。
    for code in down_here {
        crate::platform::linux::evdev::apply_key_event(code, false);
    }

    HOOK_STATE.with(|s| *s.borrow_mut() = None);
    HOOK_ACTION_TX.with(|s| *s.borrow_mut() = None);
    crate::commands::system::write_log_line(&format!("[evdev] event loop exited ({name})"));
}

/// 从 evdev 的全局键态聚合修饰位（跨设备；与 Windows 的 GetAsyncKeyState 等价）。
fn evdev_modifier_flags() -> u32 {
    let mut down = [false; ALL_MODIFIER_VKS.len()];
    for (index, &vk) in ALL_MODIFIER_VKS.iter().enumerate() {
        down[index] = crate::platform::linux::evdev::is_physically_down(vk);
    }
    x11::modifier_flags_from_states(&down)
}

// ─── 事件分发 ───

fn handle_event(
    client: &mut X11Client,
    state: &Arc<HookSharedState>,
    event: x11rb::protocol::Event,
    tracker: &mut ModifierTracker,
    grabber: &mut HookGrabber,
    grabbed_down: &mut HashSet<u16>,
    ready: bool,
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
            // 必须先取按下「之前」的修饰位再记账：抓取掩码是不含这个键自身的，
            // 若先 update，修饰键自身按下会把掩码改掉，判定永远不匹配 → 双跑。
            let pre_mask = tracker.x_mask(&client.keymap);
            tracker.update(vk, true);
            if grabber.holds_key(vk, pre_mask, &client.keymap) {
                return;
            }
            let is_modifier = ALL_MODIFIER_VKS.contains(&vk);
            process_key(state, vk, true, false, is_modifier, tracker.flags(), false);
        }
        XEvent::XinputRawKeyRelease(ev) => {
            // 这一次按下是被抓取接管的：抬起同样由设备事件负责。
            // 不能用「释放瞬间的修饰位」去查 holds_key —— 组合键先松修饰键时
            // 掩码已经不匹配，raw 会抢着消费一次，随后设备事件再跑一次并回放，
            // 前台就会收到一个没有对应按下的孤立 KeyRelease。
            if grabbed_down.contains(&(ev.detail as u16)) {
                return;
            }
            let Some(vk) = client.keymap.vk_for_keycode(ev.detail as u16) else { return };
            tracker.update(vk, false);
            if grabber.holds_key(vk, tracker.x_mask(&client.keymap), &client.keymap) {
                return;
            }
            let is_modifier = ALL_MODIFIER_VKS.contains(&vk);
            process_key(state, vk, false, true, is_modifier, tracker.flags(), false);
        }
        XEvent::XinputRawButtonPress(ev) => {
            let Some(vk) = vk_for_x_button(ev.detail as u8) else { return };
            if grabber.holds_button(vk, tracker.x_mask(&client.keymap), &client.keymap) {
                return;
            }
            process_mouse(state, vk, true);
        }
        XEvent::XinputRawButtonRelease(ev) => {
            let Some(vk) = vk_for_x_button(ev.detail as u8) else { return };
            if grabber.holds_button(vk, tracker.x_mask(&client.keymap), &client.keymap) {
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
            if consumed {
                // 只有真把事件扣下（AsyncDevice，设备仍被冻结）才会有配对的设备抬起。
                // 回放给前台时 X Server 已经结束这次抓取，抬起走 raw 通道——
                // 无条件记进来会让这个 keycode 永远留在集合里，吞掉之后的 raw 抬起。
                grabbed_down.insert(ev.detail as u16);
            }
            client.allow_key_event(!consumed);
        }
        XEvent::XinputKeyRelease(ev) => {
            grabbed_down.remove(&(ev.detail as u16));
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
        // 键位表可能变化（setxkbmap / 布局切换）：重建键位映射并按新表重抓。
        //
        // 顺序很关键：apply 的 diff 是按 (vk, mask) 比对的，而解抓要靠**旧**键位表
        // 把 keycode 反查出来。先换 keymap 再 apply 的话，旧 keycode 既不会解抓、
        // 也永远留在了 X Server 上（之后按新布局的同名键会双触发）。
        XEvent::MappingNotify(_) => {
            grabber.apply(client, GrabPlan::none());
            grabbed_down.clear();
            *tracker = ModifierTracker::default();
            if !client.reload_keymap() {
                return;
            }
            // 事件订阅失败时不能再装抓取（会扣住按键却收不到事件）；Wayland 下本来就不抓。
            if !ready || SessionKind::detect() == SessionKind::Wayland {
                return;
            }
            let plan = if SHORTCUT_CAPTURE.load(Ordering::SeqCst) {
                GrabPlan::capture_mode()
            } else {
                GrabPlan::normal(state, &client.keymap)
            };
            grabber.apply(client, plan);
            crate::commands::system::write_log_line(
                "[x11-hook] keyboard mapping changed; keymap reloaded and grabs reapplied",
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
            for key in &state.voice_keys {
                key.key_down.store(false, Ordering::SeqCst);
            }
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
            let (mask, token) = active_card_hotkeys();
            if mask & CARD_HOTKEY_COPY != 0 && only_control_is_down(flags) && card_hotkey_foreground_matches() {
                // 一次 swap 同时完成「是否已按下」的判定与置位：load+store 之间
                // 若另一条事件路径也进来，会各发一次卡片快捷键。
                if !CARD_HOTKEY_C_DOWN.swap(true, Ordering::SeqCst) {
                    send_action(HookAction::CardHotkey { action: CARD_HOTKEY_COPY, token });
                }
                return can_consume;
            }
        }
        if is_kup && CARD_HOTKEY_C_DOWN.swap(false, Ordering::SeqCst) {
            return can_consume;
        }
    }

    let mut consumed = false;
    {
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

        let voice_key = if !is_ptt_key && !is_hf_key && !is_ai_toggle_key {
            voice_key_for(state, vk)
        } else {
            None
        };
        let should_log_hotkey_down = is_kdown
            && ((ptt_member.is_some_and(|index| state.ptt_pressed_mask.load(Ordering::SeqCst) & (1_u64 << index) == 0)
                && !state.hands_free_active.load(Ordering::SeqCst))
                || (is_hf_key && !state.hf_key_down.load(Ordering::SeqCst))
                || voice_key.is_some_and(|key| !key.key_down.load(Ordering::SeqCst)));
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

        // 免提：首个按下立即触发，repeat 忽略，抬起重新布防并上报按了多久
        if is_hf_key {
            if is_kdown && !bare_press_violated_gate {
                consumed = true;
                let press = begin_hf_press_checked(
                    &state.hf_key_down,
                    &state.hf_last_down_ms,
                    now_ms(),
                );
                if press != HfPress::Repeat {
                    if press == HfPress::AfterMissedUp {
                        send_action(HookAction::Diag {
                            vk,
                            msg_name: "hotkey-down-after-missed-up",
                            flags,
                            scan_code: 0,
                        });
                    }
                    state.hf_press_started_ms.store(now_ms(), Ordering::SeqCst);
                    send_action(HookAction::HfToggle { vk });
                }
            }
            if is_kup && end_hf_press(&state.hf_key_down) {
                consumed = true;
                // 松开时报按了多久，前端据此判断是不是「按住说话」（issue #110）
                send_action(hf_release_action(state, vk));
            }
        }

        if is_ai_toggle_key {
            if is_kdown && !bare_press_violated_gate {
                consumed = true;
                let press = begin_hf_press_checked(
                    &state.ai_toggle_key_down,
                    &state.ai_toggle_last_down_ms,
                    now_ms(),
                );
                if press != HfPress::Repeat {
                    if press == HfPress::AfterMissedUp {
                        send_action(HookAction::Diag {
                            vk,
                            msg_name: "hotkey-down-after-missed-up",
                            flags,
                            scan_code: 0,
                        });
                    }
                    send_action(HookAction::AiToggle { vk });
                }
            }
            if is_kup && end_hf_press(&state.ai_toggle_key_down) {
                consumed = true;
            }
        }

        // 语音翻译 / 随便问的单键：规则照抄免提键（裸按才算、松开报按了多久、漏 up 自愈），
        // 事件换成 toggle-translate / toggle-ask 与 voice-action-up。
        if let Some(key) = voice_key {
            let mut action = None;
            if is_kdown && !bare_press_violated_gate {
                consumed = true;
                action = voice_key_press(key, vk, true);
            }
            if is_kup {
                action = voice_key_release(key, vk);
                if action.is_some() {
                    consumed = true;
                }
            }
            if let Some(action) = action {
                send_action(action);
            }
        }
    }

    consumed && can_consume && !is_modifier
}

/// 鼠标中键 / 侧键。逻辑与 Windows 的 `low_level_mouse_proc` / mac 的 handle_mouse_event 对应。
/// 返回 true = 已捕获（吞掉）。
fn process_mouse(state: &Arc<HookSharedState>, vk: u32, is_down: bool) -> bool {
    // 录制捕获：吞掉并回报，避免 webview 把侧键当「后退」导航
    if SHORTCUT_CAPTURE.load(Ordering::SeqCst) {
        if !is_down {
            // 抬起一律吞掉，但不能在这里退出捕获模式（否则松开鼠标就退出了）。
            return true;
        }
        // 单飞：一次 swap 同时完成「是否还在捕获」的判定与退出，避免两条事件
        // 路径同时判定成功、各报一次 MouseCaptured。
        if SHORTCUT_CAPTURE.swap(false, Ordering::SeqCst) {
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
    {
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
                let press = begin_hf_press_checked(
                    &state.hf_key_down,
                    &state.hf_last_down_ms,
                    now_ms(),
                );
                if press != HfPress::Repeat {
                    state.hf_press_started_ms.store(now_ms(), Ordering::SeqCst);
                    send_action(HookAction::HfToggle { vk });
                }
            }
            if !is_down && end_hf_press(&state.hf_key_down) {
                consumed = true;
                send_action(hf_release_action(state, vk));
            }
        }
        if is_ai_toggle_key {
            if is_down {
                consumed = true;
                let press = begin_hf_press_checked(
                    &state.ai_toggle_key_down,
                    &state.ai_toggle_last_down_ms,
                    now_ms(),
                );
                if press != HfPress::Repeat {
                    send_action(HookAction::AiToggle { vk });
                }
            }
            if !is_down && end_hf_press(&state.ai_toggle_key_down) {
                consumed = true;
            }
        }
        if !is_ptt_key && !is_hf_key && !is_ai_toggle_key {
            if let Some(key) = voice_key_for(state, vk) {
                if is_down {
                    consumed = true;
                    if let Some(action) = voice_key_press(key, vk, true) {
                        send_action(action);
                    }
                }
                if !is_down {
                    if let Some(action) = voice_key_release(key, vk) {
                        consumed = true;
                        send_action(action);
                    }
                }
            }
        }
    }
    consumed
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11::{MOD_ALT, MOD_CONTROL, MOD_META, MOD_SHIFT};

    #[test]
    fn evdev_repeat_never_reaches_hotkey_state_machine() {
        // 不论两次事件之间隔了多久，自动重复都不会重置长按计时或再次触发。
        let down = AtomicBool::new(false);
        let last_down = AtomicI64::new(0);
        let mut presses = Vec::new();
        for (value, at_ms) in [(1, 1000), (2, 3000), (2, 3100), (0, 3200), (1, 3300), (0, 3400)] {
            match evdev_key_transition(value) {
                Some(true) => presses.push(begin_hf_press_checked(&down, &last_down, at_ms)),
                Some(false) => assert!(end_hf_press(&down)),
                None => {}
            }
        }
        assert_eq!(presses, vec![HfPress::Fresh, HfPress::Fresh]);
        assert!(!down.load(Ordering::SeqCst));
        assert_eq!(evdev_key_transition(2), None);
    }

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

    #[test]
    fn single_key_grab_deduplicates_and_skips_modifiers_and_esc() {
        let mut keys = vec![(0x77, 0, false)]; // F8 已被前面的热键占用
        let mut buttons = vec![(0x05, false)]; // 侧键后退已被占用

        // 重复的普通键、重复的鼠标键、修饰键（右 Alt）、Esc 都应跳过
        for vk in [0x77, 0x05, 0xA5, 0x1B] {
            push_single_key_grab(vk, &mut keys, &mut buttons);
        }
        assert_eq!(keys, vec![(0x77, 0, false)]);
        assert_eq!(buttons, vec![(0x05, false)]);

        // 新的语音动作单键（F9）与新鼠标键（侧键前进）正常加入且不重复
        push_single_key_grab(0x78, &mut keys, &mut buttons);
        push_single_key_grab(0x78, &mut keys, &mut buttons);
        push_single_key_grab(0x06, &mut keys, &mut buttons);
        push_single_key_grab(0x06, &mut keys, &mut buttons);
        assert_eq!(keys, vec![(0x77, 0, false), (0x78, 0, false)]);
        assert_eq!(buttons, vec![(0x05, false), (0x06, false)]);
    }
}
