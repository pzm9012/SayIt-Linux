//! 系统音频集成：PipeWire (`wpctl`) / PulseAudio (`pactl`)。
//!
//! 音频采集本身在前端 WebView（WebKitGTK → GStreamer → PipeWire）完成，Rust 侧只负责：
//! - 录音期间静音默认输出、结束后恢复（`wpctl` 优先，`pactl` 回落）；
//! - 枚举采集端点与查询麦克风静音状态（解析 `pactl -f json list sources`，PipeWire ≥ 0.3.56
//!   的 pulse 兼容层支持 JSON 输出；工具不可用时返回空表，前端退回「跟随系统默认」）。

/// 保存的「静音前的原始状态」（默认输出设备是否静音）。
#[derive(Debug, Clone, Copy)]
pub struct SavedOutputState {
    pub muted: bool,
}

/// 一个处于启用状态的采集源（已过滤 `.monitor` 环回）。
///
/// `name` 是 PipeWire/PulseAudio 的节点名（如 `alsa_input.pci-0000_00_1f.3.analog-stereo`），
/// `description` 是本地化描述（如「内置音频 模拟立体声」）——WebKitGTK 的
/// `MediaDeviceInfo.label` 报的就是它，commands/audio_mute.rs 按 description 对应前端设备。
/// `bus` 来自 `device.bus` 属性（usb / pci / bluetooth …）；拿不到时为空串，视为虚拟设备。
#[derive(Debug, Clone)]
pub struct CaptureSource {
    pub name: String,
    pub description: String,
    pub bus: String,
}

/// 运行外部命令，只看退出码。设置类命令（wpctl set-mute / pactl set-sink-mute）
/// 成功时 **stdout 恒为空**，用 `run()` 会把成功误判成失败——那会让调用方
/// 以为静音没生效而不写入「原状态」，于是录音结束后扬声器永远停在静音。
fn run_status(program: &str, args: &[&str]) -> bool {
    std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// 运行外部命令并取 stdout（成功且非空）。
fn run(program: &str, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

// ─────────────────────────────────────────────────────────────────────────
// 默认输出静音：wpctl 优先，pactl 回落
// ─────────────────────────────────────────────────────────────────────────

fn wpctl_get_muted() -> Option<bool> {
    // 输出形如 "Volume: 0.65" 或 "Volume: 0.65 [MUTED]"
    let out = run("wpctl", &["get-volume", "@DEFAULT_AUDIO_SINK@"])?;
    Some(out.to_lowercase().contains("muted"))
}

fn wpctl_set_mute(muted: bool) -> Result<(), String> {
    let value = if muted { "1" } else { "0" };
    if run_status("wpctl", &["set-mute", "@DEFAULT_AUDIO_SINK@", value]) {
        Ok(())
    } else {
        Err("wpctl set-mute failed".to_string())
    }
}

fn pactl_get_muted() -> Option<bool> {
    // 输出形如 "Mute: yes" / "Mute: no"
    let out = run("pactl", &["get-sink-mute", "@DEFAULT_SINK@"])?;
    Some(out.to_lowercase().contains("yes"))
}

fn pactl_set_mute(muted: bool) -> Result<(), String> {
    let value = if muted { "1" } else { "0" };
    if run_status("pactl", &["set-sink-mute", "@DEFAULT_SINK@", value]) {
        Ok(())
    } else {
        Err("pactl set-sink-mute failed".to_string())
    }
}

/// 读取当前默认输出设备的静音状态。
fn get_output_muted() -> Result<bool, String> {
    wpctl_get_muted()
        .or_else(pactl_get_muted)
        .ok_or_else(|| "wpctl/pactl 均不可用，无法读取输出静音状态".to_string())
}

/// 设置默认输出设备静音。
fn set_output_mute(muted: bool) -> Result<(), String> {
    if wpctl_set_mute(muted).is_ok() {
        return Ok(());
    }
    pactl_set_mute(muted)
}

/// 记录当前默认输出静音状态并将其静音（原本就静音时不做任何设置）。
pub fn mute_default_output() -> Result<SavedOutputState, String> {
    let muted = get_output_muted()?;
    if !muted {
        set_output_mute(true)?;
    }
    Ok(SavedOutputState { muted })
}

/// 恢复到 `mute_default_output` 记录的状态（用户原本静音则保持静音）。
pub fn restore_output(state: SavedOutputState) -> bool {
    set_output_mute(state.muted).is_ok()
}

// ─────────────────────────────────────────────────────────────────────────
// 采集源枚举与静音查询：pactl -f json
// ─────────────────────────────────────────────────────────────────────────

/// `pactl -f json list sources` 的单条记录（只取用到的字段）。
#[derive(serde::Deserialize)]
struct PactlSource {
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    mute: Option<bool>,
    #[serde(default)]
    properties: serde_json::Value,
}

impl PactlSource {
    fn bus(&self) -> String {
        self.properties
            .get("device.bus")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    }

    /// `.monitor` 环回源（扬声器回采）对录音无意义，一律过滤。
    fn is_monitor(&self) -> bool {
        self.name.ends_with(".monitor")
            || self
                .properties
                .get("device.class")
                .and_then(|v| v.as_str())
                .is_some_and(|c| c == "monitor")
    }
}

fn pactl_sources_json() -> Option<Vec<PactlSource>> {
    let out = run("pactl", &["-f", "json", "list", "sources"])?;
    serde_json::from_str(&out).ok()
}

/// 默认采集源的节点名（`pactl -f json info` 的 `default_source` 字段）。
pub fn default_capture_source() -> Option<String> {
    let out = run("pactl", &["-f", "json", "info"])?;
    let value: serde_json::Value = serde_json::from_str(&out).ok()?;
    value
        .get("default_source")
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

/// 枚举真实采集源（已过滤 monitor）。工具不可用或 JSON 解析失败时返回空表。
pub fn capture_sources() -> Vec<CaptureSource> {
    pactl_sources_json()
        .unwrap_or_default()
        .into_iter()
        .filter(|s| !s.is_monitor())
        .map(|s| CaptureSource {
            bus: s.bus(),
            name: s.name,
            description: s.description,
        })
        .collect()
}

/// 按名字唯一匹配采集源并读静音状态；同名多个时返回 None（宁可回退也不猜）。
fn find_unique_source_mute(description: &str) -> Option<bool> {
    let sources = pactl_sources_json()?;
    let mut matched = sources.iter().filter(|s| {
        !s.is_monitor()
            && normalize(s.description.trim()) == normalize(description.trim())
    });
    let first = matched.next()?;
    if matched.next().is_some() {
        return None;
    }
    first.mute
}

/// 与 commands/audio_mute.rs 的 normalize_mic_label 保持一致的轻量规范化。
fn normalize(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// 查询采集设备静音状态：`label` 是前端 MediaStreamTrack.label（= PipeWire 节点描述）；
/// 空则查默认采集源。返回 None 表示无法可靠定位。
pub fn query_mic_mute_raw(label: Option<&str>) -> Option<bool> {
    match label.map(str::trim).filter(|s| !s.is_empty()) {
        Some(target) => find_unique_source_mute(target),
        None => {
            let default_name = default_capture_source()?;
            pactl_sources_json()?.into_iter().find(|s| s.name == default_name).and_then(|s| s.mute)
        }
    }
}
