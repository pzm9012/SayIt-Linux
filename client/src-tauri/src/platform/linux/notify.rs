//! Linux 桌面侧的用户提示（启动故障 / 主窗不可用）。
//!
//! 这两类故障发生时主窗可能根本没建起来，只能靠系统通道通知用户：
//! 优先 `notify-send`（通知中心气泡，不打断），没有就退到 `zenity` 对话框，
//! 都没有最后写 stderr。以前 Linux 分支只 `let _ = text;`，故障被静默丢弃。

use std::process::{Command, Stdio};

/// 异步弹一条提示（独立线程，不阻塞启动流程）。
pub fn show_alert_async(title: &str, body: &str) {
    let title = title.to_string();
    let body = body.to_string();
    std::thread::spawn(move || {
        if run("notify-send", &["--app-name=SayIt", &title, &body]) {
            return;
        }
        if run(
            "zenity",
            &["--warning", "--no-wrap", "--title", &title, "--text", &body],
        ) {
            return;
        }
        eprintln!("[{title}] {body}");
    });
}

fn run(program: &str, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}
