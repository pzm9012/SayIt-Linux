//! 系统音频集成：PipeWire (`wpctl`) / PulseAudio (`pactl`)。
//!
//! 音频采集本身在前端 WebView（WebKitGTK → GStreamer → PipeWire）完成，Rust 侧只负责：
//! - 录音期间静音默认输出、结束后恢复（`wpctl` 优先，`pactl` 回落）；
//! - 枚举采集端点与查询麦克风静音状态（解析 `pactl -f json list sources`，PipeWire ≥ 0.3.56
//!   的 pulse 兼容层支持 JSON 输出；工具不可用时返回空表，前端退回「跟随系统默认」）。

/// 保存的「静音前的原始状态」。
///
/// `sink` 记录当时的默认输出设备名：录音期间用户切了默认输出的话，
/// `@DEFAULT_AUDIO_SINK@` 已经不是被我们静音的那台，恢复就会静错设备。
#[derive(Debug, Clone)]
pub struct SavedOutputState {
    pub muted: bool,
    pub sink: Option<String>,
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

/// 子进程上限：wpctl/pactl 卡住（PipeWire 半死、D-Bus 超时）时不能把调用方拖死，
/// 尤其是 `run_status` 会被录音起停路径同步调用。
const SUBPROCESS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// 等子进程结束，超时即 kill。返回 None 表示超时或等待失败。
fn wait_with_timeout(child: &mut std::process::Child) -> Option<std::process::ExitStatus> {
    let deadline = std::time::Instant::now() + SUBPROCESS_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(_) => return None,
        }
    }
}

/// 运行外部命令，只看退出码。设置类命令（wpctl set-mute / pactl set-sink-mute）
/// 成功时 **stdout 恒为空**，用 `run()` 会把成功误判成失败——那会让调用方
/// 以为静音没生效而不写入「原状态」，于是录音结束后扬声器永远停在静音。
fn run_status(program: &str, args: &[&str]) -> bool {
    let Ok(mut child) = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return false;
    };
    wait_with_timeout(&mut child).is_some_and(|status| status.success())
}

/// 运行外部命令并取 stdout（成功且非空）。
fn run(program: &str, args: &[&str]) -> Option<String> {
    run_with_locale(program, args, false)
}

/// 以 C locale 运行：`wpctl get-volume` / `pactl get-sink-mute` 的输出是本地化的
/// （中文 `静音：是`、`Volume: 0.65 [已静音]`），而解析用的是 `contains("yes")` /
/// `contains("muted")`——非英文环境下恒判「未静音」，录音结束就把用户原本静音的
/// 扬声器强行开声。采集源枚举（`pactl -f json list sources`）保留原 locale，
/// 因为 WebKitGTK 报给前端的设备标签就是本地化描述。
fn run_c_locale(program: &str, args: &[&str]) -> Option<String> {
    run_with_locale(program, args, true)
}

fn run_with_locale(program: &str, args: &[&str], c_locale: bool) -> Option<String> {
    use std::io::Read;

    let mut command = std::process::Command::new(program);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    if c_locale {
        command.env("LC_ALL", "C");
    }
    let mut child = command.spawn().ok()?;
    // 先把 stdout 交给独立线程读：设备多时 `pactl -f json list sources` 可能超过
    // 管道缓冲区，先 wait 后读会死锁。
    let stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut stdout = stdout;
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let status = wait_with_timeout(&mut child)?;
    if !status.success() {
        return None;
    }
    let bytes = reader.join().ok()?;
    let text = String::from_utf8_lossy(&bytes).trim().to_string();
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
    let out = run_c_locale("wpctl", &["get-volume", "@DEFAULT_AUDIO_SINK@"])?;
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
    let out = run_c_locale("pactl", &["get-sink-mute", "@DEFAULT_SINK@"])?;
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

/// 默认输出设备的节点名（恢复时按名字找，避免中途切默认设备后静错对象）。
fn default_sink_name() -> Option<String> {
    run("pactl", &["get-default-sink"])
}

/// 按名字设置某个 sink 的静音（pactl 的兼容层在 PipeWire 上一直可用）。
fn pactl_set_named_sink_mute(name: &str, muted: bool) -> Result<(), String> {
    let value = if muted { "1" } else { "0" };
    if run_status("pactl", &["set-sink-mute", name, value]) {
        Ok(())
    } else {
        Err(format!("pactl set-sink-mute {name} failed"))
    }
}

/// 记录当前默认输出静音状态并将其静音（原本就静音时不做任何设置）。
pub fn mute_default_output() -> Result<SavedOutputState, String> {
    let muted = get_output_muted()?;
    let sink = default_sink_name();
    if !muted {
        set_output_mute(true)?;
    }
    Ok(SavedOutputState { muted, sink })
}

/// 恢复到 `mute_default_output` 记录的状态。
pub fn restore_output(state: &SavedOutputState) -> bool {
    // 原本就是静音的：我们全程没动过它，不需要（也不应该）再发一次 set-mute。
    if state.muted {
        return true;
    }
    // 优先按录音开始时记住的 sink 名恢复；设备被移除时回落到「当前默认输出」。
    if let Some(name) = state.sink.as_deref() {
        if pactl_set_named_sink_mute(name, false).is_ok() {
            return true;
        }
    }
    set_output_mute(false).is_ok()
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
