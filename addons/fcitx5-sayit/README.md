# fcitx5-sayit

SayIt 的 Fcitx5 桥接插件：在 Fcitx5 进程内暴露 D-Bus 服务
`org.sayit.Fcitx5Bridge`（路径 `/org/sayit/Fcitx5Bridge`，接口
`org.sayit.Fcitx5Bridge1`），让 SayIt（Rust/zbus）在 Linux 桌面实现：

| 能力 | 方法 | 说明 |
|---|---|---|
| 无乱码上屏 | `CommitText (s) → (bs)` | 经输入上下文 `commitString` 直接提交，绕开 IME 状态 |
| 流式预编辑 | `UpdatePreedit (sb) → (b)` | ASR 部分结果实时写入预编辑区 |
| 选区替换 | `ReplaceSurrounding (ius) → (bs)` | `deleteSurroundingText` + 提交（AI 整理场景；**Rust 侧目前未调用**） |
| 前后文读取 | `GetContext () → (bsbbsssb)` | 光标前后文/选区/`selectionTruncated`；密码或 Sensitive 框一律返回空文本 |
| 录音期吞 Esc | `SetDictationState (bbs)` | 布防后 `InputContextKeyEvent` 中拦截 Esc；第三个参数是调用方唯一总线名，用于崩溃即解防 |
| 信号 | `HotkeyTriggered (s)` / `FocusChanged (sb)` | 吞键命中 / 前台程序变化（第二个参数是 `isPassword`，Rust 侧目前只订阅 `HotkeyTriggered`） |

客户端兼容：本插件只实现新签名；新版 SayIt 先按新签名调用，失败会自动回退到
`(bsbbsss)` / `(bb)`（旧插件）。反过来「新插件 + 旧版 SayIt」不兼容，升级时请
连同应用一起更新。

UTF-8 注意：`surroundingText().cursor()/anchor()` 是**码点偏移**，切片前必须换算成
字节偏移（`dbus_bridge.cpp` 的 `charToByteOffset`），直接 `substr` 会截断中文。

## 构建

```bash
cmake -B build && cmake --build build
```

依赖：`fcitx5`（含 dev 头文件，≥ 5.0.0）、cmake ≥ 3.20、C++17 编译器。

## 安装

### 系统级（推荐，需要 root）

```bash
sudo cmake --install build
# → /usr/lib/fcitx5/libfcitx5sayit.so（FCITX_INSTALL_ADDONDIR）
# → /usr/share/fcitx5/addon/sayit.conf（FCITX_INSTALL_PKGDATADIR/addon）
```

### 用户级（免 root）

conf 会被自动扫描（`~/.local/share/fcitx5/addon/`），但 **插件库的搜索路径只认
`FCITX_ADDON_DIRS` 环境变量**（默认 `/usr/lib/fcitx5`，不含用户 XDG 目录），因此：

```bash
cp build/libfcitx5sayit.so build/sayit.conf ~/.local/share/fcitx5/addon/
```

并让 fcitx5 进程带上 `FCITX_ADDON_DIRS=/usr/lib/fcitx5:$HOME/.local/share/fcitx5/addon`。

KDE Plasma Wayland 下 fcitx5 由 KWin 通过 kwinrc `Wayland/InputMethod` 指向的
.desktop 拉起。仓库里没有预置这个包装，按需自己写一份
`~/.local/share/applications/sayit-fcitx5.desktop`（关键是 Exec 里注入
`FCITX_ADDON_DIRS`）：

```ini
[Desktop Entry]
Type=Application
Name=Fcitx 5 (SayIt bridge)
Exec=env FCITX_ADDON_DIRS=/usr/lib/fcitx5:%h/.local/share/fcitx5/addon fcitx5
Icon=fcitx
Terminal=false
```

然后在**系统设置 → 键盘 → 虚拟键盘 → 选择 "Fcitx 5 (SayIt bridge)" → 应用**。

## 验证

```bash
fcitx5 -rd   # 或在系统设置里重新应用
busctl --user introspect org.sayit.Fcitx5Bridge /org/sayit/Fcitx5Bridge
busctl --user call org.sayit.Fcitx5Bridge /org/sayit/Fcitx5Bridge \
    org.sayit.Fcitx5Bridge1 Ping
```

## 许可

与 SayIt 相同：AGPL-3.0。
