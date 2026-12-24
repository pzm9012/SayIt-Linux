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
| `platform/linux/evdev.rs` | 物理键盘/鼠标只读监听（Wayland 可选后端） |
| `platform/linux/notify.rs` | 启动故障提示（`notify-send` / `zenity` 回退） |
| `platform/linux/fcitx5.rs` | D-Bus 客户端（上屏 / 预编辑 / 上下文） |
| `platform/linux/clipboard.rs` | arboard 剪贴板（常驻实例 + 快照恢复） |
| `platform/linux/audio.rs` | `wpctl` / `pactl` 静音恢复与采集端点 |
| `platform/linux/capture.rs` | 麦克风采集：`parec` → `pw-record` 回退，16 kHz 单声道 s16le |
| `platform/linux/webkit.rs` | 媒体权限放行（兜底）、NVIDIA DMABUF 兜底 |
| `keyboard/linux.rs` | 键盘事件源，接入 `keyboard/mod.rs` 的共享状态机 |
| `inject/linux.rs` | 上屏策略链 |
| `context/linux.rs` | 前台上下文（EWMH + Fcitx5） |
| `commands/fcitx5.rs` | 预编辑 / 状态栏 / 桥接状态的 Tauri 命令 |
| `addons/fcitx5-sayit/` | 独立 C++ Fcitx5 插件 |

所有平台键码先翻译成统一 Windows VK，再进入与 Windows / macOS 共用的 PTT 代次、
组合位图、Esc 闸门与看门狗，因此前端收到的事件名与载荷完全一致。免提键与语音
翻译 / 随便问的单键（含「按住说话、松开即停」）也走同一条钩子路径，行为与
Windows / macOS 一致。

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
| `ReplaceSurrounding` | `(ius) -> (bs)` | 应用不支持 surrounding text 时返回 `(false, "unsupported")`；敏感框返回 `(false, "sensitive")`。**Rust 侧目前尚未调用** |
| `GetContext` | `() -> (bsbbsssb)` | `hasFocus, program, isPassword, hasSurrounding, before, selected, after, selectionTruncated` |
| `SetDictationState` | `(bbs)` | 录音状态、是否吞 Esc、调用方唯一总线名（崩溃即解防） |
| `SetStatus` | `(s)` | 在候选栏显示状态，空串清除 |

**信号（Rust 订阅）**

| 信号 | 签名 | 触发 |
|---|---|---|
| `HotkeyTriggered` | `(s)` | 录音期拦截到按键，如 `"escape_cancel"` |
| `FocusChanged` | `(sb)` | 输入上下文聚焦变化；第二个参数是 `isPassword`（密码或 Sensitive 框），**目前 Rust 侧未订阅** |

**实现约束**

- `surroundingText()` 的 `cursor()` / `anchor()` 是 **Unicode 码点**偏移，切片前必须
  经 `charToByteOffset` 换算，禁止直接按字节下标 `substr`。
- 敏感框（`CapabilityFlag::Password` **或** `Sensitive`）下 `GetContext` 的文本字段
  一律返回空串——正文不得发往云端 AI；`ReplaceSurrounding` 同样直接拒绝。
- 选区超过 6000 码点时不返回 `selectedText`，改为 `selectionTruncated=true`
  （对齐 Windows 的 `SELECTED_TEXT_LIMIT`）。
- **客户端兼容旧插件**：`GetContext` / `SetDictationState` 的新签名返回签名不匹配时，
  自动回退到旧的 `(bsbbsss)` / `(bb)`，并在本次运行内记住降级。AppImage 用户的插件
  是手动装的，这样升级应用不会连带丢掉 Esc 吞键与上下文。
- 录音期吞 `Esc` 是成对吞（press + release）；`SetDictationState` 会记住调用方的
  唯一总线名，SayIt 崩溃/被 kill 时名字消失即刻解防。
- 3 分钟 TTL 只是「状态推送也停了」的兜底：录音/处理期间前端每秒的 `SetStatus`
  会顺带续期，结果卡每 8 秒的 `setEscapeActionMode` 也会续期。免提录音上限 5 分钟，
  所以**必须**有续期路径，否则第 3 分钟起 Esc 会静默失灵。

## 三、键盘与快捷键

按会话选择事件源：

| 会话 | 事件源 | 能力 |
|---|---|---|
| **X11** | XInput2 raw 事件 + passive grab | 完整对等：长按 PTT、单修饰键、鼠标侧键、Esc 吞键 |
| **Wayland + evdev 可读** | evdev 只读监听（免提、翻译、随便问的单键/鼠标键）+ Portal（免提组合键） | 单键及长按松开覆盖全部应用；evdev 事件**不可消费** |
| **Wayland 无 evdev** | XWayland 的 X11 钩子（不设 grab）+ Portal（免提开关） | Wayland 原生应用仅支持 Portal 免提切换，无长按 PTT |

- **Wayland 下免提组合键走 Portal**：`global_shortcut` 插件在 Linux 用 X11 抓取，
  Wayland 原生窗口聚焦时收不到，还会和 Portal 抢同一组合（XWayland 下按一次触发
  两次）。Portal 目前只覆盖**免提开关**一项（AI 整理快捷键已于 0.2.8 去掉，不再注册）。
- 语音翻译 / 随便问的**单键或鼠标键**在 evdev 可读时覆盖 Wayland 原生窗口，
  支持短按切换及按住说话、松开即停；内核自动重复事件不会重新触发。无 evdev 时，
  这些单键仅在 XWayland 窗口下由 X11 钩子处理。语音翻译 / 随便问 / 预设切换的
  **组合键**仍走 X11 全局快捷键，在 Wayland 原生窗口上不生效。
- 免提单键设置（如默认的右 Alt、F9）**evdev 在场时归 evdev**（即使该键可表达为
  GTK 加速器，也不再注册 Portal，避免双触发）；**evdev 不在场时仍会建 Portal session**，
  能表达的键作为首选触发键，否则由用户在 KDE 对话框里指定一个组合键。
- 改快捷键会重新绑定 Portal（关旧 session、按新设置重建），不需要重启应用。
- 设置里有一页 **Linux 专属设置**：①「再次申请快捷键」——重新发起 Portal 绑定申请，
  用于之前拒绝过绑定、或在 KDE 系统设置里清掉了快捷键的情况；②「显示听写状态」——
  关闭后不再往 fcitx5 候选栏写「录音中 / 转写中」；③「句尾不保留句号」——上屏前
  移除文本末尾的句号（。 / .）。
- 免提键存的是 **Tauri accelerator** 格式（`Super+D`、`Control+Up`、
  `Alt+Shift+3`），Portal 解析时同时兼容历史的 DOM `event.code` 格式
  （`ControlLeft+KeyD`）。**两种都要认**：只留一种时，Wayland 下 global_shortcut
  被跳过、evdev 只认单键、Portal 解析失败，组合键会三边全丢。

要点：

- X11 的 grab 分异步（专属热键，命中即吞）与同步（Esc / 卡片 Ctrl+C，逐事件决定
  吞或回放）。已抓取的键由设备事件驱动状态机，raw 通道只做记账与兜底——两条通道
  同时处理会让一次按键跑两遍。
- **锁定键位从键位表实测**：passive grab 为 CapsLock/NumLock 各枚举 4 个修饰变体，
  「raw 让位给设备事件」的判定也忽略这两个位——它们的位置由服务器的 xkb 决定
  （常见 Lock / Mod2，个别布局把 NumLock 绑到 Mod1 或 Mod5），`X11Keymap::load`
  从 modmap 实测，探测不到才退回协议约定位。硬编码 Mod2 时，开 NumLock 后服务器
  修饰状态带的是真实位，变体一个都命不中，热键整体失灵。
- **修饰键永远放行**：X11 的修饰状态由服务端维护，吞掉只会错乱。
- **Wayland 会话不设 passive grab**：KWin 会把 X11 grab 当成输入独占，在 grab 生效
  期间抑制 Wayland 客户端的键盘焦点，导致 fcitx5 拿不到输入上下文。
- **evdev 需读权限**：`sudo usermod -aG input $USER` 后重新登录即自动启用。只读监听，
  绝不 `EVIOCGRAB`（合成器也要读同一设备），因此热键会照常透传给前台应用。
  设备列表每 2 秒重扫一次，插拔键盘/鼠标不需要重启应用（拔出时会把该设备留下的
  按下位清掉，避免「修饰键一直按着」的假状态）。
- **切换键盘布局**（`setxkbmap` / 桌面快捷键）会触发 `MappingNotify`：重建键位表、
  按新表重放抓取，不需要重启应用。重放顺序是先按旧表解抓再换表，否则旧 keycode
  会永远留在 X Server 上。

### 3.1 单实例与命令行参数

第二个实例会把参数交给已在运行的实例后退出。可用的参数：

| 参数 | 作用 |
|---|---|
| `--minimized` | 登录自启：已在运行时保持隐藏，不把主窗拉出来 |
| `--open-about` | 打开「关于」（应用内更新重启后用它把新版本摆到用户面前） |
| `--toggle-hands-free` | 切换免提录音（托盘菜单/桌面环境绑的快捷键可用它） |
| `--toggle-ai-cleanup` | 切换 AI 整理开关 |
| `--cancel` | 取消当前录音/转写（等同录音期按 Esc） |

## 四、上屏策略链

`inject/linux.rs` 按优先级尝试：

1. **Fcitx5 `CommitText`**（X11 与 Wayland 通用）。绕开 IME 状态，无乱码、无吞字。
2. **剪贴板 + XTEST 粘贴**（仅 X11）：写剪贴板 → 合成 `Ctrl+V`（终端发
   `Ctrl+Shift+V`）→ 500 ms 后若剪贴板仍是注入内容则还原快照。快照含**文本或图片**
   （≤64 MiB），且只在合成按键真的发出后才排还原——合成失败时文本留在剪贴板，
   用户还能手动粘贴。
3. **仅剪贴板**：Wayland 原生窗口或无 X11 焦点时，文本留在剪贴板并弹「已复制」结果卡。

插入前会校验前台程序是否仍是录音开始时那个，用户切走了就不硬插。

「这里能不能打字」的判据在 Linux 上刻意乐观：X11 没有跨进程 UIA，只有 caret 与
进程白名单两路信号，多数程序都拿不到；`Ctrl+V` 打错地方只会「嘟」一声，误判成
不可编辑却会让每次口述都退回手动粘贴。

### 4.1 录音期间的系统静音

录音开始前静音默认输出、结束后恢复，不影响的场景要能一眼看懂：

- 状态读取一律带 `LC_ALL=C`。`wpctl` / `pactl` 的输出是本地化的（中文是「静音：是」），
  按 `contains("yes")` 解析会在非英文环境**恒判未静音**，录完把用户本来静音的扬声器
  强行开声。
- 记下当时的默认 sink 名、按名字恢复：录音期间用户切了默认输出，按
  `@DEFAULT_AUDIO_SINK@` 恢复会静错设备。
- 原本就是静音的：全程不动它，结束时也不会再发一次 `set-mute`。
- 恢复与静音交错时以代数判定，先完成的恢复不会被后到的静音覆盖（否则扬声器会
  永久停在静音）。
- `wpctl` / `pactl` 子进程 2 秒超时：PipeWire 半死时不能把录音起停路径拖住。

## 五、构建与打包

| 形态 | 命令 | 前置依赖 | fcitx5 桥接插件 |
|---|---|---|---|
| **Arch 包 + AUR 材料** | `scripts/linux/package.sh arch` | rust / nodejs / npm / cmake / pkgconf / **fcitx5**（头文件）/ makepkg | ✅ `/usr/lib/fcitx5` |
| **deb** | `scripts/linux/package.sh deb` | `dpkg-deb`（Arch：`sudo pacman -S dpkg`） | ✅ 系统目录 |
| **rpm** | `scripts/linux/package.sh rpm` | 无（纯 Rust 生成，**不需要 rpmbuild**） | ✅ 系统目录 |
| **AppImage** | `scripts/linux/package.sh appimage` | 无（脚本预置工具链） | ❌ 需手动装插件 |

一键全出：`scripts/linux/package.sh all`（四种 bundle 一次 cargo 构建，再封装 Arch 安装包，需要 makepkg）。
Arch 统一通过 Tauri Pacman bundle 生成二进制包与 AUR 材料，不再维护独立源码包。

**插件必须先构建**：`scripts/linux/package.sh` 会自动跑
`cmake -S addons/fcitx5-sayit -B addons/fcitx5-sayit/build`；直接 `npm run tauri build`
时不会，需要在 `tauri.linux.conf.json` 的 `files` 复制之前先手动构建，否则报
`Failed to copy custom files`。fcitx5 开发包名：Arch `fcitx5`、Debian/Ubuntu
`libfcitx5core-dev`、Fedora/openSUSE `fcitx5-devel`。

Linux 的 DEB、RPM 包统一使用 `sayit-dictation`；Arch 安装包及 AUR 材料使用
`sayit-dictation-bin`，并提供 `sayit-dictation`。
AppImage 文件名也使用 `sayit-dictation`。桌面显示名仍为 SayIt，启动命令为
`sayit-dictation`，应用标识 `com.sayit.app`、用户数据目录、Fcitx5 桥接协议不变。

**旧版迁移**：包管理器不会自动将旧 `sayit`、`say-it`、`say-it-bin` 或旧源码包 `sayit-dictation` 认作新包。
确认已安装的软件确实是本项目后，先卸载旧版程序包（不要删除用户数据），再装新包。
不声明替换或提供可能属于其他项目的旧包名。自启项仍为 `SayIt.desktop`，
首次启动新版时会按新可执行文件路径自动修复。曾手动设置启动命令的用户需改用 `sayit-dictation`。

### 5.1 Arch

```bash
scripts/linux/package.sh arch
sudo pacman -U ./client/src-tauri/target/release/bundle/pacman/sayit-dictation-bin-0.2.9-1-x86_64.pkg.tar.zst
```

- Tauri 生成 `tar.gz`、`PKGBUILD`、`.SRCINFO` 和安装钩子，再由脚本运行
  `makepkg -f`，全部产物位于 `client/src-tauri/target/release/bundle/pacman/`。
  AUR 若对外发布，应将生成的归档上传至稳定的发布地址并检查生成的 PKGBUILD 与 .SRCINFO。
- makepkg 仅封装已编译的二进制，不再从源码编译 Rust；安装钩子位于
  `client/src-tauri/linux/pacman.install`。
- Rust release（lto）约 5–15 分钟；transcribe-cpp 的 C++ 树首次编译约 20 分钟，
  之后走缓存。
- 运行时依赖里 `libpulse` 是硬依赖（`parec` 采集 + `pactl` 端点枚举都由它提供）；
  `pipewire-audio`（`pw-record` 回退）放在 `optdepends`。

### 5.2 deb

```bash
scripts/linux/package.sh deb
sudo dpkg -i client/src-tauri/target/release/bundle/deb/sayit-dictation_0.2.9_amd64.deb
```

- `deb.files` 的语义容易写反：**key = 包内目标路径，value = 磁盘源路径**，源路径相对
  `src-tauri/` 解析（跨仓库用 `../../addons/...`）。写反的报错是
  `Failed to copy custom files: "<目标路径> does not exist"`。
- Debian/Ubuntu 的插件目录是 `/usr/lib/x86_64-linux-gnu/fcitx5/`；当前固定 x86_64，
  出 arm64 包时需同步改成 `aarch64-linux-gnu`。

### 5.3 rpm

```bash
scripts/linux/package.sh rpm
sudo dnf install ./client/src-tauri/target/release/bundle/rpm/sayit-dictation-0.2.9-1.x86_64.rpm
```

- 不需要 `rpmbuild` / `rpm-tools`。
- **依赖故意不手写**：rpm crate 从二进制读出 `libwebkit2gtk-4.1.so.0()(64bit)` 等
  soname 自动写入 Requires；手写 Fedora 包名（如 `webkit2gtk4.1`）在 openSUSE
  （`libwebkit2gtk-4_1-0`）上反而装不上。
- `bundle.license` 必须非空且是合法 SPDX（本仓库 `AGPL-3.0-only`），否则 RPM 的
  License 为空，Fedora 规范不允许。
- 插件目录为 `/usr/lib64/fcitx5/`。

#### 源码构建的坑：必须开 `custom-protocol`

如开发者直接使用裸 `cargo build --release`，必须显式带 `--features custom-protocol`。
Tauri 靠这个 feature 区分 dev/prod（`tauri::is_dev()` 就是 `!cfg!(feature = ...)`）：
缺了它，`generate_context!` 会按 dev 模式生成上下文，装到用户机器上 webview 会去连
`http://localhost:1420`，窗口直接显示 `Could not connect to localhost: Connection
refused`，快捷键也没反应（前端根本没加载）。`tauri build` / `cargo tauri build`
会自动带上，手写 cargo 命令时不会。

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
- **Tauri 生成的 PKGBUILD**（`bundle/pacman/`，AUR 的 `sayit-dictation-bin`）会自动添加
  `webkit2gtk-4.1 / gtk3 / libayatana-appindicator`。另外在 Linux 打包配置中声明
  `libpulse` 运行时依赖与 `pipewire-audio` 可选依赖，保证原生录音工具可用。

### 5.6 安装脚本

`client/src-tauri/linux/postinst.sh`、`postrm.sh`（deb / rpm 共用）与
`client/src-tauri/linux/pacman.install`（pacman）只**提示**重启输入法，刻意不执行 `fcitx5 -rd`：
maintainer script 以 root 运行，会拉起拿不到用户 Wayland 会话的错误实例。

## 六、已知限制

- **Wayland 无 evdev 时没有长按 PTT**：Portal 只注册免提开关，且只接受
  组合键（单修饰键表达不成加速器）。这类用户可用免提切换，或加入 `input` 组启用 evdev。
- **evdev 无法消费事件**：热键会透传给前台应用；XWayland 应用在录音期按 Esc 会同时
  到达 SayIt 与目标应用（Wayland 原生应用由 fcitx5 桥吞掉）。
- **Portal 只接管免提开关**：语音翻译、随便问的单键/鼠标键在 evdev 可读时
  支持 Wayland 原生窗口，无 evdev 时仅支持 XWayland；语音翻译、随便问及润色模式
  切换的组合键仍走 X11 全局快捷键，Wayland 原生窗口聚焦时不生效。
- **Wayland 录音期不显示悬浮窗**：任何 toplevel 窗口 show 时都会被合成器激活、抢走
  目标应用焦点，导致 fcitx5 上屏报 `no_focused_ic`。瞬态状态改由候选栏显示，结果卡
  才显示窗口。
- **AppImage 不支持包内插件**，且自更新仅在「当前以 AppImage 运行且更新包也是
  AppImage」时生效；deb / Arch 包请用包管理器更新。
- **Vulkan GPU 加速未开启**：`transcribe-cpp` 的 `vulkan` feature 需 Vulkan SDK，
  本机未装。无 GPU 环境自动回落 CPU。
- **NVIDIA 专有驱动**：启动早期检测到 `/proc/driver/nvidia/version` 时自动设置
  `WEBKIT_DISABLE_DMABUF_RENDERER=1`，避免黑窗。
- **原生采集没有回声消除 / 降噪**：Linux 直接取 `parec` 的原始 16 kHz s16le，
  没有 WebKit `getUserMedia` 的 `echoCancellation` / `noiseSuppression`。外放回采
  由「录音期间静音系统输出」兜底（见 4.1）。
- **录音中拔掉已选麦克风**：`parec` 随设备消失退出，采集线程向主窗发出
  `native-capture-ended` 事件（`reason` 带 stderr 尾部），前端随即结束本次录音并
  提示「麦克风不可用」；重新开始录音会回落到系统默认源。

## 七、排障

- **开机后主窗空白 / 显示 Connection refused**：先看
  `~/.config/autostart/SayIt.desktop` 的 `Exec=`——若指向
  `…/target/debug/sayit`，说明自启项是被**开发构建**注册的（插件注册的是
  `current_exe()`），那个二进制跑在 dev 模式，webview 会去连 `localhost:1420`。
  现在 dev 构建不再写自启项，release 启动时会按当前 exe 重写一次；也可以手动改回
  `Exec=/usr/bin/sayit-dictation --minimized`。
- **采集中途断开**：日志里搜 `native-capture-ended`；同一行会带 `parec`/`pw-record`
  的 stderr 尾部（`Invalid device`、`pa_stream_connect_record failed` 之类），
  前端收到即结束本次录音。
- **录音无声**：Linux 的采集走 `platform/linux/capture.rs`（`parec`，失败回落
  `pw-record`），**不再经过 WebKit 的 `getUserMedia`**。启动时会等第一块音频：
  进程没起来、设备被占用、PipeWire 没运行都会直接报错并在日志里留下
  `start native microphone capture` 失败记录，而不是静默录出 0 字节。
  若日志显示 `requested device ... not found in pactl sources`，说明设置里存的是
  旧版 WebKitGTK 的哈希 deviceId，重启应用后会自动归一成「系统默认」。
- **摄像头权限弹窗（已消除）**：WebKitGTK 枚举采集设备时会把摄像头一并探测，经
  xdg-desktop-portal 打开设备，KDE 曾因此弹一次授权。采集改到
  `platform/linux/capture.rs` 之后，录音路径不再碰 WebKit 的媒体栈，
  该弹窗**不会再出现**；`webkit.rs` 里的权限处理器只是兜底，仍显式拒绝视频。
  如果仍看到弹窗，说明装的是旧包（`pacman -Q sayit-dictation-bin` 确认版本）。
- **清理历史授权**：旧版本可能留下记录，可用
  `flatpak permission-show com.sayit.app` 查看、
  `flatpak permission-remove devices camera com.sayit.app` 删除。
- **上屏失败**：先看日志里 fcitx5 的上下文快照——`bridge unreachable` 是插件/进程
  问题，`no_focused_ic` 说明目标应用没接 fcitx5。
- **fcitx5 重启后桥状态没恢复**：客户端订阅了 `org.sayit.Fcitx5Bridge` 的
  `NameOwnerChanged`，桥消失时立刻把 `fcitx5Bridge` 置 false（Wayland 悬浮窗随之
  恢复显示），插件重新拉起后自动重连。日志里 `[fcitx5] bridge disappeared/appeared`
  可以确认这条链路是否走通。
- **快捷键无反应**：`get_platform_permissions()` 的 `hotkeyActive` 反映钩子线程真实
  状态（X 断线重连期间、evdev 未就绪时为 false）；`sessionType` / `desktopEnvironment` / `fcitx5Bridge` 一并输出，便于判断走了
  哪条事件源。
