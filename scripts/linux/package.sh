#!/usr/bin/env bash
# 一键构建 SayIt 的 Linux 发布产物（deb / AppImage / Arch 包）。
#
# 用法：
#   scripts/linux/package.sh            # deb + AppImage（默认，等价 npm run tauri build）
#   scripts/linux/package.sh deb        # 只出 deb
#   scripts/linux/package.sh rpm        # 只出 rpm（纯 Rust 生成，不需要 rpmbuild）
#   scripts/linux/package.sh appimage   # 只出 AppImage
#   scripts/linux/package.sh pacman     # 只生成 AUR 材料（tar.gz + PKGBUILD + .SRCINFO）
#   scripts/linux/package.sh arch       # Arch 包：tauri pacman → makepkg，一次出 .pkg.tar.zst
#   scripts/linux/package.sh arch-src   # Arch 包：仓库根 PKGBUILD 源码编译（开发者用）
#   scripts/linux/package.sh all        # deb + rpm + AppImage + arch
#
# 为什么要这个脚本：AppImage 的打包链有四个上游下载点（AppRun、linuxdeploy、
# linuxdeploy-plugin-appimage、type2 runtime），国内直连 GitHub 常被 TLS 重置；
# 而 tauri-bundler 只认缓存与 linuxdeploy-plugin-appimage 的 LDAI_RUNTIME_FILE，
# 出错信息还只报 "failed to run linuxdeploy"。脚本把它们一次性预置好。
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
CLIENT="$REPO_ROOT/client"
LOCAL_BIN="$HOME/.local/bin"
# `-` 而不是 `:-`：显式 `GH_PROXY=` 表示「只直连」，不能被默认值覆盖。
GH_PROXY="${GH_PROXY-https://ghfast.top/}"
if [ -n "$GH_PROXY" ] && [ "${GH_PROXY%/}" = "$GH_PROXY" ]; then
    GH_PROXY="$GH_PROXY/"
fi

say() { printf '\033[1m[package]\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33m[package]\033[0m %s\n' "$*" >&2; }

# 退出（含 Ctrl-C / 构建失败）时清掉半成品与临时目录，别把几百 MB 留在磁盘上。
TMP_DIRS=()
cleanup() {
    local dir
    for dir in "${TMP_DIRS[@]}"; do
        rm -rf "$dir"
    done
    # 只清我们自己下载的目录：以前对整个 ~/.cache 做 `find -name '*.part' -delete`，
    # 会把别的程序的半成品一起删掉；且缓存回退到仓库内时那个目录反而没清。
    for dir in "${TAURI_CACHE:-}" "$REPO_ROOT/.cache-tauri"; do
        if [ -n "$dir" ] && [ -d "$dir" ]; then
            find "$dir" -maxdepth 3 -name '*.part' -type f -delete 2>/dev/null || true
        fi
    done
}
# 信号里显式退出：trap 函数返回后不退出的话，脚本会在信号处理后继续跑。
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM


# 受限环境（沙箱/只读 HOME）兜底：缓存目录不可写时退到仓库内部，
# tauri-bundler 的工具缓存与 cargo registry 都跟着走，构建仍能完成。
CACHE_BASE="${XDG_CACHE_HOME:-$HOME/.cache}"
# 先建再判：全新的 HOME（容器/CI）里 ~/.cache 还不存在，直接判 -w 会误报不可写。
mkdir -p "$CACHE_BASE" 2>/dev/null || true
if [ ! -w "$CACHE_BASE" ]; then
    export XDG_CACHE_HOME="$REPO_ROOT/.cache-tauri"
    mkdir -p "$XDG_CACHE_HOME"
    warn "缓存目录不可写，改用 $XDG_CACHE_HOME"
fi
if [ ! -w "${CARGO_HOME:-$HOME/.cargo}" ]; then
    export CARGO_HOME="$REPO_ROOT/.cargo-home"
    if [ ! -d "$CARGO_HOME" ]; then
        mkdir -p "$CARGO_HOME"
        cp -r "$HOME/.cargo/registry" "$CARGO_HOME/" 2>/dev/null || true
    fi
    warn "cargo home 不可写，改用 $CARGO_HOME"
fi
# 必须在自愈之后解析：tauri-bundler 的工具缓存跟着 XDG_CACHE_HOME 走。
TAURI_CACHE="${XDG_CACHE_HOME:-$HOME/.cache}/tauri"
# set -e 下 `[ cond ] && cmd` 在条件为假时会返回 1 并让脚本直接退出，必须用 if。
if [ "$#" -eq 0 ]; then
    TARGETS=(deb appimage)
else
    TARGETS=("$@")
fi


sha256_of() {
    sha256sum "$1" | cut -d' ' -f1 | tr 'a-f' 'A-F'
}

download() { # url dest [sha256]
    local url="$1" dest="$2" sha="${3:-}" tmp="$2.part"
    mkdir -p "$(dirname "$dest")"
    # 显式 GH_PROXY= 时只直连；否则先代理再兜底镜像，最后直连。
    local prefixes=()
    if [ -n "$GH_PROXY" ]; then
        prefixes=("$GH_PROXY" "https://gh-proxy.com/")
    fi
    prefixes+=("")
    for prefix in "${prefixes[@]}"; do
        say "下载 ${prefix:+$prefix}${url#https://}"
        if curl -fsSL --connect-timeout 10 --max-time 300 "${prefix}${url}" -o "$tmp" \
            && [ "$(stat -c%s "$tmp")" -gt 1024 ]; then
            if [ -n "$sha" ]; then
                local got
                got="$(sha256_of "$tmp")"
                if [ "$got" != "$sha" ]; then
                    # 这些工具和 runtime 会被直接执行/打进产物，哈希不符一律拒收。
                    warn "哈希不匹配，已丢弃：$url（期望 $sha，实际 $got）"
                    rm -f "$tmp"
                    continue
                fi
            fi
            mv "$tmp" "$dest"
            return 0
        fi
        rm -f "$tmp"
    done
    warn "下载失败：$url"
    return 1
}

# 确保目标文件存在且哈希正确；命中缓存也重算一次哈希。
#
# 以前缓存命中只看 `-x`/`-s`，被截断或换过的缓存会一直用下去——而这三个产物
# 是构建期直接执行的（linuxdeploy / AppRun）或打进 AppImage 的 runtime。
ensure_file() { # url dest sha256 [exec]
    local url="$1" dest="$2" sha="$3" mode="${4:-}"
    if [ -f "$dest" ] && [ "$(sha256_of "$dest")" = "$sha" ]; then
        if [ -n "$mode" ]; then
            chmod +x "$dest"
        fi
        return 0
    fi
    if [ -f "$dest" ]; then
        warn "缓存文件哈希不符，重新下载：$dest"
        rm -f "$dest"
    fi
    download "$url" "$dest" "$sha" || return 1
    if [ -n "$mode" ]; then
        chmod +x "$dest"
    fi
}

# tauri 2.13 起 deb/rpm/pacman 都会 ship 一个 GStreamer 插件（asset:// 音视频），
# 打包时从 GitHub 下载；国内直连会 probe 失败并让整个 bundle 中断。这里预置。
GST_URL="https://github.com/tauri-apps/tauri-gstreamer-plugin/releases/download/gst-plugin-tauri-v0.0.2/libgsttauriasset-x86_64.so"
GST_SHA256="7E94585BD146E20022DF4FEE574F10967840BAE9DED3B5099A13B182CDB0D2F8"

# AppImage 工具链。全部固定上游版本并校验 SHA-256：这些产物会在构建期直接执行
# （linuxdeploy / AppRun）或被打进 AppImage（runtime），没有校验等于把下载链路上
# 任何人都能替换成任意代码。
#
# 更新上游版本时同步替换 URL 与哈希：
#   curl -fsSL <url> | sha256sum | tr 'a-f' 'A-F'
# runtime 用的是 AppImage 的 `continuous` 标签，上游重新发布会改变哈希——届时按上面
# 的命令重算并更新，脚本会明确报「哈希不匹配」而不是静默使用。
PATCHELF_URL="https://github.com/NixOS/patchelf/releases/download/0.17.2/patchelf-0.17.2-x86_64.tar.gz"
PATCHELF_SHA256="A3FB9C1DE3512BC91F27CC47297D6D6CF208ADEE9B64ED719130DA59AC13E26B"
APPRUN_URL="https://github.com/tauri-apps/binary-releases/releases/download/apprun-old/AppRun-x86_64"
APPRUN_SHA256="F30140A43A0A59E46DB21BDEFDF749B9E9F2C6946E92AFABBACF98B8AE73FB4F"
LINUXDEPLOY_URL="https://github.com/tauri-apps/binary-releases/releases/download/linuxdeploy-07333c6/linuxdeploy-x86_64.AppImage"
LINUXDEPLOY_SHA256="36A2D7E274D12E1050D0E9ECFE11D339ED54720B2BEC464C286D53F8B07F5C62"
RUNTIME_URL="https://github.com/AppImage/type2-runtime/releases/download/continuous/runtime-x86_64"
RUNTIME_SHA256="617AA77314D57C8B8E4FAE9C3F0B35AF7B30D5529CB69E98F64F92510ED98A46"

prepare_gst_plugin() {
    local dest="$TAURI_CACHE/gstreamer-1.0/x86_64/libgsttauriasset.so"
    say "预置 GStreamer 插件（asset:// 音视频所需）"
    ensure_file "$GST_URL" "$dest" "$GST_SHA256"
}

prepare_appimage_tools() {
    say "准备 AppImage 工具链（缓存 $TAURI_CACHE）"

    # 先放开 $LOCAL_BIN：上一次运行装好的 patchelf 在那里，不先 export 就会
    # `command -v` 查不到而每次重新下载解包。
    export PATH="$LOCAL_BIN:$PATH"

    # patchelf：bundler 改 rpath 必需，发行版未必预装；装静态版到 ~/.local/bin。
    if ! command -v patchelf >/dev/null 2>&1; then
        mkdir -p "$LOCAL_BIN"
        # 解压到临时目录再取出二进制：直接在 ~/.local/bin 里解包再 rm -rf
        # "$LOCAL_BIN/bin" / share 会误删用户自己已有的同名目录。
        local tmp
        tmp="$(mktemp -d)"
        TMP_DIRS+=("$tmp")
        if download "$PATCHELF_URL" "$tmp/patchelf.tar.gz" "$PATCHELF_SHA256" \
           && tar xzf "$tmp/patchelf.tar.gz" -C "$tmp" \
           && install -m 755 "$tmp/bin/patchelf" "$LOCAL_BIN/patchelf"; then
            rm -rf "$tmp"
        else
            rm -rf "$tmp"
            warn "patchelf 安装失败（AppImage 打包需要它）"
            return 1
        fi
    fi
    # AppRun / linuxdeploy：tauri-bundler 各自的下载点（tools_directory = cache/tauri）。
    ensure_file "$APPRUN_URL" "$TAURI_CACHE/AppRun-x86_64" "$APPRUN_SHA256" exec || return 1
    ensure_file "$LINUXDEPLOY_URL" "$TAURI_CACHE/linuxdeploy-x86_64.AppImage" "$LINUXDEPLOY_SHA256" exec || return 1

    # type2 runtime：linuxdeploy-plugin-appimage 在打包阶段自行下载，失败时报
    # "Failed to download runtime: server returned status code 0"。用 LDAI_RUNTIME_FILE
    # 指向本地文件可完全绕过它（插件支持该环境变量）。
    ensure_file "$RUNTIME_URL" "$TAURI_CACHE/runtime-x86_64" "$RUNTIME_SHA256" exec || return 1
    export LDAI_RUNTIME_FILE="$TAURI_CACHE/runtime-x86_64"
    say "工具链就绪：patchelf=$(command -v patchelf) runtime=$LDAI_RUNTIME_FILE"
}

build_addon() {
    local build="$REPO_ROOT/addons/fcitx5-sayit/build"
    # 不做 mtime 判断：只看 dbus_bridge.cpp 会漏掉头文件 / sayit_addon.cpp / CMakeLists
    # 的改动，打出旧的 .so。cmake 本身是增量构建，无条件调用没有额外成本。
    say "构建 fcitx5-sayit 桥接插件"
    cmake -S "$REPO_ROOT/addons/fcitx5-sayit" -B "$build" >/dev/null
    cmake --build "$build" >/dev/null
}

build_tauri() {
    local bundles="$1"
    say "构建 Tauri bundle：$bundles"
    ( cd "$CLIENT" && npm run tauri build -- --bundles "$bundles" )
}

# AUR 发布材料：tauri 生成 tar.gz + PKGBUILD + .SRCINFO（包名 say-it-bin）。
build_pacman() {
    build_addon
    prepare_gst_plugin
    build_tauri pacman
    say "AUR 材料：$CLIENT/src-tauri/target/release/bundle/pacman/"
}

# 用 tauri 已生成的 PKGBUILD + 预编译归档跑 makepkg，得到 .pkg.tar.zst。
build_arch_from_bundle() {
    local dir="$CLIENT/src-tauri/target/release/bundle/pacman"
    if [ ! -f "$dir/PKGBUILD" ]; then
        warn "缺少 $dir/PKGBUILD：先跑 pacman 目标（tauri bundle 生成）"
        return 1
    fi
    if ! command -v makepkg >/dev/null 2>&1; then
        warn "找不到 makepkg（需要 Arch 系的 pacman 包管理器）"
        return 1
    fi
    # 受限沙箱（seccomp 拦 chown）下 cp -a 保留所有权会失败；正常桌面环境不需要。
    sed -i 's|cp -a "\$srcdir/data/\." "\$pkgdir/"|cp -a --no-preserve=ownership "$srcdir/data/." "$pkgdir/"|' "$dir/PKGBUILD"
    say "makepkg（$dir）"
    ( cd "$dir" && makepkg -f )
}

# Arch 包：先生成 AUR 材料，再跑 makepkg。
build_arch() {
    build_pacman
    build_arch_from_bundle
}

# 源码编译版（仓库根 PKGBUILD）：给开发者/本地自用，或改造成 AUR 的 -git 包。
build_arch_src() {
    if ! command -v makepkg >/dev/null 2>&1; then
        warn "找不到 makepkg（需要 Arch 系的 pacman 包管理器）"
        return 1
    fi
    if [ ! -f "$REPO_ROOT/PKGBUILD" ]; then
        warn "仓库根缺少 PKGBUILD"
        return 1
    fi
    say "构建 Arch 包（仓库根 PKGBUILD，源码编译）"
    ( cd "$REPO_ROOT" && makepkg -f )
}

for target in "${TARGETS[@]}"; do
    case "$target" in
        pacman)
            build_pacman
            ;;
        arch|pkg)
            build_arch
            ;;
        arch-src)
            build_arch_src
            ;;
        deb)
            build_addon
            prepare_gst_plugin
            build_tauri deb
            ;;
        rpm)
            # tauri-bundler 用纯 Rust 的 rpm crate 直接生成，无需 rpmbuild/rpm-tools。
            build_addon
            prepare_gst_plugin
            build_tauri rpm
            ;;
        appimage)
            build_addon
            prepare_appimage_tools
            build_tauri appimage
            ;;
        all)
            build_addon
            prepare_appimage_tools
            prepare_gst_plugin
            # 四种 bundle 一次 cargo build 出齐：pacman 以前由 build_arch 单独再编一次，
            # rpm+deb+AppImage+pacman 的 all 要跑两遍完整 release 构建。
            build_tauri appimage,deb,rpm,pacman
            build_arch_from_bundle
            ;;
        *)
            warn "未知目标：$target（可用：deb rpm pacman appimage arch arch-src all）"
            exit 2
            ;;
    esac
done

say "完成。产物："
ls -1 "$CLIENT/src-tauri/target/release/bundle/deb/"*.deb 2>/dev/null || true
ls -1 "$CLIENT/src-tauri/target/release/bundle/appimage/"*.AppImage 2>/dev/null || true
ls -1 "$CLIENT/src-tauri/target/release/bundle/rpm/"*.rpm 2>/dev/null || true
ls -1 "$CLIENT/src-tauri/target/release/bundle/pacman/"*.pkg.tar.zst 2>/dev/null || true
ls -1 "$REPO_ROOT"/*.pkg.tar.zst 2>/dev/null || true
