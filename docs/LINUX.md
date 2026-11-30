# Linux 移植与打包

SayIt 的 Linux 支持：X11 全功能，KDE Wayland + Fcitx5 为主要 Wayland 目标，GNOME 尽力兼容。

移植严格隔离，不改动 Windows / macOS 代码路径：

- 系统交互收口在 `client/src-tauri/src/platform/linux/`；
- 业务模块只在各自的 `#[cfg(target_os = "linux")]` 分支里调用；
- 前端仅新增 `IS_LINUX` 判据与快捷键文案。

## 一、模块职责

| 路径 | 职责 |
|---|---|
| `platform/linux/mod.rs` | 会话探测（`XDG_SESSION_TYPE`）、桌面环境 |
| `platform/linux/x11.rs` | XInput2 事件源、passive grab、XTEST 合成按键、EWMH 前台窗口、XRandR 坐标 |
| `platform/linux/keymap.rs` | X11 KeySym / evdev 键码 → 统一 Windows VK |
| `platform/linux/wayland.rs` | Portal GlobalShortcuts |
| `platform/linux/evdev.rs` | 物理键盘只读监听（Wayland 可选后端） |
| `platform/linux/fcitx5.rs` | D-Bus 客户端（上屏 / 预编辑 / 上下文） |
| `platform/linux/clipboard.rs` | arboard 剪贴板（常驻实例 + 快照恢复） |
| `platform/linux/audio.rs` | `wpctl` / `pactl` 静音恢复与采集端点 |
| `platform/linux/webkit.rs` | WebKitGTK 麦克风放行、NVIDIA DMABUF 兜底 |
| `keyboard/linux.rs` | 键盘事件源，接入 `keyboard/mod.rs` 的共享状态机 |
| `inject/linux.rs` | 上屏策略链 |
| `context/linux.rs` | 前台上下文（EWMH + Fcitx5） |
| `commands/fcitx5.rs` | 预编辑 / 状态栏 / 桥接状态的 Tauri 命令 |
| `addons/fcitx5-sayit/` | 独立 C++ Fcitx5 插件 |

所有平台键码先翻译成统一 Windows VK，再进入与 Windows / macOS 共用的 PTT 代次、
组合位图、Esc 闸门与看门狗，因此前端收到的事件名与载荷完全一致。

## 二、Fcitx5 D-Bus 契约

插件由 fcitx5 进程持有：

- 服务 `org.sayit.Fcitx5Bridge`
- 路径 `/org/sayit/Fcitx5Bridge`
- 接口 `org.sayit.Fcitx5Bridge1`

**方法（Rust 调用）**

| 方法 | 签名 | 语义 |
|---|---|---|
| `Ping` | `() -> (bs)` | 健康检查，返回 `(available, fcitx5 版本)` |
| `CommitText` | `(s) -> (bs)` | 无聚焦输入上下文时返回 `(false, "no_focused_ic")` |
| `UpdatePreedit` | `(sb) -> (b)` | 流式预编辑；`active=false` 清除 |
| `ReplaceSurrounding` | `(ius) -> (bs)` | 应用不支持 surrounding text 时返回 `(false, "unsupported")` |
| `GetContext` | `() -> (bsbbsss)` | `hasFocus, program, isPassword, hasSurrounding, before, selected, after` |
| `SetDictationState` | `(bb)` | 录音状态与是否吞 Esc |
| `SetStatus` | `(s)` | 在候选栏显示状态，空串清除 |

**信号（Rust 订阅）**

| 信号 | 签名 | 触发 |
|---|---|---|
| `HotkeyTriggered` | `(s)` | 录音期拦截到按键，如 `"escape_cancel"` |
| `FocusChanged` | `(sb)` | 输入上下文聚焦变化 |

**实现约束**

- `surroundingText()` 的 `cursor()` / `anchor()` 是 **Unicode 码点**偏移，切片前必须
  经 `charToByteOffset` 换算，禁止直接按字节下标 `substr`。
- 密码框（`CapabilityFlag::Password`）下 `GetContext` 的文本字段一律返回空串——
  正文不得发往云端 AI。
- 录音期吞 `Esc` 带 TTL 自愈：SayIt 崩溃后没人调 `SetDictationState(false)`，
  超时自动解除拦截，避免 Esc 被永久吞掉。

## 三、键盘与快捷键

按会话选择事件源：

| 会话 | 事件源 | 能力 |
|---|---|---|
| **X11** | XInput2 raw 事件 + passive grab | 完整对等：长按 PTT、单修饰键、鼠标侧键、Esc 吞键 |
| **Wayland + evdev 可读** | evdev 只读监听（Portal 跳过注册） | 覆盖全部应用；事件**不可消费** |
| **Wayland 无 evdev** | XWayland 的 X11 钩子（不设 grab）+ Portal | 免提 / AI 开关可用；Wayland 原生应用无长按 PTT |

要点：

- X11 的 grab 分异步（专属热键，命中即吞）与同步（Esc / 卡片 Ctrl+C，逐事件决定
  吞或回放）。已抓取的键由设备事件驱动状态机，raw 通道只做记账与兜底——两条通道
  同时处理会让一次按键跑两遍。
- **修饰键永远放行**：X11 的修饰状态由服务端维护，吞掉只会错乱。
- **Wayland 会话不设 passive grab**：KWin 会把 X11 grab 当成输入独占，在 grab 生效
  期间抑制 Wayland 客户端的键盘焦点，导致 fcitx5 拿不到输入上下文。
- **evdev 需读权限**：`sudo usermod -aG input $USER` 后重新登录即自动启用。只读监听，
  绝不 `EVIOCGRAB`（合成器也要读同一设备），因此热键会照常透传给前台应用。

## 四、上屏策略链

`inject/linux.rs` 按优先级尝试：

1. **Fcitx5 `CommitText`**（X11 与 Wayland 通用）。绕开 IME 状态，无乱码、无吞字。
2. **剪贴板 + XTEST 粘贴**（仅 X11）：写剪贴板 → 合成 `Ctrl+V`（终端发
   `Ctrl+Shift+V`）→ 500 ms 后若剪贴板仍是注入内容则还原快照。
3. **仅剪贴板**：Wayland 原生窗口或无 X11 焦点时，文本留在剪贴板并弹「已复制」结果卡。

插入前会校验前台程序是否仍是录音开始时那个，用户切走了就不硬插。

「这里能不能打字」的判据在 Linux 上刻意乐观：X11 没有跨进程 UIA，只有 caret 与
进程白名单两路信号，多数程序都拿不到；`Ctrl+V` 打错地方只会「嘟」一声，误判成
不可编辑却会让每次口述都退回手动粘贴。

## 五、构建与打包

| 形态 | 命令 | 前置依赖 | fcitx5 桥接插件 |
|---|---|---|---|
| **Arch 包** | `scripts/linux/package.sh arch` | rust / nodejs / npm / cmake | ✅ `/usr/lib/fcitx5` |
| **deb** | `scripts/linux/package.sh deb` | `dpkg-deb`（Arch：`sudo pacman -S dpkg`） | ✅ 系统目录 |
| **rpm** | `scripts/linux/package.sh rpm` | 无（纯 Rust 生成，**不需要 rpmbuild**） | ✅ 系统目录 |
| **AUR 材料** | `scripts/linux/package.sh pacman` | tauri-cli ≥ 2.13 | ✅ 系统目录 |
| **AppImage** | `scripts/linux/package.sh appimage` | 无（脚本预置工具链） | ❌ 需手动装插件 |

一键全出：`scripts/linux/package.sh all`。源码编译版：`makepkg -f` 或
`scripts/linux/package.sh arch-src`。

`say-it-bin` 带 `provides=say-it` / `conflicts=say-it`，与源码包互斥，可共存于 AUR。

### 5.1 Arch

```bash
makepkg -f
sudo pacman -U ./sayit-0.2.6-1-x86_64.pkg.tar.zst
```

- pacman 7.1 的 makepkg **只认 `install=` 指向的脚本文件**（拷为 `.INSTALL`），
  不接受 PKGBUILD 内联 `post_install`——安装提示在仓库根 `sayit.install`。
- CachyOS 的 makepkg 注入 `RUSTFLAGS=-C target-cpu=native` + CFLAGS，与本仓库
  release profile（lto）+ cc 静态库（sqlite / zstd / silero / transcribe）组合会在
  链接期报成片 `undefined symbol: sqlite3_*` / `zstd_*`。`build()` 已
  `unset RUSTFLAGS CFLAGS CXXFLAGS LDFLAGS`，**勿移除**。
- Rust release（lto）约 5–15 分钟；transcribe-cpp 的 C++ 树首次编译约 20 分钟，
  之后走缓存。

### 5.2 deb

```bash
scripts/linux/package.sh deb
sudo dpkg -i SayIt_0.2.6_amd64.deb
```

- `deb.files` 的语义容易写反：**key = 包内目标路径，value = 磁盘源路径**，源路径相对
  `src-tauri/` 解析（跨仓库用 `../../addons/...`）。写反的报错是
  `Failed to copy custom files: "<目标路径> does not exist"`。
- Debian/Ubuntu 的插件目录是 `/usr/lib/x86_64-linux-gnu/fcitx5/`；当前固定 x86_64，
  出 arm64 包时需同步改成 `aarch64-linux-gnu`。

### 5.3 rpm

```bash
scripts/linux/package.sh rpm
sudo dnf install ./SayIt-0.2.6-1.x86_64.rpm
```

- 不需要 `rpmbuild` / `rpm-tools`。
- **依赖故意不手写**：rpm crate 从二进制读出 `libwebkit2gtk-4.1.so.0()(64bit)` 等
  soname 自动写入 Requires；手写 Fedora 包名（如 `webkit2gtk4.1`）在 openSUSE
  （`libwebkit2gtk-4_1-0`）上反而装不上。
- `bundle.license` 必须非空（本仓库 `AGPL-3.0`），否则 RPM 的 License 为空，
  Fedora 规范不允许。
- 插件目录为 `/usr/lib64/fcitx5/`。

### 5.4 AppImage

```bash
scripts/linux/package.sh appimage
```

打包链有四个上游下载点，国内直连常被 TLS 重置，而报错只显示
`failed to run linuxdeploy`，极易误判：

1. `AppRun-x86_64`、2. `linuxdeploy-x86_64.AppImage`（tauri-bundler 下载，缓存
`~/.cache/tauri`）、3. `patchelf`（装静态版到 `~/.local/bin`）、
4. **type2 runtime**（插件打包阶段自行下载，失败报
`Failed to download runtime: server returned status code 0`）。

`scripts/linux/package.sh` 会预置全部工具，并 `export LDAI_RUNTIME_FILE=...`——
该环境变量是插件绕过自身下载的唯一入口。所有产物固定版本并校验 SHA-256，不符即
丢弃并换下一个下载源；镜像默认 `ghfast.top`，可用 `GH_PROXY=` 覆盖或置空走直连。

AppImage 是只读单文件，**插件不在其内**：桥接能力需先按
[addons/fcitx5-sayit/README.md](../addons/fcitx5-sayit/README.md) 安装插件，或改用
deb / Arch 包。未装插件时应用照常运行，仅 fcitx5 深度集成（Wayland 原生上屏 /
预编辑 / 桥接 Esc 吞键）缺失，相关路径自动回落。

### 5.5 构建依赖的版本约束

- **tauri-cli ≥ 2.13.0**（PR #8656 引入 pacman bundle）。升级连锁要求 Rust
  `tauri` 2.13 + `webkit2gtk = "3"`（tauri 2.13 要求 ^3），而 `tauri-plugin-dialog`
  的默认 `gtk3` 后端与 webkit2gtk 3 的 gtk-sys 0.19 在 `links="gtk-3"` 上冲突——
  已改为 `default-features = false` + Linux 段启用 `xdg-portal`。
- **TLS 走 rustls**：`openssl-sys 0.9` 只支持 OpenSSL 3.x，滚动发行版的 OpenSSL 4.x
  会直接构建失败。Linux 段用 `rustls-tls-native-roots`（读 `/etc/ssl/certs`），
  Windows/macOS 保持 native-tls。
- **GStreamer 插件**：tauri 2.13 起 deb/rpm/pacman 都会 ship
  `libgsttauriasset.so`（WebView 里 `asset://` 音视频所需），打包时从 GitHub 下载；
  脚本按固定 SHA-256 预置到 `<cache>/tauri/gstreamer-1.0/x86_64/`。
- `depends` 不要手写：tauri 会自动加 `webkit2gtk-4.1 / gtk3 /
  libayatana-appindicator`，重复列会产生重复项。

### 5.6 安装脚本

`client/src-tauri/linux/postinst.sh`、`postrm.sh`（deb / rpm 共用）与
`sayit.install`（pacman）只**提示**重启输入法，刻意不执行 `fcitx5 -rd`：
maintainer script 以 root 运行，会拉起拿不到用户 Wayland 会话的错误实例。

## 六、已知限制

- **Wayland 无 evdev 时没有长按 PTT**：Portal 只注册免提与 AI 开关，单修饰键无法
  表达为加速器。这类用户可用免提切换，或加入 `input` 组启用 evdev。
- **evdev 无法消费事件**：热键会透传给前台应用；XWayland 应用在录音期按 Esc 会同时
  到达 SayIt 与目标应用（Wayland 原生应用由 fcitx5 桥吞掉）。
- **Wayland 录音期不显示悬浮窗**：任何 toplevel 窗口 show 时都会被合成器激活、抢走
  目标应用焦点，导致 fcitx5 上屏报 `no_focused_ic`。瞬态状态改由候选栏显示，结果卡
  才显示窗口。
- **AppImage 不支持包内插件**，且自更新仅在「当前以 AppImage 运行且更新包也是
  AppImage」时生效；deb / Arch 包请用包管理器更新。
- **Vulkan GPU 加速未开启**：`transcribe-cpp` 的 `vulkan` feature 需 Vulkan SDK，
  本机未装。无 GPU 环境自动回落 CPU。
- **NVIDIA 专有驱动**：启动早期检测到 `/proc/driver/nvidia/version` 时自动设置
  `WEBKIT_DISABLE_DMABUF_RENDERER=1`，避免黑窗。

## 七、排障

- **录音无声**：`wry` 的 WebKitGTK 后端不处理 `permission-request`，`getUserMedia`
  默认被拒。`main.rs` 已挂处理器自动放行音频采集（摄像头显式拒绝）。
- **上屏失败**：先看日志里 fcitx5 的上下文快照——`bridge unreachable` 是插件/进程
  问题，`no_focused_ic` 说明目标应用没接 fcitx5。
- **快捷键无反应**：`get_platform_permissions()` 的 `hotkeyActive` 反映钩子线程真实
  状态；`sessionType` / `desktopEnvironment` / `fcitx5Bridge` 一并输出，便于判断走了
  哪条事件源。
