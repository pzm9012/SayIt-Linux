#!/bin/sh
# SayIt 安装后提示（deb / rpm 共用）：fcitx5-sayit 桥接插件已装入系统 addon 目录
# 但运行中的 fcitx5 不会热加载新插件——需要重启输入法。
#
# 刻意不自动执行 `fcitx5 -rd`：maintainer script 以 root 身份运行，在 root 会话里
# 重启 fcitx5 会拉起一个错误的实例（KDE Wayland 下输入法由 KWin 托管，root 进程
# 拿不到用户会话的 Wayland 连接）。只提示，由用户在自己的会话里重启。
set -e

# Debian 传 "configure"（升级同样传 configure），RPM 传 "1"(安装) / "2"(升级)。
# 老版本只判断 configure，导致 RPM 下这条提示永远不出现。
case "${1:-}" in
    configure|1|2) ;;
    *) exit 0 ;;
esac

if command -v fcitx5 >/dev/null 2>&1; then
    echo "SayIt: Fcitx5 桥接插件已安装（插件目录随发行版不同：Debian 为"
    echo "      /usr/lib/<multiarch>/fcitx5，Fedora/RHEL 为 /usr/lib64/fcitx5）。"
    echo "      请重启输入法以加载：注销重新登录，或在系统设置里重选一次输入法。"
fi

exit 0
