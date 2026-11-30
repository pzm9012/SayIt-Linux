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

/// XInput2 的 XIAllMasterDevices / 主设备 ID。
const XI_ALL_MASTER: u16 = 3;
const XI_MASTER_KEYBOARD: u16 = 2;
const XI_MASTER_POINTER: u16 = 1;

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
}

impl X11Keymap {
    fn load(conn: &impl Connection) -> Result<Self, String> {
        let setup = conn.setup();
        let min = setup.min_keycode;
        let max = setup.max_keycode;
        if max < min {
            return Err("empty keycode range".to_string());
        }
        let count = (max - min + 1) as u8;
        let reply = conn
            .get_keyboard_mapping(min, count)
            .map_err(|e| format!("get_keyboard_mapping: {e}"))?
            .reply()
            .map_err(|e| format!("get_keyboard_mapping reply: {e}"))?;
        let per = reply.keysyms_per_keycode as usize;
        let mut vk_by_keycode = Vec::with_capacity(count as usize);
        let mut keycode_by_vk: HashMap<u32, u8> = HashMap::new();
        for i in 0..count as usize {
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
            if let Some(vk) = vk {
                keycode_by_vk.entry(vk).or_insert(min + i as u8);
            }
            vk_by_keycode.push(vk);
        }

        // 修饰键映射：modmap 每行是一个修饰位对应的 keycode 列表
        let modmap = conn
            .get_modifier_mapping()
            .map_err(|e| format!("get_modifier_mapping: {e}"))?
            .reply()
            .map_err(|e| format!("get_modifier_mapping reply: {e}"))?;
        let keycodes = &modmap.keycodes;
        let per_mod = (keycodes.len() / 8).max(1);
        let mut masks = [0_u32; 8]; // [Shift, Lock, Control, Mod1, Mod2, Mod3, Mod4, Mod5]
        for family in 0..8 {
            for i in 0..per_mod {
                let keycode = keycodes[family * per_mod + i];
                if keycode < min || keycode > max {
                    continue;
                }
                let base = (keycode - min) as usize * per;
                // 只看 level 0：修饰键的高 level 常是 Meta_L/ISO_Level3_Shift 之类，
                // 遍历全部 level 会把 Alt 键的 level-1 `Meta_L` 归进 super_mask，
                // 于是按 Alt 同时上报 Alt+Super。
                let Some(level0) = reply.keysyms.get(base).copied() else { continue };
                let (is_control, is_alt, is_super, is_shift) = match level0 {
                    keymap::keysym::CONTROL_L | keymap::keysym::CONTROL_R => (true, false, false, false),
                    keymap::keysym::ALT_L | keymap::keysym::ALT_R => (false, true, false, false),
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
        Ok(Self {
            vk_by_keycode,
            keycode_by_vk,
            min_keycode: min,
            control_mask: masks[2],
            alt_mask: masks[3],
            super_mask: masks[6],
            shift_mask: masks[0],
        })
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
}

impl X11Client {
    pub fn connect() -> Result<Self, String> {
        let conn = RustConnection::connect(None).map_err(|e| format!("X11 connect: {e:?}"))?.0;
        let root = conn.setup().roots[0].root;
        let keymap = X11Keymap::load(&conn)?;
        Ok(Self { conn, keymap, root })
    }

    pub fn root(&self) -> u32 {
        self.root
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
        let mut ok = true;
        for mask in lock_variant_masks(modifiers) {
            let cookie = self.conn.xinput_xi_passive_grab_device(
                x11rb::CURRENT_TIME,
                self.root,
                x11rb::NONE as u32,
                keycode as u32,
                XI_MASTER_KEYBOARD,
                GrabType::KEYCODE,
                if sync_grab { GrabMode22::SYNC } else { GrabMode22::ASYNC },
                XprotoGrabMode::ASYNC,
                GrabOwner::from(false), // owner_events=false：我们窗口里的按键交给 WebView
                &[grab_key_event_mask()],
                &[mask],
            );
            match cookie.ok().and_then(|c| c.reply().ok()) {
                Some(info) => {
                    for status in &info.modifiers {
                        if status.status != xproto::GrabStatus::SUCCESS {
                            ok = false;
                        }
                    }
                }
                None => {
                    crate::commands::system::write_log_line(&format!(
                        "[x11-hook] grab_key vk=0x{vk:X} mask=0x{mask:X} failed"
                    ));
                    ok = false;
                }
            }
        }
        ok
    }

    /// 抓鼠标按键（VK 0x04/0x05/0x06 → X button 2/8/9）。
    pub fn grab_button(&self, vk: u32, sync_grab: bool) -> bool {
        let Some(button) = button_for_mouse_vk(vk) else {
            return true;
        };
        let cookie = self.conn.xinput_xi_passive_grab_device(
            x11rb::CURRENT_TIME,
            self.root,
            x11rb::NONE as u32,
            button as u32,
            XI_MASTER_POINTER,
            GrabType::BUTTON,
            if sync_grab { GrabMode22::SYNC } else { GrabMode22::ASYNC },
            XprotoGrabMode::ASYNC,
            GrabOwner::from(false),
            &[grab_button_event_mask()],
            &[0],
        );
        match cookie.ok().and_then(|c| c.reply().ok()) {
            Some(info) => info.modifiers.iter().all(|s| s.status == xproto::GrabStatus::SUCCESS),
            None => {
                crate::commands::system::write_log_line(&format!(
                    "[x11-hook] grab_button vk=0x{vk:X} failed"
                ));
                false
            }
        }
    }

    pub fn ungrab_key(&self, vk: u32, modifiers: u32) {
        if let Some(keycode) = self.keymap.keycode_for_vk(vk) {
            for mask in lock_variant_masks(modifiers) {
                let _ = self.conn.xinput_xi_passive_ungrab_device(
                    self.root,
                    keycode as u32,
                    XI_MASTER_KEYBOARD,
                    GrabType::KEYCODE,
                    &[mask],
                );
            }
            // ungrab 没有 reply，请求会留在 x11rb 写缓冲里；poll_for_event()
            // 不会自动刷新，不 flush 的话抓取迟迟不解除。
            let _ = self.conn.flush();
        }
    }

    pub fn ungrab_button(&self, vk: u32) {
        if let Some(button) = button_for_mouse_vk(vk) {
            let _ = self.conn.xinput_xi_passive_ungrab_device(
                self.root,
                button as u32,
                XI_MASTER_POINTER,
                GrabType::BUTTON,
                &[0],
            );
            let _ = self.conn.flush();
        }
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
            .xinput_xi_allow_events(x11rb::CURRENT_TIME, XI_MASTER_KEYBOARD, mode, 0, self.root);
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
            .xinput_xi_allow_events(x11rb::CURRENT_TIME, XI_MASTER_POINTER, mode, 0, self.root);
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
            .xinput_xi_query_pointer(self.root, XI_MASTER_POINTER)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|reply| reply.buttons)
            .unwrap_or_default()
    }

    /// 鼠标光标当前位置（root 坐标）。
    pub fn pointer_position(&self) -> Option<(i32, i32)> {
        let reply = self
            .conn
            .xinput_xi_query_pointer(self.root, XI_MASTER_POINTER)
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

/// XGrabKey 的经典处理：把 CapsLock/NumLock 组合也算进来，否则大写锁定打开时抓不到键。
fn lock_variant_masks(mask: u32) -> Vec<u32> {
    let lock = u32::from(ModMask::LOCK);
    let num = u32::from(ModMask::M2);
    vec![mask, mask | lock, mask | num, mask | lock | num]
}

/// 抓取用的修饰位与实际按下的修饰位是否等价（忽略 CapsLock/NumLock 这类锁定位）。
///
/// 用来判断「这次按键会不会命中 passive grab」：命中则由设备事件驱动状态机，
/// 没命中（如带额外修饰键、或锁定键状态不同）就必须继续走 raw 事件。
pub fn grab_mask_matches(grab_mask: u32, pressed_mask: u32) -> bool {
    // LockMask = 1<<1，Mod2Mask = 1<<4（NumLock）；ModMask 的 From 不是 const fn。
    const LOCK_BITS: u32 = (1 << 1) | (1 << 4);
    (grab_mask & !LOCK_BITS) == (pressed_mask & !LOCK_BITS)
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
    use super::grab_mask_matches;

    /// raw 事件让位给设备事件的判据：只看真实修饰键，锁定位（CapsLock/NumLock）不算。
    #[test]
    fn grab_mask_match_ignores_lock_bits() {
        const SHIFT: u32 = 1 << 0;
        const LOCK: u32 = 1 << 1;
        const CONTROL: u32 = 1 << 2;
        const MOD2: u32 = 1 << 4;

        // 无修饰抓取：裸按命中；带 CapsLock/NumLock 仍命中
        assert!(grab_mask_matches(0, 0));
        assert!(grab_mask_matches(0, LOCK));
        assert!(grab_mask_matches(0, LOCK | MOD2));
        // 带真实修饰键不命中——Ctrl+Esc 必须继续走 raw，否则按键会彻底消失
        assert!(!grab_mask_matches(0, CONTROL));
        assert!(!grab_mask_matches(0, SHIFT));

        // Ctrl+K 的抓取：Ctrl 按下命中，Ctrl+Shift 不命中
        assert!(grab_mask_matches(CONTROL, CONTROL));
        assert!(grab_mask_matches(CONTROL, CONTROL | LOCK));
        assert!(!grab_mask_matches(CONTROL, CONTROL | SHIFT));
        assert!(!grab_mask_matches(CONTROL, 0));
    }
}
