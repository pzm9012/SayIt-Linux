use base64::{engine::general_purpose::STANDARD, Engine};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

fn audio_dir() -> PathBuf {
    let base = dirs::data_local_dir().unwrap_or_else(|| PathBuf::from("."));
    base.join("com.sayit.app").join("audio")
}

/// id 会拼进文件名，带 `..\` 就能写到录音目录外面去。
fn check_record_id(id: &str) -> Result<(), String> {
    if crate::path_guard::is_record_id(id) {
        Ok(())
    } else {
        Err("Invalid recording id".to_string())
    }
}

/// 读、删、判存在只认录音目录里的 .wav。历史记录里的路径会被导入的备份改写，
/// 不能当成可信输入（见 backup.rs 的 rewrite_audio_path）。
fn audio_file_in_dir(file_path: &str) -> Option<PathBuf> {
    let path = PathBuf::from(file_path);
    if !crate::path_guard::has_extension(&path, &["wav"]) {
        return None;
    }
    crate::path_guard::existing_file_in_dir(&path, &audio_dir())
}

#[tauri::command]
pub fn save_audio_file(id: String, wav_base64: String) -> Result<String, String> {
    check_record_id(&id)?;
    let dir = audio_dir();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

    let bytes = STANDARD.decode(&wav_base64).map_err(|e| e.to_string())?;
    let path = dir.join(format!("{}.wav", id));
    fs::write(&path, bytes).map_err(|e| e.to_string())?;

    Ok(path.to_string_lossy().to_string())
}

/// 接收 PCM Int16 LE 原始数据（base64），在 Rust 侧编码 WAV header 并写入文件。
/// 避免前端拼 WAV + base64 编码的开销。
#[tauri::command]
pub fn save_pcm_as_wav(id: String, pcm_base64: String, sample_rate: Option<u32>) -> Result<String, String> {
    let pcm = STANDARD.decode(&pcm_base64).map_err(|e| e.to_string())?;
    write_pcm_wav(&id, &pcm, sample_rate)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavePcmMeta {
    id: String,
    sample_rate: Option<u32>,
}

/// 同 save_pcm_as_wav，但 PCM 以原始字节发过来（见 ipc_body）。录完每次都走这里。
#[tauri::command]
pub fn save_pcm_as_wav_raw(request: tauri::ipc::Request<'_>) -> Result<String, String> {
    let (meta, pcm): (SavePcmMeta, Vec<u8>) = crate::ipc_body::split_framed(&request)?;
    write_pcm_wav(&meta.id, &pcm, meta.sample_rate)
}

fn write_pcm_wav(id: &str, pcm: &[u8], sample_rate: Option<u32>) -> Result<String, String> {
    check_record_id(id)?;
    let dir = audio_dir();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

    let sr = sample_rate.unwrap_or(16000);
    let data_len = pcm.len() as u32;

    // Build 44-byte WAV header + PCM data
    let mut wav = Vec::with_capacity(44 + pcm.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());   // chunk size
    wav.extend_from_slice(&1u16.to_le_bytes());    // PCM format
    wav.extend_from_slice(&1u16.to_le_bytes());    // mono
    wav.extend_from_slice(&sr.to_le_bytes());      // sample rate
    wav.extend_from_slice(&(sr * 2).to_le_bytes()); // byte rate
    wav.extend_from_slice(&2u16.to_le_bytes());    // block align
    wav.extend_from_slice(&16u16.to_le_bytes());   // bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend_from_slice(pcm);

    let path = dir.join(format!("{}.wav", id));
    fs::write(&path, &wav).map_err(|e| e.to_string())?;

    Ok(path.to_string_lossy().to_string())
}

/// 录音文件还在不在。
///
/// 单独一个命令而不是复用 `read_audio_file`：后者会把整份 WAV 读出来再 base64
/// （五分钟录音约 13MB 的字符串），只为判断"文件存不存在"的话代价太大 ——
/// 历史列表里每条记录都要判一次。
#[tauri::command]
pub fn audio_file_exists(file_path: String) -> bool {
    audio_file_in_dir(&file_path).is_some()
}

/// 目录外的路径按"文件不在"处理，与原来文件缺失时的表现一致，界面显示"录音已不存在"。
#[tauri::command]
pub fn read_audio_file(file_path: String) -> Result<Option<String>, String> {
    let Some(path) = audio_file_in_dir(&file_path) else {
        return Ok(None);
    };
    let bytes = fs::read(&path).map_err(|e| e.to_string())?;
    Ok(Some(STANDARD.encode(&bytes)))
}

/// 同 read_audio_file，但直接返回字节（前端拿到 ArrayBuffer），不转 base64。
/// 五分钟录音转 base64 是 13 MB 的字符串，前端还要再解一遍；点播放、重新识别、提交纠错都走这里。
/// 文件不在 / 不在录音目录里时返回空字节。
#[tauri::command]
pub fn read_audio_file_bytes(file_path: String) -> Result<tauri::ipc::Response, String> {
    let bytes = match audio_file_in_dir(&file_path) {
        Some(path) => fs::read(&path).map_err(|e| e.to_string())?,
        None => Vec::new(),
    };
    Ok(tauri::ipc::Response::new(bytes))
}

/// 把一条录音复制到「下载」文件夹。原来是前端读成 base64、再整份发回 Rust 写文件。
#[tauri::command]
pub fn save_recording_to_downloads(file_path: String, filename: String) -> Result<String, String> {
    if !crate::path_guard::is_plain_file_name(&filename, "wav") {
        return Err("Invalid audio file name".to_string());
    }
    let source = audio_file_in_dir(&file_path).ok_or_else(|| "The recording no longer exists".to_string())?;
    let downloads = dirs::download_dir().ok_or_else(|| "Could not locate the Downloads directory".to_string())?;
    let dest = downloads.join(&filename);
    fs::copy(&source, &dest).map_err(|e| format!("Failed to write file: {}", e))?;
    let path_str = dest.to_string_lossy().to_string();
    crate::commands::system::write_log_line(&format!("[INFO] [audio] Audio saved to {}", path_str));
    Ok(path_str)
}

/// 目录外的路径静默忽略：删除是清理动作，删不到别人的文件就是正确结果。
#[tauri::command]
pub fn delete_audio_file(file_path: String) -> Result<(), String> {
    if let Some(path) = audio_file_in_dir(&file_path) {
        fs::remove_file(&path).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// 枚举原生麦克风列表（当前仅 Linux 使用，绕开 WebKitGTK `enumerateDevices` 触发摄像头弹窗）。
///
/// 这三个命令都必须是 `async` + `spawn_blocking`：Tauri 对非 async 命令默认用
/// `ExecutionContext::Blocking`，命令体会在 IPC 回调里**同步跑（Linux 上就是 GTK
/// 主线程）**。而这里要跑 `pactl` 子进程（最坏各 2s 超时），占主线程就是卡 UI。
// 返回类型直接是 capture 里的 DTO，省掉一层 serde_json::Value 中转；但那个模块只在
// Linux 编译，所以非 Linux 用另一份签名（同一命令名，只有一个分支参与编译）。
#[cfg(target_os = "linux")]
#[tauri::command]
pub async fn list_native_microphones() -> Vec<crate::platform::linux::capture::NativeMicEndpoint> {
    tauri::async_runtime::spawn_blocking(crate::platform::linux::capture::list_microphones)
        .await
        .unwrap_or_default()
}

#[cfg(not(target_os = "linux"))]
#[tauri::command]
pub async fn list_native_microphones() -> Vec<serde_json::Value> {
    Vec::new()
}

/// 启动原生 16 kHz 单声道 s16le PCM 采集（当前仅 Linux 使用，绕开 WebKitGTK 隐藏窗口挂起 `getUserMedia`）。
///
/// 内部会等第一块音频（最长 1.2s），放主线程上就是最长 1.2s 的界面冻结。
#[cfg(target_os = "linux")]
#[tauri::command]
pub async fn start_native_capture(
    app: tauri::AppHandle,
    device_id: Option<String>,
    on_chunk: tauri::ipc::Channel<tauri::ipc::Response>,
) -> Result<crate::platform::linux::capture::NativeCaptureStarted, String> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::platform::linux::capture::start(device_id.as_deref(), on_chunk, app)
    })
    .await
    .map_err(|e| format!("native capture task failed: {e}"))?
}

#[cfg(not(target_os = "linux"))]
#[tauri::command]
pub async fn start_native_capture(
    _app: tauri::AppHandle,
    _device_id: Option<String>,
    _on_chunk: tauri::ipc::Channel<tauri::ipc::Response>,
) -> Result<serde_json::Value, String> {
    Err("Native audio capture is only used on Linux".to_string())
}

/// 停止原生音频采集并回收采集进程。
///
/// 收尾要 kill 子进程、并最多等读线程 600ms，同样不能占用主线程。
#[tauri::command]
pub async fn stop_native_capture() {
    #[cfg(target_os = "linux")]
    {
        let _ = tauri::async_runtime::spawn_blocking(crate::platform::linux::capture::stop).await;
    }
}

#[derive(Debug, Default, PartialEq, serde::Serialize)]
pub struct RecordingUsage {
    files: u64,
    bytes: u64,
}

fn recordings_in(dir: &Path) -> Vec<(PathBuf, u64)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let meta = entry.metadata().ok()?;
            (meta.is_file() && crate::path_guard::has_extension(&path, &["wav"])).then_some((path, meta.len()))
        })
        .collect()
}

/// 删掉目录里的录音，文件名在 `keep` 里的跳过。按文件名比而不是整条路径：导入备份会改写路径。
/// 删不掉的（正在播放、被占用）跳过不报错，不计入结果。
fn clear_recordings_in(dir: &Path, keep: &[String]) -> RecordingUsage {
    let name_of = |path: &Path| path.file_name().map(|name| name.to_string_lossy().to_lowercase());
    let keep: HashSet<String> = keep.iter().filter_map(|path| name_of(Path::new(path))).collect();
    let mut removed = RecordingUsage::default();
    for (path, bytes) in recordings_in(dir) {
        if name_of(&path).is_some_and(|name| keep.contains(&name)) {
            continue;
        }
        if fs::remove_file(&path).is_ok() {
            removed.files += 1;
            removed.bytes += bytes;
        }
    }
    removed
}

/// 录音一共多少个、占多大。async：录音可能有上万个，别占着主线程数。
#[tauri::command]
pub async fn recording_usage() -> RecordingUsage {
    let files = recordings_in(&audio_dir());
    RecordingUsage { files: files.len() as u64, bytes: files.iter().map(|(_, bytes)| bytes).sum() }
}

/// 一次清空录音；`include_text` 时历史记录也一起删。收藏的记录和它的录音都留着。
#[tauri::command]
pub async fn clear_recordings(
    include_text: bool,
    storage: tauri::State<'_, crate::storage::Storage>,
) -> Result<RecordingUsage, String> {
    // 先取要留的，取不到就整个不做：宁可没清，也不能把收藏的录音删了
    let keep = storage.favorite_audio_paths().map_err(|e| e.to_string())?;
    let records = if include_text { storage.history_clear().map_err(|e| e.to_string())? } else { 0 };
    let removed = clear_recordings_in(&audio_dir(), &keep);
    crate::commands::system::write_log_line(&format!(
        "[INFO] [audio] Cleared recordings: files={} bytes={} records={}",
        removed.files, removed.bytes, records
    ));
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clearing_keeps_favorites_and_other_files() {
        let dir = std::env::temp_dir().join(format!("sayit-clear-audio-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        for (name, size) in [("a.wav", 10), ("b.wav", 20), ("Keep.wav", 30), ("notes.txt", 5)] {
            fs::write(dir.join(name), vec![0u8; size]).unwrap();
        }
        // 收藏记录里的路径来自另一台电脑、大小写也不同，仍按文件名认出来
        let removed = clear_recordings_in(&dir, &[dir.join("keep.wav").to_string_lossy().to_string()]);
        assert_eq!(removed, RecordingUsage { files: 2, bytes: 30 });
        assert!(dir.join("Keep.wav").exists());
        assert!(dir.join("notes.txt").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
