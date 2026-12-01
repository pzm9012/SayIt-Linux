//! X11 会话集成：XInput2 键盘事件源、XTEST 合成按键、EWMH 前台窗口、XRandR 显示器坐标。
//!
//! 每个使用方（keyboard 钩子线程 / inject / context）各开一条 X 连接，互不争锁。
//! 键盘钩子的"吞键"用 XI2 passive grab（XGrabKey 等价物）：同步模式下事件先冻结，
//! 钩子决定吞掉（AllowEvents AsyncDevice）还是回放给前台应用（ReplayDevice）——
//! 这是 X11 下实现 Windows LL-hook 式"先看到再决定是否吞"的唯一机制。

#![allow(dead_code)] // 部分接口为 Phase 2/3（fcitx5 上下文补充、Wayland 降级）预留

use std::collections::HashMap;
use std::sync::Mutex;
use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as RandrExt;
use x11rb::protocol::xinput::{self, ConnectionExt as XinputExt, GrabMode22, GrabOwner, GrabType, XIEventMask};
use x11rb::protocol::xproto::{self, ConnectionExt as XprotoExt, GrabMode as XprotoGrabMode, ModMask};
use x11rb::protocol::xtest::ConnectionExt as XtestExt;
use x11rb::rust_connection::RustConnection;

use super::keymap;

/// XInput2 的 XIAllMasterDevices（协议固定值：XIAllDevices = 0、XIAllMasterDevices = 1）。
///
/// ⚠️ 主设备（Virtual Core Pointer / Keyboard）的 ID **不是**协议常量，Xorg 常见 2/3，
/// 但必须连上后按 DeviceUse 查真值——之前把这三个值硬编码成 3/2/1，
/// 结果 select_events 只订阅到主键盘、passive grab 全打到主指针上（BadDevice）。
const XI_ALL_MASTER: u16 = 1;

/// XIQueryDevice 失败时的兜底主设备 ID（Xorg 默认：VCK = 3，VCP = 2）。
const DEFAULT_MASTER_KEYBOARD: u16 = 3;
const DEFAULT_MASTER_POINTER: u16 = 2;

/// 抓键时要订阅的设备事件（按下 + 抬起）。
fn grab_key_event_mask() -> u32 {
    u32::from(XIEventMask::KEY_PRESS) | u32::from(XIEventMask::KEY_RELEASE)
}
/// 抓按钮时要订阅的设备事件。
fn grab_button_event_mask() -> u32 {
    u32::from(XIEventMask::BUTTON_PRESS) | u32::from(XIEventMask::BUTTON_RELEASE)
}
/// 原始事件（未抓键的全量观察，供纯修饰键组合与诊断用）+ 抓键的设备事件。
fn select_event_mask() -> u32 {
    u32::from(XIEventMask::RAW_KEY_PRESS)
        | u32::from(XIEventMask::RAW_KEY_RELEASE)
        | u32::from(XIEventMask::RAW_BUTTON_PRESS)
        | u32::from(XIEventMask::RAW_BUTTON_RELEASE)
        | grab_key_event_mask()
        | grab_button_event_mask()
}

/// X11 键位表：keycode ↔ VK，与各修饰键家族对应的 X 修饰位掩码。
pub struct X11Keymap {
    /// X keycode → VK（index = keycode - min_keycode）
    vk_by_keycode: Vec<Option<u32>>,
    /// VK → 最小的那个 X keycode（物理状态查询用；一个 VK 可能对应多个键位）
    keycode_by_vk: HashMap<u32, u8>,
    min_keycode: u8,
    /// 修饰键家族的 X 修饰位（Control/Alt/Super/Shift 各自的 modmap 位）
    pub control_mask: u32,
    pub alt_mask: u32,
    pub super_mask: u32,
    pub shift_mask: u32,
    /// CapsLock / NumLock 所在修饰家族的位。
    ///
    /// 它们落在哪个家族由服务器的 xkb 映射决定：常见 Lock(1<<1) / Mod2(1<<4)，
    /// 但个别布局/变体把 NumLock 绑到 Mod1 或 Mod5。抓取变体与「raw 让位给设备
    /// 事件」的判定都必须用实测位——硬编码 Mod2 的配置下，开 NumLock 时服务器
    /// 的修饰状态带的是真实位，四个变体一个都命不中，热键整体失灵。
    /// 探测不到（无该键 / 精简服务器）时退回协议约定的 Lock/Mod2 位。
    pub caps_lock_mask: u32,
    pub num_lock_mask: u32,
}

impl X11Keymap {
    fn load(conn: &impl Connection) -> Result<Self, String> {
        let setup = conn.setup();
        let min = setup.min_keycode;
        let max = setup.max_keycode;
        if max < min {
            return Err("empty keycode range".to_string());
        }
        // 区间长度最大 256，但 GetKeyboardMapping 的 count 是 CARD8：一次最多 255 个，
        // 需要分块取。以前写 `(max - min + 1) as u8`，正好 256 时溢出成 0，整表变空。
        let count = u32::from(max) - u32::from(min) + 1;
        let mut vk_by_keycode: Vec<Option<u32>> = Vec::with_capacity(count as usize);
        // level 0 的 keysym（修饰键判定用），与 vk_by_keycode 同下标。
        let mut level0_by_keycode: Vec<u32> = Vec::with_capacity(count as usize);
        let mut keycode_by_vk: HashMap<u32, u8> = HashMap::new();
        let mut fetched = 0_u32;
        while fetched < count {
            let chunk = (count - fetched).min(255) as u8;
            let reply = conn
                .get_keyboard_mapping((u32::from(min) + fetched) as u8, chunk)
                .map_err(|e| format!("get_keyboard_mapping: {e}"))?
                .reply()
                .map_err(|e| format!("get_keyboard_mapping reply: {e}"))?;
            // 每块用**自己**报告的 keysyms_per_keycode 切分。把多块拼成一个扁平
            // Vec 再拿最后一块的 per 去切，块间不一致时会整体错位（256 键码的
            // 服务器正好分两块）。
            let per = reply.keysyms_per_keycode as usize;
            for i in 0..usize::from(chunk) {
                let base = i * per;
                // 键位表理论上够长，但服务端异常时越界切片会直接 panic 整个钩子线程。
                let Some(symbols) = reply.keysyms.get(base..base + per) else { break };
                // 取第一个能映射到 VK 的 keysym（level 0 优先，NoSymbol 时看后续 level）
                let mut vk = None;
                for sym in symbols {
                    if *sym == 0 {
                        continue;
                    }
                    if let Some(mapped) = keymap::vk_for_keysym(*sym) {
                        vk = Some(mapped);
                        break;
                    }
                }
                let keycode = min + (fetched as usize + i) as u8;
                if let Some(vk) = vk {
                    keycode_by_vk.entry(vk).or_insert(keycode);
                }
                vk_by_keycode.push(vk);
                level0_by_keycode.push(symbols.first().copied().unwrap_or(0));
            }
            fetched += u32::from(chunk);
        }

        // 修饰键映射：modmap 每行是一个修饰位对应的 keycode 列表
        let modmap = conn
            .get_modifier_mapping()
            .map_err(|e| format!("get_modifier_mapping: {e}"))?
            .reply()
            .map_err(|e| format!("get_modifier_mapping reply: {e}"))?;
        let keycodes = &modmap.keycodes;
        // 服务端给的是「每个修饰键家族的 keycode 数」，按它切行；以前按 len/8 猜，
        // 遇到空/过短的 modmap 会越界 panic（Xvfb、精简 XWayland 都可能这样）。
        let per_mod = usize::from(modmap.keycodes_per_modifier());
        let mut masks = [0_u32; 8]; // [Shift, Lock, Control, Mod1, Mod2, Mod3, Mod4, Mod5]
        for family in 0..8 {
            for i in 0..per_mod {
                let Some(&keycode) = keycodes.get(family * per_mod + i) else { continue };
                if keycode < min || keycode > max {
                    continue;
                }
                // 只看 level 0：修饰键的高 level 常是 Meta_L/ISO_Level3_Shift 之类，
                // 遍历全部 level 会把 Alt 键的 level-1 `Meta_L` 归进 super_mask，
                // 于是按 Alt 同时上报 Alt+Super。
                let Some(level0) = level0_by_keycode.get((keycode - min) as usize).copied() else {
                    continue;
                };
                let (is_control, is_alt, is_super, is_shift) = match level0 {
                    keymap::keysym::CONTROL_L | keymap::keysym::CONTROL_R => (true, false, false, false),
                    keymap::keysym::ALT_L | keymap::keysym::ALT_R
                    | keymap::keysym::ISO_LEVEL3_SHIFT => (false, true, false, false),
                    keymap::keysym::SUPER_L | keymap::keysym::SUPER_R
                    | keymap::keysym::META_L | keymap::keysym::META_R => (false, false, true, false),
                    keymap::keysym::SHIFT_L | keymap::keysym::SHIFT_R => (false, false, false, true),
                    _ => (false, false, false, false),
                };
                let bit = 1_u32 << family;
                if is_control {
                    masks[2] |= bit;
                }
                if is_alt {
                    masks[3] |= bit;
                }
                if is_super {
                    masks[6] |= bit;
                }
                if is_shift {
                    masks[0] |= bit;
                }
            }
        }
        let (detected_caps, detected_num) =
            detect_lock_family_bits(keycodes, per_mod, min, &level0_by_keycode);
        // 探测不到时退回协议约定（Lock=1<<1 / Mod2=1<<4）：多出来的变体无害——
        // 没有键绑定在那个家族上，服务器的修饰状态就永远不会置位；漏掉真实位
        // 才是致命的。
        let caps_lock_mask = if detected_caps != 0 {
            detected_caps
        } else {
            u32::from(ModMask::LOCK)
        };
        let num_lock_mask = if detected_num != 0 {
            detected_num
        } else {
            u32::from(ModMask::M2)
        };
        Ok(Self {
            vk_by_keycode,
            keycode_by_vk,
            min_keycode: min,
            control_mask: masks[2],
            alt_mask: masks[3],
            super_mask: masks[6],
            shift_mask: masks[0],
            caps_lock_mask,
            num_lock_mask,
        })
    }

    /// CapsLock / NumLock 位合并（`grab_mask_matches` 判定用）。
    pub fn lock_bits(&self) -> u32 {
        self.caps_lock_mask | self.num_lock_mask
    }

    pub fn vk_for_keycode(&self, keycode: u16) -> Option<u32> {
        if keycode < self.min_keycode as u16 {
            return None;
        }
        let index = (keycode - self.min_keycode as u16) as usize;
        self.vk_by_keycode.get(index).copied().flatten()
    }

    pub fn keycode_for_vk(&self, vk: u32) -> Option<u8> {
        self.keycode_by_vk.get(&vk).copied()
    }

    /// PTT 组合成员 VK → X 修饰位掩码。非修饰键返回 None。
    pub fn modifier_mask_for_vk(&self, vk: u32) -> Option<u32> {
        match vk {
            0xA0 | 0xA1 => Some(self.shift_mask),
            0xA2 | 0xA3 => Some(self.control_mask),
            0xA4 | 0xA5 => Some(self.alt_mask),
            0x5B | 0x5C => Some(self.super_mask),
            _ => None,
        }
    }
}

/// X11 上一次捕获到的窗口信息（context/linux.rs 与卡片热键前台校验共用）。
#[derive(Debug, Default, Clone)]
pub struct WindowInfo {
    pub pid: u32,
    pub process_name: String,
    pub window_class: String,
    pub window_title: String,
}

/// 一条 X11 连接 + 键位表。廉价对象，按使用方持有。
pub struct X11Client {
    conn: RustConnection,
    pub keymap: X11Keymap,
    root: u32,
    /// 主键盘 / 主指针的**真实**设备 ID（XIQueryDevice 解析，失败才用 Xorg 默认值）。
    master_keyboard_id: u16,
    master_pointer_id: u16,
}

/// 解析主键盘 / 主指针的设备 ID。
///
/// `XIAllMasterDevices` 只是集合 ID，**不能**直接当设备 ID 传给 grab/query_pointer；
/// 而 2/3 只是 Xorg 的默认编排，多主设备（如额外接一把键盘）时并不成立。
fn master_device_ids(conn: &RustConnection) -> (u16, u16) {
    let mut keyboard = DEFAULT_MASTER_KEYBOARD;
    let mut pointer = DEFAULT_MASTER_POINTER;
    // XI2 规定先协商版本再发其它 XInput 请求；不先 QueryVersion 的话，
    // 严格实现的服务端会直接拒绝 XIQueryDevice（结果只剩兜底 ID）。
    let _ = conn
        .xinput_xi_query_version(2, 2)
        .ok()
        .and_then(|cookie| cookie.reply().ok());
    let reply = conn
        .xinput_xi_query_device(XI_ALL_MASTER)
        .ok()
        .and_then(|cookie| cookie.reply().ok());
    if let Some(reply) = reply {
        for info in reply.infos {
            if info.type_ == xinput::DeviceType::MASTER_KEYBOARD {
                keyboard = info.deviceid;
            } else if info.type_ == xinput::DeviceType::MASTER_POINTER {
                pointer = info.deviceid;
            }
        }
    }
    (keyboard, pointer)
}

impl X11Client {
    pub fn connect() -> Result<Self, String> {
        let (conn, screen_num) = RustConnection::connect(None).map_err(|e| format!("X11 connect: {e:?}"))?;
        // 多屏（DISPLAY=:0.1）时不能硬取 roots[0]：根窗口、grab、指针坐标全都会错屏。
        let root = conn
            .setup()
            .roots
            .get(screen_num)
            .ok_or_else(|| format!("X11 screen {screen_num} not found"))?
            .root;
        let keymap = X11Keymap::load(&conn)?;
        let (master_keyboard_id, master_pointer_id) = master_device_ids(&conn);
        Ok(Self { conn, keymap, root, master_keyboard_id, master_pointer_id })
    }

    pub fn root(&self) -> u32 {
        self.root
    }

    /// 重新读取键位表（`MappingNotify`：setxkbmap / 布局切换后 keycode→VK 变了）。
    /// 返回 false 表示读取失败（连接已断），调用方应放弃重抓。
    pub fn reload_keymap(&mut self) -> bool {
        match X11Keymap::load(&self.conn) {
            Ok(keymap) => {
                self.keymap = keymap;
                true
            }
            Err(error) => {
                crate::commands::system::write_log_line(&format!(
                    "[x11-hook] reload keymap failed: {error}"
                ));
                false
            }
        }
    }

    pub fn conn(&self) -> &RustConnection {
        &self.conn
    }

    /// 初始化 XInput2 版本协商并在 root 上订阅原始事件 + 设备事件。
    pub fn select_input_events(&self) -> Result<(), String> {
        self.conn
            .xinput_xi_query_version(2, 2)
            .map_err(|e| format!("xi_query_version: {e}"))?
            .reply()
            .map_err(|e| format!("xi_query_version reply: {e}"))?;
        let combined = XIEventMask::from(select_event_mask());
        self.conn
            .xinput_xi_select_events(
                self.root,
                &[xinput::EventMask {
                    deviceid: XI_ALL_MASTER,
                    mask: vec![combined],
                }],
            )
            .map_err(|e| format!("xi_select_events: {e}"))?
            .check()
            .map_err(|e| format!("xi_select_events check: {e}"))
    }

    /// 非阻塞拉取一个事件（供 keyboard/linux.rs 的轮询循环使用）。
    pub fn poll_event(&self) -> Result<Option<x11rb::protocol::Event>, String> {
        self.conn
            .poll_for_event()
            .map_err(|e| format!("poll_for_event: {e:?}"))
    }

    // ─── passive grabs ───

    /// 抓一个键。`sync_grab=true`：同步模式（事件冻结、逐个决定吞/放行），用于 Esc、
    /// 卡片 Ctrl+C；`false`：异步模式，命中即吞，用于专属热键（PTT / 免提 / AI 开关）。
    /// 返回 false = 抓取失败（多半被其它客户端先抓了）。
    pub fn grab_key(&self, vk: u32, modifiers: u32, sync_grab: bool) -> bool {
        let Some(keycode) = self.keymap.keycode_for_vk(vk) else {
            return true; // 键位表里没有的 VK 不需要抓（视为成功，避免误报）
        };
        let mut succeeded = Vec::new();
        let mut ok = true;
        for mask in lock_variant_masks(
            modifiers,
            self.keymap.caps_lock_mask,
            self.keymap.num_lock_mask,
        ) {
            if self.grab_key_mask(keycode, mask, sync_grab) {
                succeeded.push(mask);
            } else {
                ok = false;
            }
        }
        if !ok {
            // 部分成功必须回滚：残留的抓取照样把事件送到我们这里，与 raw 事件
            // 形成双触发，而调用方因为返回 false 又不会把它记进 grabbed_keys。
            for mask in succeeded {
                self.ungrab_key_mask(keycode, mask);
            }
            let _ = self.conn.flush();
        }
        ok
    }

    fn grab_key_mask(&self, keycode: u8, mask: u32, sync_grab: bool) -> bool {
        let cookie = self.conn.xinput_xi_passive_grab_device(
            x11rb::CURRENT_TIME,
            self.root,
            x11rb::NONE as u32,
            keycode as u32,
            self.master_keyboard_id,
            GrabType::KEYCODE,
            if sync_grab { GrabMode22::SYNC } else { GrabMode22::ASYNC },
            XprotoGrabMode::ASYNC,
            // owner_events=false：事件一律按抓取窗口（root）投递。SayIt 的 WebView
            // 是 GTK 另一条 X 连接创建的，本来就不算「本客户端的窗口」，两种取值
            // 都免不了抓；自有窗口内按 Esc/Ctrl+C 由前台 pid 校验兜底（Esc 用来取消
            // 录音本身也是合理的）。
            GrabOwner::from(false),
            &[grab_key_event_mask()],
            &[mask],
        );
        match cookie.ok().and_then(|c| c.reply().ok()) {
            Some(info) => info.modifiers.iter().all(|s| s.status == xproto::GrabStatus::SUCCESS),
            None => {
                crate::commands::system::write_log_line(&format!(
                    "[x11-hook] grab_key keycode={keycode} mask=0x{mask:X} failed"
                ));
                false
            }
        }
    }

    /// 抓鼠标按键（VK 0x04/0x05/0x06 → X button 2/8/9）。
    ///
    /// 按钮抓取的掩码同样是「修饰位组合」：CapsLock/NumLock 置位时不遍历 4 个变体，
    /// X Server 就不会在那些状态下触发抓取，而 raw 事件又因为 holds_button 判定为
    /// 「已抓取」被丢弃 —— 开 NumLock 后鼠标热键会彻底无响应。
    pub fn grab_button(&self, vk: u32, sync_grab: bool) -> bool {
        let Some(button) = button_for_mouse_vk(vk) else {
            return true;
        };
        let mut succeeded = Vec::new();
        let mut ok = true;
        for mask in lock_variant_masks(
            0,
            self.keymap.caps_lock_mask,
            self.keymap.num_lock_mask,
        ) {
            if self.grab_button_mask(button, mask, sync_grab) {
                succeeded.push(mask);
            } else {
                ok = false;
            }
        }
        if !ok {
            for mask in succeeded {
                self.ungrab_button_mask(button, mask);
            }
            let _ = self.conn.flush();
        }
        ok
    }

    fn grab_button_mask(&self, button: u8, mask: u32, sync_grab: bool) -> bool {
        let cookie = self.conn.xinput_xi_passive_grab_device(
            x11rb::CURRENT_TIME,
            self.root,
            x11rb::NONE as u32,
            button as u32,
            self.master_pointer_id,
            GrabType::BUTTON,
            if sync_grab { GrabMode22::SYNC } else { GrabMode22::ASYNC },
            XprotoGrabMode::ASYNC,
            GrabOwner::from(false),
            &[grab_button_event_mask()],
            &[mask],
        );
        match cookie.ok().and_then(|c| c.reply().ok()) {
            Some(info) => info.modifiers.iter().all(|s| s.status == xproto::GrabStatus::SUCCESS),
            None => {
                crate::commands::system::write_log_line(&format!(
                    "[x11-hook] grab_button button={button} mask=0x{mask:X} failed"
                ));
                false
            }
        }
    }

    pub fn ungrab_key(&self, vk: u32, modifiers: u32) {
        if let Some(keycode) = self.keymap.keycode_for_vk(vk) {
            for mask in lock_variant_masks(
            modifiers,
            self.keymap.caps_lock_mask,
            self.keymap.num_lock_mask,
        ) {
                self.ungrab_key_mask(keycode, mask);
            }
            // ungrab 没有 reply，请求会留在 x11rb 写缓冲里；poll_for_event()
            // 不会自动刷新，不 flush 的话抓取迟迟不解除。
            let _ = self.conn.flush();
        }
    }

    fn ungrab_key_mask(&self, keycode: u8, mask: u32) {
        let _ = self.conn.xinput_xi_passive_ungrab_device(
            self.root,
            keycode as u32,
            self.master_keyboard_id,
            GrabType::KEYCODE,
            &[mask],
        );
    }

    pub fn ungrab_button(&self, vk: u32) {
        if let Some(button) = button_for_mouse_vk(vk) {
            // 与 grab_button 对称：4 个锁定位变体都要解抓，否则 NumLock 状态一换就漏。
            for mask in lock_variant_masks(
            0,
            self.keymap.caps_lock_mask,
            self.keymap.num_lock_mask,
        ) {
                self.ungrab_button_mask(button, mask);
            }
            let _ = self.conn.flush();
        }
    }

    fn ungrab_button_mask(&self, button: u8, mask: u32) {
        let _ = self.conn.xinput_xi_passive_ungrab_device(
            self.root,
            button as u32,
            self.master_pointer_id,
            GrabType::BUTTON,
            &[mask],
        );
    }

    /// 同步抓取被触发后决定键盘事件去向：吞掉 = `ASYNC_DEVICE`；放行 = `REPLAY_DEVICE`
    /// （像没抓过一样回放给前台窗口）。
    pub fn allow_key_event(&self, replay: bool) {
        let mode = if replay {
            xinput::EventMode::REPLAY_DEVICE
        } else {
            xinput::EventMode::ASYNC_DEVICE
        };
        let _ = self
            .conn
            .xinput_xi_allow_events(x11rb::CURRENT_TIME, self.master_keyboard_id, mode, 0, self.root);
        // 同步抓取（SYNC）触发后 X Server 会冻结设备等这一条；它没有 reply，
        // 必须主动 flush，否则键盘一直冻着（表现为输入假死）。
        let _ = self.conn.flush();
    }

    /// 按钮抓取被触发后解除冻结。
    pub fn allow_button_event(&self, replay: bool) {
        let mode = if replay {
            xinput::EventMode::REPLAY_DEVICE
        } else {
            xinput::EventMode::ASYNC_DEVICE
        };
        let _ = self
            .conn
            .xinput_xi_allow_events(x11rb::CURRENT_TIME, self.master_pointer_id, mode, 0, self.root);
        // 同 allow_key_event：无 reply，必须 flush 才能解除指针冻结。
        let _ = self.conn.flush();
    }

    // ─── XTEST ───

    /// XTEST 合成按键（vk → 当前键位表的 keycode）。
    pub fn fake_key(&self, vk: u32, press: bool) -> Result<(), String> {
        let Some(keycode) = self.keymap.keycode_for_vk(vk) else {
            return Err(format!("no keycode for vk=0x{vk:X}"));
        };
        self.conn
            .xtest_fake_input(if press { 2 } else { 3 }, keycode, 0, self.root, 0, 0, 0)
            .map_err(|e| format!("fake_input: {e}"))?
            .check()
            .map_err(|e| format!("fake_input check: {e}"))
    }

    /// 合成修饰键 + 主键的完整按下/抬起序列（如 Ctrl+V / Ctrl+Shift+V）。
    pub fn fake_combo(&self, modifier_vks: &[u32], main_vk: u32) -> Result<(), String> {
        for &vk in modifier_vks {
            self.fake_key(vk, true)?;
        }
        self.fake_key(main_vk, true)?;
        self.fake_key(main_vk, false)?;
        for &vk in modifier_vks.iter().rev() {
            self.fake_key(vk, false)?;
        }
        Ok(())
    }

    // ─── 物理键态 ───

    /// 这些 VK 此刻是否物理按着（query_keymap 位图 + XIQueryPointer 按钮位图）。
    /// XTEST 注入的键也进主设备，所以远程桌面的按键同样能查到。
    pub fn physical_key_states(&self, vks: &[u32]) -> Vec<bool> {
        let keymap_bits = self.conn.query_keymap().ok().and_then(|c| c.reply().ok());
        let buttons = self.pointer_buttons();
        vks.iter()
            .map(|&vk| {
                if let Some(button) = button_for_mouse_vk(vk) {
                    return is_button_down(&buttons, button);
                }
                let Some(keycode) = self.keymap.keycode_for_vk(vk) else {
                    return false;
                };
                keymap_bits
                    .as_ref()
                    .map(|bits| bits.keys[keycode as usize / 8] & (1 << (keycode % 8)) != 0)
                    .unwrap_or(false)
            })
            .collect()
    }

    /// 鼠标按钮位图（XIQueryPointer 的 buttons 字段，bit i = 按钮 i+1）。
    fn pointer_buttons(&self) -> Vec<u32> {
        self.conn
            .xinput_xi_query_pointer(self.root, self.master_pointer_id)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|reply| reply.buttons)
            .unwrap_or_default()
    }

    /// 鼠标光标当前位置（root 坐标）。
    pub fn pointer_position(&self) -> Option<(i32, i32)> {
        let reply = self
            .conn
            .xinput_xi_query_pointer(self.root, self.master_pointer_id)
            .ok()?
            .reply()
            .ok()?;
        Some((fp16_to_i32(reply.root_x), fp16_to_i32(reply.root_y)))
    }

    // ─── EWMH：前台窗口 ───

    /// 读取前台窗口信息（pid / 进程名 / WM_CLASS / _NET_WM_NAME）。
    pub fn active_window_info(&self) -> WindowInfo {
        let mut info = WindowInfo::default();
        let Some(window) = self.active_window() else {
            return info;
        };
        info.pid = self.window_pid(window).unwrap_or(0);
        info.process_name = self.process_name_for_pid(info.pid);
        info.window_class = self.window_class(window);
        info.window_title = self.window_title(window);
        info
    }

    fn atom(&self, name: &str) -> Option<u32> {
        self.conn
            .intern_atom(false, name.as_bytes())
            .ok()?
            .reply()
            .ok()
            .map(|r| r.atom)
    }

    /// EWMH `_NET_ACTIVE_WINDOW`（供 context/linux.rs 读窗口几何）。
    pub fn active_window(&self) -> Option<u32> {
        let atom = self.atom("_NET_ACTIVE_WINDOW")?;
        let reply = self
            .conn
            .get_property(false, self.root, atom, xproto::AtomEnum::WINDOW, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        if reply.format != 32 || reply.value_len == 0 {
            return None;
        }
        let first = reply.value32()?.next();
        first.filter(|&w| w != 0)
    }

    fn window_pid(&self, window: u32) -> Option<u32> {
        let atom = self.atom("_NET_WM_PID")?;
        let reply = self
            .conn
            .get_property(false, window, atom, xproto::AtomEnum::CARDINAL, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        let first = reply.value32()?.next();
        first
    }

    fn process_name_for_pid(&self, pid: u32) -> String {
        if pid == 0 {
            return String::new();
        }
        std::fs::read_to_string(format!("/proc/{pid}/comm"))
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    }

    fn window_class(&self, window: u32) -> String {
        let Some(reply) = self
            .conn
            .get_property(false, window, xproto::AtomEnum::WM_CLASS, xproto::AtomEnum::STRING, 0, 256)
            .ok().and_then(|c| c.reply().ok())
        else {
            return String::new();
        };
        // WM_CLASS 是 "instance\0class\0" 两段；取第二段（类名）。
        let bytes = reply.value;
        let parts: Vec<&[u8]> = bytes.split(|&b| b == 0).filter(|s| !s.is_empty()).collect();
        let chosen = parts.last().copied().unwrap_or(&[]);
        String::from_utf8_lossy(chosen).to_string()
    }

    fn window_title(&self, window: u32) -> String {
        // _NET_WM_NAME（UTF8）优先，WM_NAME（STRING）兜底。
        if let Some(atom) = self.atom("_NET_WM_NAME") {
            let utf8 = self.atom("UTF8_STRING").unwrap_or_else(|| self.atom("STRING").unwrap_or(0));
            if let Some(reply) = self
                .conn
                .get_property(false, window, atom, utf8, 0, 1024)
                .ok().and_then(|c| c.reply().ok())
            {
                if reply.value_len > 0 {
                    return String::from_utf8_lossy(&reply.value).trim().to_string();
                }
            }
        }
        self.conn
            .get_property(false, window, xproto::AtomEnum::WM_NAME, xproto::AtomEnum::STRING, 0, 1024)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|reply| String::from_utf8_lossy(&reply.value).trim().to_string())
            .unwrap_or_default()
    }

    /// 前台窗口 pid（卡片热键前台校验与 current_foreground_hwnd 用）。
    pub fn active_pid(&self) -> isize {
        self.active_window()
            .and_then(|w| self.window_pid(w))
            .map(|p| p as isize)
            .unwrap_or(0)
    }

    // ─── XRandR 显示器 ───

    /// 枚举所有活动显示器的几何（CRTC）。
    pub fn monitors(&self) -> Vec<crate::context::MonitorBounds> {
        let resources = match self
            .conn
            .randr_get_screen_resources_current(self.root)
            .ok()
            .and_then(|c| c.reply().ok())
        {
            Some(resources) => resources,
            None => return Vec::new(),
        };
        let mut monitors = Vec::new();
        for crtc in resources.crtcs {
            let Some(info) = self
                .conn
                .randr_get_crtc_info(crtc, x11rb::CURRENT_TIME)
                .ok().and_then(|c| c.reply().ok())
            else {
                continue;
            };
            if info.width == 0 || info.height == 0 {
                continue;
            }
            monitors.push(crate::context::MonitorBounds {
                left: info.x as i32,
                top: info.y as i32,
                right: info.x as i32 + info.width as i32,
                bottom: info.y as i32 + info.height as i32,
                source: "xrandr".to_string(),
            });
        }
        monitors
    }
}

/// 从 modmap（每家族的 keycode 列表）+ 每键 level-0 keysym，找出 CapsLock /
/// NumLock 各自落在哪个修饰家族。
///
/// NumLock 的位置由 xkb 决定：常见 Mod2，个别布局/变体绑到 Mod1 或 Mod5。
/// 纯函数（`load` 需要 X 连接测不了），headless 单测用假数据覆盖。
fn detect_lock_family_bits(
    keycodes: &[u8],
    per_mod: usize,
    min: u8,
    level0_by_keycode: &[u32],
) -> (u32, u32) {
    let mut caps = 0_u32;
    let mut num = 0_u32;
    for family in 0..8_usize {
        for i in 0..per_mod {
            let Some(&keycode) = keycodes.get(family * per_mod + i) else { continue };
            if keycode < min {
                continue;
            }
            let Some(&level0) = level0_by_keycode.get(usize::from(keycode - min)) else {
                continue;
            };
            match level0 {
                keymap::keysym::CAPS_LOCK => caps |= 1 << family,
                keymap::keysym::NUM_LOCK => num |= 1 << family,
                _ => {}
            }
        }
    }
    (caps, num)
}

/// XGrabKey 的经典处理：把 CapsLock/NumLock 的四种组合都抓上，否则锁定键打开时
/// passive grab 的修饰状态对不上、一个变体都不命中。
///
/// 两个锁定位都来自键位表实测（[`X11Keymap::caps_lock_mask`] /
/// [`X11Keymap::num_lock_mask`]）——硬编码 Lock/Mod2 在「NumLock 绑到别处」的
/// 配置下会漏抓真实位。
fn lock_variant_masks(mask: u32, caps_lock: u32, num_lock: u32) -> Vec<u32> {
    vec![
        mask,
        mask | caps_lock,
        mask | num_lock,
        mask | caps_lock | num_lock,
    ]
}

/// 抓取用的修饰位与实际按下的修饰位是否等价（忽略 CapsLock/NumLock 这类锁定位）。
///
/// 用来判断「这次按键会不会命中 passive grab」：命中则由设备事件驱动状态机，
/// 没命中（如带额外修饰键、或锁定键状态不同）就必须继续走 raw 事件。
///
/// `lock_bits` 是键位表实测的锁定键位（见 [`detect_lock_family_bits`]）。
/// 注：若某锁定键与真实修饰键共享家族（如 NumLock 绑到 Alt 所在的 Mod1），
/// 服务器本身也无法区分两者——passive grab 按家族位触发，这种配置对任何
/// X11 客户端都是先天歧义，此处与服务器保持同一口径即可。
pub fn grab_mask_matches(grab_mask: u32, pressed_mask: u32, lock_bits: u32) -> bool {
    (grab_mask & !lock_bits) == (pressed_mask & !lock_bits)
}

/// 从修饰键物理状态构造 X 修饰位掩码（raw 事件不带 mods，需要自己算）。
pub fn modifier_mask_from_states(states: &[bool], keymap: &X11Keymap) -> u32 {
    let mut mask = 0_u32;
    for (i, &vk) in ALL_MODIFIER_VKS.iter().enumerate() {
        if states.get(i).copied().unwrap_or(false) {
            if let Some(bits) = keymap.modifier_mask_for_vk(vk) {
                mask |= bits;
            }
        }
    }
    mask
}

/// 鼠标 VK → X 按钮。X 按钮：1 左、2 中、8/9 侧键。
pub fn button_for_mouse_vk(vk: u32) -> Option<u8> {
    match vk {
        0x04 => Some(2),
        0x05 => Some(8),
        0x06 => Some(9),
        _ => None,
    }
}

fn is_button_down(buttons: &[u32], button: u8) -> bool {
    let index = (button - 1) as usize / 32;
    let bit = ((button - 1) % 32) as u32;
    buttons.get(index).is_some_and(|word| word & (1 << bit) != 0)
}

fn fp16_to_i32(value: xinput::Fp1616) -> i32 {
    ((value as f64) / 65536.0).round() as i32
}

// ─── 修饰键标志（镜像 macos.rs 的 CGEventFlags 用法）───

pub const MOD_ALT: u32 = 1 << 0;
pub const MOD_CONTROL: u32 = 1 << 1;
pub const MOD_SHIFT: u32 = 1 << 2;
pub const MOD_META: u32 = 1 << 3;

/// XI 设备事件的 mods.effective → SayIt 内部修饰标志。
pub fn effective_mods(effective: u32, keymap: &X11Keymap) -> u32 {
    let mut flags = 0_u32;
    if effective & keymap.shift_mask != 0 {
        flags |= MOD_SHIFT;
    }
    if effective & keymap.control_mask != 0 {
        flags |= MOD_CONTROL;
    }
    if effective & keymap.alt_mask != 0 {
        flags |= MOD_ALT;
    }
    if effective & keymap.super_mask != 0 {
        flags |= MOD_META;
    }
    flags
}

/// 所有修饰键 VK（查询物理状态用）。
pub const ALL_MODIFIER_VKS: [u32; 8] = [0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0x5B, 0x5C];

/// 从成员 VK 的物理状态构造修饰标志（原始事件路径：raw 事件不带 mods）。
pub fn modifier_flags_from_states(states: &[bool]) -> u32 {
    let mut flags = 0_u32;
    for (i, &vk) in ALL_MODIFIER_VKS.iter().enumerate() {
        let bit = match vk {
            0xA0 | 0xA1 => MOD_SHIFT,
            0xA2 | 0xA3 => MOD_CONTROL,
            0xA4 | 0xA5 => MOD_ALT,
            0x5B | 0x5C => MOD_META,
            _ => unreachable!(),
        };
        if states.get(i).copied().unwrap_or(false) {
            flags |= bit;
        }
    }
    flags
}

// ─── 跨线程共享连接（is_ptt_member_physically_down / current_foreground_hwnd 用）───
//
// 钩子线程持有自己的连接；成员看门狗（每 100ms）与卡片热键前台校验走这条共享连接，
// 短暂互斥，避免每次都重连 + 重读键位表。
static SHARED_CLIENT: once_cell::sync::Lazy<Mutex<Option<X11Client>>> =
    once_cell::sync::Lazy::new(|| Mutex::new(None));

/// 作废共享连接（X 断线 / 会话注销后，旧连接上的一切查询都会失败）。
pub fn reset_shared_client() {
    *SHARED_CLIENT.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

/// 在共享连接上执行闭包；连接不可用（无 X server）时返回 None。
pub fn with_shared_client<T>(f: impl FnOnce(&X11Client) -> T) -> Option<T> {
    let mut guard = SHARED_CLIENT.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_none() {
        *guard = X11Client::connect().ok();
    }
    guard.as_ref().map(f)
}

/// 当前前台窗口 pid（current_foreground_hwnd / 卡片热键前台校验）。
pub fn shared_active_pid() -> isize {
    with_shared_client(|client| client.active_pid()).unwrap_or(0)
}

/// 单个 VK 是否物理按着（成员看门狗用）。
pub fn shared_is_physically_down(vk: u32) -> bool {
    with_shared_client(|client| client.physical_key_states(&[vk])[0]).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::{detect_lock_family_bits, grab_mask_matches, lock_variant_masks};

    /// raw 事件让位给设备事件的判据：只看真实修饰键，锁定位（CapsLock/NumLock）不算。
    /// 锁定位用协议约定值（Lock=1<<1、Mod2=1<<4），即标准 Xorg 布局探测出来的结果。
    #[test]
    fn grab_mask_match_ignores_lock_bits() {
        const SHIFT: u32 = 1 << 0;
        const LOCK: u32 = 1 << 1;
        const CONTROL: u32 = 1 << 2;
        const MOD2: u32 = 1 << 4;
        const LOCK_BITS: u32 = LOCK | MOD2;

        // 无修饰抓取：裸按命中；带 CapsLock/NumLock 仍命中
        assert!(grab_mask_matches(0, 0, LOCK_BITS));
        assert!(grab_mask_matches(0, LOCK, LOCK_BITS));
        assert!(grab_mask_matches(0, LOCK | MOD2, LOCK_BITS));
        // 带真实修饰键不命中——Ctrl+Esc 必须继续走 raw，否则按键会彻底消失
        assert!(!grab_mask_matches(0, CONTROL, LOCK_BITS));
        assert!(!grab_mask_matches(0, SHIFT, LOCK_BITS));

        // Ctrl+K 的抓取：Ctrl 按下命中，Ctrl+Shift 不命中
        assert!(grab_mask_matches(CONTROL, CONTROL, LOCK_BITS));
        assert!(grab_mask_matches(CONTROL, CONTROL | LOCK, LOCK_BITS));
        assert!(!grab_mask_matches(CONTROL, CONTROL | SHIFT, LOCK_BITS));
        assert!(!grab_mask_matches(CONTROL, 0, LOCK_BITS));
    }

    /// 抓取掩码必须覆盖 CapsLock/NumLock 四种组合：只抓 mask 本身的话，开 NumLock
    /// 后同一个键命不中抓取（热键彻底失效），而 raw 又因 holds_* 判定「已抓取」被丢弃。
    #[test]
    fn lock_variants_cover_caps_and_num_lock() {
        const LOCK: u32 = 1 << 1;
        const MOD2: u32 = 1 << 4;

        let variants = lock_variant_masks(0, LOCK, MOD2);
        assert_eq!(variants, vec![0, LOCK, MOD2, LOCK | MOD2]);

        let with_control = lock_variant_masks(1 << 2, LOCK, MOD2);
        assert_eq!(with_control.len(), 4);
        assert!(with_control.contains(&(1 << 2)));
        assert!(with_control.contains(&((1 << 2) | LOCK | MOD2)));
    }

    /// NumLock 绑到 Mod1（1<<3）的怪配置：变体与匹配都必须用**实测位**。
    /// 硬编码 Mod2 时，四个变体没有一个覆盖服务器真实修饰状态，开 NumLock 后
    /// 热键整体失灵——正是本项修复的目标场景。
    #[test]
    fn grab_variants_follow_actual_lock_bits() {
        const CAPS: u32 = 1 << 1;
        const NUM_ON_MOD1: u32 = 1 << 3;
        const LOCK_BITS: u32 = CAPS | NUM_ON_MOD1;

        // 变体按真实位枚举，不含硬编码的 Mod2
        assert_eq!(
            lock_variant_masks(0, CAPS, NUM_ON_MOD1),
            vec![0, CAPS, NUM_ON_MOD1, CAPS | NUM_ON_MOD1]
        );

        // 抓取变体含真实 NumLock 位 → 裸按命中（服务器状态下 NumLock 置位）
        assert!(grab_mask_matches(NUM_ON_MOD1, 0, LOCK_BITS));
        assert!(grab_mask_matches(0, NUM_ON_MOD1, LOCK_BITS));
        // 硬编码的 Mod2（1<<4）在这种配置下是别的修饰键，不能再被忽略
        assert!(!grab_mask_matches(1 << 4, 0, LOCK_BITS));
        // 真实修饰键的比对不受影响
        assert!(!grab_mask_matches(0, 1 << 2, LOCK_BITS));
    }

    /// modmap 探测：CapsLock/NumLock 的家族位从服务器的修饰映射读出，
    /// 家族、越界、缺键都能安全跳过。
    #[test]
    fn lock_family_bits_detected_from_modmap() {
        // min=8，每家族 2 个 keycode；family1 放 CapsLock，family3（Mod1）放 NumLock。
        let min = 8_u8;
        let per_mod = 2_usize;
        let mut level0 = vec![0_u32; 300];
        level0[usize::from(20 - min)] = super::keymap::keysym::CAPS_LOCK;
        level0[usize::from(30 - min)] = super::keymap::keysym::NUM_LOCK;
        let mut keycodes = vec![0_u8; 16];
        keycodes[1 * per_mod] = 20;
        keycodes[3 * per_mod + 1] = 30;

        let (caps, num) = detect_lock_family_bits(&keycodes, per_mod, min, &level0);
        assert_eq!(caps, 1 << 1); // CapsLock 在 Lock 家族
        assert_eq!(num, 1 << 3); // NumLock 被绑到了 Mod1

        // 空 modmap / 键码越界 / 无锁定键：全零（调用方退回协议约定位）
        let empty = detect_lock_family_bits(&[], 0, min, &level0);
        assert_eq!(empty, (0, 0));
        let out_of_range = vec![255_u8; 16];
        let none_found = detect_lock_family_bits(&out_of_range, 2, min, &level0);
        assert_eq!(none_found, (0, 0));
    }
}
