//! Linux 原生麦克风采集：直接通过 PipeWire/PulseAudio（`parec` 优先，`pw-record` 回落）
//! 读取 16 kHz 单声道 s16le PCM 流，绕开 WebKitGTK 的 `getUserMedia` / `enumerateDevices`。
//!
//! 解决两个 WebKitGTK 根因问题：
//! 1. 主窗口关闭隐藏到托盘（`window.hide()`）后，WebKitGTK 会挂起隐藏页面的 `UserMediaRequest`，
//!    导致全局快捷键触发录音后卡死在 `getUserMedia()`，直到主窗口重新显示才解冻。
//! 2. WebKitGTK 2.54 的 `PipeWireCaptureDeviceManager` 在枚举/打开媒体设备时会主动调用
//!    `org.freedesktop.portal.Camera`（`AccessCamera`），导致纯语音应用弹出摄像头权限申请。

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use once_cell::sync::Lazy;
use serde::Serialize;

use super::audio::{capture_sources, default_capture_source, CaptureSource};

/// 16 kHz 单声道 s16le：每 20 ms = 320 采样 = 640 字节。
const CHUNK_BYTES: usize = 640;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeMicEndpoint {
    pub device_id: String,
    pub group_id: String,
    pub label: String,
    pub is_default: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeCaptureStarted {
    pub device_id: String,
    pub group_id: String,
    pub label: String,
    pub devices: Vec<NativeMicEndpoint>,
    pub backend: String,
}

struct ActiveCapture {
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    reader: Option<JoinHandle<()>>,
    /// 读线程退出时发一个消息。`stop()` 用它做**有超时的**等待：读线程可能卡在
    /// `Channel::send` 上（webview 忙 / 已销毁），直接 `join()` 会把 IPC 命令线程
    /// 一起拖住，`stop_native_capture` 的 invoke 也就永远不返回。
    done: Option<std::sync::mpsc::Receiver<()>>,
}

static ACTIVE_CAPTURE: Lazy<Mutex<Option<ActiveCapture>>> = Lazy::new(|| Mutex::new(None));

fn is_pseudo_device_id(id: &str) -> bool {
    let trimmed = id.trim().to_ascii_lowercase();
    trimmed.is_empty() || trimmed == "default" || trimmed == "communications"
}

fn build_endpoints(sources: &[CaptureSource], default_name: Option<&str>) -> Vec<NativeMicEndpoint> {
    sources
        .iter()
        .map(|s| NativeMicEndpoint {
            device_id: s.name.clone(),
            group_id: s.name.clone(),
            label: s.description.clone(),
            is_default: default_name == Some(s.name.as_str()),
        })
        .collect()
}

/// 枚举当前 PipeWire/PulseAudio 真实采集源（已过滤 `.monitor`）。
pub fn list_microphones() -> Vec<NativeMicEndpoint> {
    let sources = capture_sources();
    let default_name = default_capture_source();
    build_endpoints(&sources, default_name.as_deref())
}

fn spawn_capture_process(target_source: Option<&str>) -> Result<(Child, &'static str), String> {
    // 优先 parec（pipewire-pulse 与 PulseAudio 通用，支持显式 --latency-msec=20）
    let mut parec = Command::new("parec");
    parec
        .args([
            "--raw",
            "--format=s16le",
            "--rate=16000",
            "--channels=1",
            "--latency-msec=20",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(dev) = target_source {
        parec.arg(format!("--device={dev}"));
    }

    match parec.spawn() {
        Ok(child) => return Ok((child, "parec")),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(format!("failed to spawn parec: {err}")),
    }

    // 回落到 PipeWire 原生 pw-record
    let mut pw = Command::new("pw-record");
    pw.args([
        "--raw",
        "--format=s16",
        "--rate=16000",
        "--channels=1",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    if let Some(dev) = target_source {
        pw.arg(format!("--target={dev}"));
    }
    pw.arg("-");

    match pw.spawn() {
        Ok(child) => Ok((child, "pw-record")),
        Err(err) => Err(format!(
            "failed to spawn native audio capture (neither parec nor pw-record available): {err}"
        )),
    }
}

/// 停止当前原生采集并回收子进程与读线程。幂等可重复调用。
pub fn stop() {
    let active = {
        let mut guard = ACTIVE_CAPTURE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.take()
    };

    if let Some(mut active) = active {
        active.stop.store(true, Ordering::SeqCst);
        {
            let mut child_guard = active
                .child
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(mut child) = child_guard.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        // 最多等 600ms。子进程已被 kill，读线程通常在读到 EOF 后立刻退出；
        // 只有卡在 Channel::send 这种异常路径才会超时，此时放弃 join（丢弃句柄 =
        // detach），线程会在 send 失败或读到 EOF 后自行结束。
        let finished = match active.done.take() {
            Some(done) => done
                .recv_timeout(std::time::Duration::from_millis(600))
                .is_ok(),
            None => true,
        };
        if finished {
            if let Some(reader) = active.reader.take() {
                let _ = reader.join();
            }
        } else {
            log::warn!("[linux-audio] reader thread did not exit within 600ms; detaching");
            active.reader.take();
        }
    }
}

/// 启动原生 16 kHz 单声道 s16le PCM 采集，通过 Tauri `Channel<Response>` 持续推送原始字节。
pub fn start(
    requested_device_id: Option<&str>,
    on_chunk: tauri::ipc::Channel<tauri::ipc::Response>,
) -> Result<NativeCaptureStarted, String> {
    stop();

    let sources = capture_sources();
    let default_name = default_capture_source();
    let endpoints = build_endpoints(&sources, default_name.as_deref());

    let requested = requested_device_id
        .map(str::trim)
        .filter(|s| !is_pseudo_device_id(s));

    // 若设置里存的是旧版 WebKitGTK 遗留的哈希 deviceId 或已拔出的设备名，
    // 回退到系统默认源，避免 parec 直接因无效 --device 报错。
    let resolved_source: Option<&CaptureSource> = match requested {
        Some(req) => match sources.iter().find(|s| s.name == req) {
            Some(matched) => Some(matched),
            None => {
                crate::commands::system::write_log_line(&format!(
                    "[RUST] [linux-audio] requested device {req:?} not found in pactl sources; falling back to default"
                ));
                default_name
                    .as_deref()
                    .and_then(|def| sources.iter().find(|s| s.name == def))
            }
        },
        None => default_name
            .as_deref()
            .and_then(|def| sources.iter().find(|s| s.name == def)),
    };

    // 只有用户显式选中且匹配的设备才传 --device；跟随默认时不传参数让 PipeWire 路由到默认源。
    let explicit_target = requested.and_then(|req| {
        sources
            .iter()
            .find(|s| s.name == req)
            .map(|s| s.name.as_str())
    });

    let (mut child, backend) = spawn_capture_process(explicit_target)?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| format!("{backend} stdout pipe unavailable"))?;

    let stop_flag = Arc::new(AtomicBool::new(false));
    let child_arc = Arc::new(Mutex::new(Some(child)));

    let thread_stop = Arc::clone(&stop_flag);
    let thread_child = Arc::clone(&child_arc);

    // 首块数据信号：true = 真的收到了音频字节；false = 读线程在任何字节之前就退出了
    // （进程没起来 / 设备被占用 / 参数不支持）。两者都必须报错——否则前端看到的是
    // 「录音中但波形全 0」，最难排查的一类失败。
    let (first_tx, first_rx) = std::sync::mpsc::channel::<bool>();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();

    let reader = match std::thread::Builder::new()
        .name("linux-native-audio".to_string())
        .spawn(move || {
            let mut buf = [0u8; CHUNK_BYTES];
            let mut filled = 0usize;
            let mut announced = false;

            while !thread_stop.load(Ordering::Relaxed) {
                match stdout.read(&mut buf[filled..]) {
                    Ok(0) => break,
                    Ok(n) => {
                        filled += n;
                        if filled == CHUNK_BYTES {
                            let payload = tauri::ipc::Response::new(buf.to_vec());
                            if on_chunk.send(payload).is_err() {
                                break;
                            }
                            if !announced {
                                announced = true;
                                let _ = first_tx.send(true);
                            }
                            filled = 0;
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }

            // 刷出尾部对齐的剩余采样（若非主动停止）
            if !thread_stop.load(Ordering::Relaxed) && filled >= 2 {
                let even = filled & !1;
                let _ = on_chunk.send(tauri::ipc::Response::new(buf[..even].to_vec()));
            }

            if !announced {
                // 一个字节都没送出来就结束了：让 start() 立刻失败，不必等超时。
                let _ = first_tx.send(false);
            }

            // 线程退出时确保子进程被回收
            let mut guard = thread_child
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(mut c) = guard.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
            // 最后再报「结束」，避免 stop() 在子进程回收前就返回
            let _ = done_tx.send(());
        }) {
        Ok(handle) => handle,
        Err(error) => {
            // 读线程都没起来：先收掉子进程再报错，否则会残留一个 parec/pw-record
            let mut guard = child_arc
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(mut child) = guard.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            return Err(format!("failed to spawn audio reader thread: {error}"));
        }
    };

    {
        let mut guard = ACTIVE_CAPTURE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(ActiveCapture {
            stop: stop_flag,
            child: child_arc,
            reader: Some(reader),
            done: Some(done_rx),
        });
    }

    // 等第一块音频（正常 20–60ms 就到）。超时/提前退出都按启动失败处理——
    // 宁可让用户看到一条明确错误，也不要静默录出 0 字节。
    match first_rx.recv_timeout(std::time::Duration::from_millis(1200)) {
        Ok(true) => {}
        Ok(false) => {
            stop();
            return Err(format!(
                "{backend} exited without producing audio (device busy, PipeWire not running, or unsupported format)"
            ));
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            stop();
            return Err(format!("{backend} exited without producing audio"));
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            stop();
            return Err(format!("{backend} produced no audio within 1200ms"));
        }
    }

    let (device_id, label) = match resolved_source {
        Some(src) => (src.name.clone(), src.description.clone()),
        None => (String::new(), String::new()),
    };

    Ok(NativeCaptureStarted {
        group_id: device_id.clone(),
        device_id,
        label,
        devices: endpoints,
        backend: backend.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pseudo_device_ids_are_recognized() {
        assert!(is_pseudo_device_id(""));
        assert!(is_pseudo_device_id("  "));
        assert!(is_pseudo_device_id("default"));
        assert!(is_pseudo_device_id("Default"));
        assert!(is_pseudo_device_id("communications"));
        assert!(!is_pseudo_device_id("alsa_input.pci-0000_00_1f.3.HiFi__Mic__source"));
    }

    #[test]
    fn build_endpoints_marks_default_source() {
        let sources = vec![
            CaptureSource {
                name: "src.a".to_string(),
                description: "Mic A".to_string(),
                bus: "pci".to_string(),
            },
            CaptureSource {
                name: "src.b".to_string(),
                description: "Mic B".to_string(),
                bus: "usb".to_string(),
            },
        ];
        let endpoints = build_endpoints(&sources, Some("src.b"));
        assert_eq!(endpoints.len(), 2);
        assert!(!endpoints[0].is_default);
        assert!(endpoints[1].is_default);
        assert_eq!(endpoints[1].device_id, "src.b");
        assert_eq!(endpoints[1].label, "Mic B");
    }
}
