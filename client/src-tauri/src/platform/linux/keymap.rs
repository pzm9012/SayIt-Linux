//! X11 KeySym / evdev 键码 → 统一 Windows VK 键 ID 的映射。
//!
//! Linux 键盘事件源（X11 XInput2 / evdev）把平台键码翻译成 mod.rs 状态机用的
//! Windows VK 常量（如 ControlRight = 0xA3），语义与 `SINGLE_KEY_TABLE` 一致。
//!
//! X11 的 keycode 是动态的（随布局变化），必须运行时经 `get_keyboard_mapping`
//! 建立 keycode → keysym → VK 的映射；keysym → VK 用下面的静态表。
//!
//! ⚠️ 映射按键位字符（keysym）而不是物理位置：QWERTY 布局下与 Windows/DOM 语义
//! 一致；AZERTY 等布局下「KeyD」这类按位置描述的绑定会指到字符 Ð 所在键。
//! 首版按字符映射够用，后续如需严格物理位置可引入 XKB。

/// keysym → VK。返回 None 表示没有对应键（如模式切换键）。
pub fn vk_for_keysym(keysym: u32) -> Option<u32> {
    use keysym::*;

    // F1–F24：0xffbe 起（F13 从 0xffca 起，连续）
    if (F1..=F24).contains(&keysym) {
        return Some(0x70 + (keysym - F1));
    }
    // 字母 a–z → 'A'–'Z'；数字 0–9 原值
    if (0x61..=0x7a).contains(&keysym) {
        return Some(keysym - 0x20);
    }
    if (0x30..=0x39).contains(&keysym) {
        return Some(keysym);
    }
    // 大写字母 KeySym：X 的 level 0 通常是 a–z，但部分布局/服务器（CapsLock 状态、
    // 自定义 keymap）会在 level 0 直接给出大写，缺了它这些键整个映射不上。
    if (0x41..=0x5a).contains(&keysym) {
        return Some(keysym);
    }

    Some(match keysym {
        // 修饰键
        SHIFT_L => 0xA0, SHIFT_R => 0xA1, CONTROL_L => 0xA2, CONTROL_R => 0xA3,
        // ISO_Level3_Shift 在 de/fr 等布局上是右 Alt 的 level-0 keysym（AltGr），
        // 不映射的话这些布局下用户绑不上、也触发不了右 Alt 免提键。
        ALT_L => 0xA4, ALT_R | ISO_LEVEL3_SHIFT => 0xA5,
        SUPER_L | META_L => 0x5B, SUPER_R | META_R => 0x5C,
        // 浏览器后退/前进（鼠标侧键、多媒体键盘上的专用键）。
        XF86_BACK => 0xA6, XF86_FORWARD => 0xA7,
        CAPS_LOCK => 0x14, NUM_LOCK => 0x90, SCROLL_LOCK => 0x91,
        // 控制区
        ESCAPE => 0x1B, TAB => 0x09, BACKSPACE => 0x08, RETURN | KP_ENTER => 0x0D,
        SPACE => 0x20, MENU => 0x5D, PAUSE => 0x13, PRINT => 0x2C,
        INSERT => 0x2D, DELETE => 0x2E, HOME => 0x24, END => 0x23,
        PAGE_UP => 0x21, PAGE_DOWN => 0x22, LEFT => 0x25, UP => 0x26,
        RIGHT => 0x27, DOWN => 0x28,
        // 小键盘
        KP_0 | KP_1 | KP_2 | KP_3 | KP_4 | KP_5 | KP_6 | KP_7 | KP_8 | KP_9 => {
            0x60 + (keysym - KP_0)
        }
        KP_MULTIPLY => 0x6A, KP_ADD => 0x6B, KP_SUBTRACT => 0x6D,
        KP_DECIMAL => 0x6E, KP_DIVIDE => 0x6F,
        // US 布局标点（其它布局下这些 keysym 不在 level 0，不影响主键位）
        GRAVE => 0xC0, MINUS => 0xBD, EQUAL => 0xBB, BRACKET_LEFT => 0xDB,
        BRACKET_RIGHT => 0xDD, BACKSLASH => 0xDC, SEMICOLON => 0xBA,
        APOSTROPHE => 0xDE, COMMA => 0xBC, PERIOD => 0xBE, SLASH => 0xBF,
        _ => return None,
    })
}

/// evdev keycode → VK 的静态表（对照 /usr/include/linux/input-event-codes.h）。
/// 只覆盖 SayIt 可能绑定的键；媒体键 / 电源键 / 日文 IME 键一律 None。
/// ⚠️ 值以内核头文件为准：F11=87、F12=88、F13..F24=183..194、
/// LEFTMETA=125、RIGHTMETA=126、鼠标键 BTN_*=0x110..（十进制 272..）。
/// QWERTY 物理行的 evdev keycode(16..=25) → Windows VK。
/// 顺序不能反：evdev 是 Q W E R T Y U I O P，VK 是字母序号。
const ROW_QWERTY: [u32; 10] = [0x51, 0x57, 0x45, 0x52, 0x54, 0x59, 0x55, 0x49, 0x4F, 0x50];
/// A S D F G H J K L
const ROW_HOME: [u32; 9] = [0x41, 0x53, 0x44, 0x46, 0x47, 0x48, 0x4A, 0x4B, 0x4C];
/// Z X C V B N M
const ROW_BOTTOM: [u32; 7] = [0x5A, 0x58, 0x43, 0x56, 0x42, 0x4E, 0x4D];

#[allow(dead_code)]
pub fn vk_for_evdev(code: u16) -> Option<u32> {
    Some(match code {
        1 => 0x1B,                            // KEY_ESC
        2..=10 => 0x30 + (code as u32 - 1),   // 1..9
        11 => 0x30,                           // KEY_0
        12 => 0xBD,                           // KEY_MINUS
        13 => 0xBB,                           // KEY_EQUAL
        14 => 0x08,                           // KEY_BACKSPACE
        15 => 0x09,                           // KEY_TAB
        // ⚠️ 字母必须查表，不能线性偏移：VK 按字母表序（A=0x41…Z=0x5A），
        // 而 evdev keycode 按键盘物理行序（QWERTYUIOP / ASDFGHJKL / ZXCVBNM）。
        // 线性偏移会让 KEY_W 得到 'R'、KEY_X 得到 MetaLeft。
        16..=25 => ROW_QWERTY[(code - 16) as usize], // Q W E R T Y U I O P
        26 => 0xDB,                           // KEY_LEFTBRACE
        27 => 0xDD,                           // KEY_RIGHTBRACE
        28 => 0x0D,                           // KEY_ENTER
        29 => 0xA2,                           // KEY_LEFTCTRL
        30..=38 => ROW_HOME[(code - 30) as usize], // A S D F G H J K L
        39 => 0xBA,                           // KEY_SEMICOLON
        40 => 0xDE,                           // KEY_APOSTROPHE
        41 => 0xC0,                           // KEY_GRAVE
        42 => 0xA0,                           // KEY_LEFTSHIFT
        43 => 0xDC,                           // KEY_BACKSLASH
        44..=50 => ROW_BOTTOM[(code - 44) as usize], // Z X C V B N M
        51 => 0xBC,                           // KEY_COMMA
        52 => 0xBE,                           // KEY_DOT
        53 => 0xBF,                           // KEY_SLASH
        54 => 0xA1,                           // KEY_RIGHTSHIFT
        55 => 0x6A,                           // KEY_KPASTERISK
        56 => 0xA4,                           // KEY_LEFTALT
        57 => 0x20,                           // KEY_SPACE
        58 => 0x14,                           // KEY_CAPSLOCK
        59..=68 => 0x70 + (code as u32 - 59), // F1..F10
        69 => 0x90,                           // KEY_NUMLOCK
        70 => 0x91,                           // KEY_SCROLLLOCK
        // 小键盘：71..83 依次为 KP7 KP8 KP9 KP- KP4 KP5 KP6 KP+ KP1 KP2 KP3 KP0 KP.
        71 => 0x67, 72 => 0x68, 73 => 0x69, 74 => 0x6D,
        75 => 0x64, 76 => 0x65, 77 => 0x66, 78 => 0x6B,
        79 => 0x61, 80 => 0x62, 81 => 0x63, 82 => 0x60, 83 => 0x6E,
        86 => 0xE2,                           // KEY_102ND（ISO 反斜杠键，VK_OEM_102；85 是 ZENKAKUHANKAKU）
        87 => 0x7A, 88 => 0x7B,               // F11, F12
        96 => 0x0D,                           // KEY_KPENTER
        97 => 0xA3,                           // KEY_RIGHTCTRL
        98 => 0x6F,                           // KEY_KPSLASH
        100 => 0xA5,                          // KEY_RIGHTALT
        102 => 0x24, 103 => 0x26, 104 => 0x21, 105 => 0x25, // Home Up PgUp Left
        106 => 0x27, 107 => 0x23, 108 => 0x28, 109 => 0x22, // Right End Down PgDn
        110 => 0x2D, 111 => 0x2E,             // KEY_INSERT, KEY_DELETE
        119 => 0x13,                          // KEY_PAUSE
        125 => 0x5B, 126 => 0x5C,             // KEY_LEFTMETA, KEY_RIGHTMETA
        127 => 0x5D, 139 => 0x5D,             // KEY_COMPOSE / KEY_MENU（菜单键）
        158 => 0xA6, 159 => 0xA7,             // KEY_BACK, KEY_FORWARD（改键鼠标常用）
        183..=194 => 0x7C + (code as u32 - 183), // F13..F24
        // 鼠标按键（BTN_*，与 SINGLE_KEY_TABLE 的 MButton/XButton1/2 对齐）
        274 => 0x04,                          // BTN_MIDDLE
        275 => 0x05,                          // BTN_SIDE（后退）
        276 => 0x06,                          // BTN_EXTRA（前进）
        _ => return None,
    })
}

/// XK_* keysym 常量（只取映射表用到的）。值与 keysymdef.h 一致。
pub mod keysym {
    pub const SHIFT_L: u32 = 0xffe1;
    pub const SHIFT_R: u32 = 0xffe2;
    pub const CONTROL_L: u32 = 0xffe3;
    pub const CONTROL_R: u32 = 0xffe4;
    pub const CAPS_LOCK: u32 = 0xffe5;
    pub const META_L: u32 = 0xffe7;
    pub const META_R: u32 = 0xffe8;
    pub const ALT_L: u32 = 0xffe9;
    pub const ALT_R: u32 = 0xffea;
    pub const SUPER_L: u32 = 0xffeb;
    pub const SUPER_R: u32 = 0xffec;
    pub const NUM_LOCK: u32 = 0xff7f;
    pub const ESCAPE: u32 = 0xff1b;
    pub const TAB: u32 = 0xff09;
    pub const BACKSPACE: u32 = 0xff08;
    pub const RETURN: u32 = 0xff0d;
    pub const KP_ENTER: u32 = 0xff8d;
    pub const SPACE: u32 = 0x20;
    pub const MENU: u32 = 0xff67;
    pub const PAUSE: u32 = 0xff13;
    pub const PRINT: u32 = 0xff61;
    pub const SCROLL_LOCK: u32 = 0xff14;
    pub const INSERT: u32 = 0xff63;
    pub const DELETE: u32 = 0xffff;
    pub const HOME: u32 = 0xff50;
    pub const END: u32 = 0xff57;
    pub const PAGE_UP: u32 = 0xff55;
    pub const PAGE_DOWN: u32 = 0xff56;
    pub const LEFT: u32 = 0xff51;
    pub const UP: u32 = 0xff52;
    pub const RIGHT: u32 = 0xff53;
    pub const DOWN: u32 = 0xff54;
    pub const KP_0: u32 = 0xffb0;
    pub const KP_1: u32 = 0xffb1;
    pub const KP_2: u32 = 0xffb2;
    pub const KP_3: u32 = 0xffb3;
    pub const KP_4: u32 = 0xffb4;
    pub const KP_5: u32 = 0xffb5;
    pub const KP_6: u32 = 0xffb6;
    pub const KP_7: u32 = 0xffb7;
    pub const KP_8: u32 = 0xffb8;
    pub const KP_9: u32 = 0xffb9;
    pub const KP_MULTIPLY: u32 = 0xffaa;
    pub const KP_ADD: u32 = 0xffab;
    pub const KP_SUBTRACT: u32 = 0xffad;
    pub const KP_DECIMAL: u32 = 0xffae;
    pub const KP_DIVIDE: u32 = 0xffaf;
    pub const F1: u32 = 0xffbe;
    pub const F24: u32 = 0xffd5;
    pub const GRAVE: u32 = 0x60;
    pub const MINUS: u32 = 0x2d;
    pub const EQUAL: u32 = 0x3d;
    pub const BRACKET_LEFT: u32 = 0x5b;
    pub const BRACKET_RIGHT: u32 = 0x5d;
    pub const BACKSLASH: u32 = 0x5c;
    pub const SEMICOLON: u32 = 0x3b;
    pub const APOSTROPHE: u32 = 0x27;
    pub const COMMA: u32 = 0x2c;
    pub const PERIOD: u32 = 0x2e;
    pub const SLASH: u32 = 0x2f;
    /// AltGr（很多欧洲布局的右 Alt 在 level 0 上是这个 keysym）。
    pub const ISO_LEVEL3_SHIFT: u32 = 0xfe03;
    /// 鼠标侧键/键盘浏览器后退键。
    pub const XF86_BACK: u32 = 0x1008_ff26;
    pub const XF86_FORWARD: u32 = 0x1008_ff27;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifiers_map_to_windows_vk() {
        assert_eq!(vk_for_keysym(keysym::CONTROL_R), Some(0xA3));
        assert_eq!(vk_for_keysym(keysym::ALT_R), Some(0xA5));
        assert_eq!(vk_for_keysym(keysym::SUPER_L), Some(0x5B));
    }

    #[test]
    fn letters_digits_fkeys() {
        assert_eq!(vk_for_keysym(0x61), Some(0x41)); // a → A
        assert_eq!(vk_for_keysym(0x33), Some(0x33)); // 3
        assert_eq!(vk_for_keysym(keysym::F1), Some(0x70));
        assert_eq!(vk_for_keysym(keysym::F24), Some(0x87));
    }
}

#[cfg(test)]
mod map_tests {
    use super::*;

    /// 字母的 evdev → VK 映射必须逐个对上 Windows VK 表。
    /// 这里直接钉住两端常量，避免有人再把「物理行序」当成「字母序」做线性偏移。
    #[test]
    fn evdev_letters_match_windows_vk() {
        // (evdev keycode, 字母, VK)
        let cases: [(u16, char, u32); 26] = [
            (16, 'Q', 0x51), (17, 'W', 0x57), (18, 'E', 0x45), (19, 'R', 0x52),
            (20, 'T', 0x54), (21, 'Y', 0x59), (22, 'U', 0x55), (23, 'I', 0x49),
            (24, 'O', 0x4F), (25, 'P', 0x50),
            (30, 'A', 0x41), (31, 'S', 0x53), (32, 'D', 0x44), (33, 'F', 0x46),
            (34, 'G', 0x47), (35, 'H', 0x48), (36, 'J', 0x4A), (37, 'K', 0x4B),
            (38, 'L', 0x4C),
            (44, 'Z', 0x5A), (45, 'X', 0x58), (46, 'C', 0x43), (47, 'V', 0x56),
            (48, 'B', 0x42), (49, 'N', 0x4E), (50, 'M', 0x4D),
        ];
        for (code, letter, vk) in cases {
            assert_eq!(
                vk_for_evdev(code),
                Some(vk),
                "evdev {code} 应映射到 {letter} (VK {vk:#04X})"
            );
        }
    }

    /// 字母键不能落到 Meta 键上（历史上 KEY_X/KEY_C 曾被映射成 VK_LWIN/VK_RWIN）。
    #[test]
    fn evdev_letters_never_map_to_meta() {
        for code in 16..=25u16 {
            assert_ne!(vk_for_evdev(code), Some(0x5B));
            assert_ne!(vk_for_evdev(code), Some(0x5C));
        }
        for code in 30..=38u16 {
            assert_ne!(vk_for_evdev(code), Some(0x5B));
            assert_ne!(vk_for_evdev(code), Some(0x5C));
        }
        for code in 44..=50u16 {
            assert_ne!(vk_for_evdev(code), Some(0x5B));
            assert_ne!(vk_for_evdev(code), Some(0x5C));
        }
    }

    #[test]
    fn num_lock_uses_windows_vk() {
        // VK_NUMLOCK = 0x90；0x8F 是 VK_OEM_102 的邻居，属于常见笔误。
        assert_eq!(vk_for_evdev(69), Some(0x90));
        assert_eq!(vk_for_keysym(keysym::NUM_LOCK), Some(0x90));
    }

    #[test]
    fn iso_102nd_key_is_keycode_86() {
        // KEY_102ND = 86；85 是 KEY_ZENKAKUHANKAKU（日文键盘专用）。
        assert_eq!(vk_for_evdev(86), Some(0xE2));
    }
}
