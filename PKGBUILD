# SayIt Arch Linux 打包（本地构建：仓库根目录直接 `makepkg -f`）
#
# 产物：sayit-<版本>-<架构>.pkg.tar.zst，含：
#   - /usr/lib/sayit/sayit 主程序（+ /usr/bin/sayit 软链，资源随目录解析）
#   - /usr/lib/fcitx5/libfcitx5sayit.so + /usr/share/fcitx5/addon/sayit.conf
#     （fcitx5-sayit 桥接插件，装进系统目录，无需 FCITX_ADDON_DIRS）
#   - 图标与应用入口（com.sayit.app.desktop）
#
# 说明：
# - 这是「从当前检出目录构建」的本地 PKGBUILD：直接引用 $startdir，
#   不走 source 数组下载。要发布到 AUR 需改为 git/tarball source。
# - Rust release 构建（lto）约 5–15 分钟；node_modules 已存在时 npm ci 自动跳过。
# - 构建产物 .pkg.tar.zst 留在仓库根目录；安装：sudo pacman -U ./sayit-*.pkg.tar.zst

pkgname=sayit
pkgver=0.2.7
pkgrel=4
pkgdesc="SayIt - 随口说，出色写。语音输入，AI 润色"
arch=('x86_64')
url="https://github.com/pzm9012/SayIt-Linux"
# SPDX 标识（AGPL-3.0 是已弃用的写法；本项目按「仅 v3」发布）。
license=('AGPL-3.0-only')
# 构建脚本自己 unset 了 RUSTFLAGS/CFLAGS，makepkg 的 lto 只会污染链接参数。
options=('!lto' '!debug')
# fcitx5 不设为硬依赖：没装也能运行（Wayland 上只是上屏降级为「复制到剪贴板」），
# 与 deb 包的依赖列表保持对称。
# 与 tauri pacman bundle 产出的 say-it-bin（AUR 二进制包）互斥：两者装的是
# 同一套 /usr/lib/sayit + /usr/bin/sayit，同时装会直接文件冲突。
provides=('say-it-bin')
conflicts=('say-it-bin')
# libpulse 提供 parec/pactl（采集与端点枚举的实际执行者），必须声明：
# 它常被桌面环境顺带装进来，但干净 chroot 里不能靠这个。
depends=('webkit2gtk-4.1' 'gtk3' 'libayatana-appindicator' 'hicolor-icon-theme' 'libpulse')
# fcitx5 **必须**是构建依赖：build() 无条件编 addons/fcitx5-sayit，需要 fcitx5 的
# 头文件和 CMake 配置。只写在 optdepends 里，干净 chroot 里 makepkg 会直接失败。
makedepends=('rust' 'nodejs' 'npm' 'cmake' 'pkgconf' 'fcitx5')
optdepends=(
  'fcitx5: Wayland 原生上屏 / 流式预编辑（fcitx5-sayit 桥接插件随包安装）'
  'xdg-desktop-portal-kde: Wayland 全局快捷键（Portal GlobalShortcuts）'
  'pipewire-audio: 提供 pw-record，parec 不可用时作为采集回退'
)
install=sayit.install
source=()
sha256sums=()

prepare() {
  cd "$startdir/client"
  if [ ! -d node_modules ]; then
    npm ci --no-audit --no-fund
  fi
}

build() {
  # ⚠️ makepkg 注入的 RUSTFLAGS(-C target-cpu=native)+CFLAGS 与本仓库 release profile
  # (lto) + cc 静态库（sqlite/zstd/silero/transcribe）组合会导致链接期成片
  # "undefined symbol: sqlite3_*/zstd_*"（lld 不消化异构位码/目标文件）。
  # 清空后走 Cargo.toml 自带的优化配置（lto + codegen-units=1）。
  unset RUSTFLAGS CFLAGS CXXFLAGS LDFLAGS

  cd "$startdir/client"
  npm run build

  # 必须显式开 `custom-protocol`：Tauri 用它区分 dev/prod，缺了它 webview 会去连
  # build.devUrl（localhost:1420），装到用户机器上就是个「Connection refused」窗口。
  # `tauri build` 会自动带上，裸 cargo 构建不会。
  # transcribe-cpp 首次会用 CMake 从源码编整棵 C++ 树（约 20 分钟），之后走缓存
  (cd src-tauri && cargo build --release --features custom-protocol)

  # fcitx5-sayit 桥接插件
  cmake -S "$startdir/addons/fcitx5-sayit" -B "$startdir/addons/fcitx5-sayit/build"
  cmake --build "$startdir/addons/fcitx5-sayit/build"
}

package() {
  local _appdir="$pkgdir/usr/lib/sayit"

  # 主程序 + 资源（Tauri 按「可执行文件所在目录」解析 resources/*）
  install -Dm755 "$startdir/client/src-tauri/target/release/sayit" "$_appdir/sayit"
  mkdir -p "$_appdir/resources"
  cp -r "$startdir/client/src-tauri/resources/." "$_appdir/resources/"
  install -d "$pkgdir/usr/bin"
  ln -s /usr/lib/sayit/sayit "$pkgdir/usr/bin/sayit"

  # 图标与应用入口
  local _icons="$startdir/client/src-tauri/icons"
  install -Dm644 "$_icons/32x32.png" "$pkgdir/usr/share/icons/hicolor/32x32/apps/sayit.png"
  install -Dm644 "$_icons/128x128.png" "$pkgdir/usr/share/icons/hicolor/128x128/apps/sayit.png"
  install -Dm644 "$_icons/128x128@2x.png" "$pkgdir/usr/share/icons/hicolor/256x256/apps/sayit.png"
  install -d "$pkgdir/usr/share/applications"
  cat > "$pkgdir/usr/share/applications/com.sayit.app.desktop" <<'EOF'
[Desktop Entry]
Type=Application
Name=SayIt
GenericName=语音输入
Comment=随口说，出色写。用说话代替打字，AI 实时把口语变成书面表达。
Exec=/usr/bin/sayit
Icon=sayit
Categories=Utility;AudioVideo;Accessibility;
StartupWMClass=sayit
Terminal=false
EOF
  # cat 写出的文件权限跟 umask 走：umask 077 时 .desktop 变成 600，
  # 桌面环境就找不到启动项。
  chmod 644 "$pkgdir/usr/share/applications/com.sayit.app.desktop"

  # fcitx5-sayit 桥接插件（系统 addon 目录）
  install -Dm755 "$startdir/addons/fcitx5-sayit/build/libfcitx5sayit.so" \
    "$pkgdir/usr/lib/fcitx5/libfcitx5sayit.so"
  install -Dm644 "$startdir/addons/fcitx5-sayit/build/sayit.conf" \
    "$pkgdir/usr/share/fcitx5/addon/sayit.conf"
}
