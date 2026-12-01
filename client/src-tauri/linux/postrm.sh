#!/bin/sh
set -e
# RPM/deb 卸载后：本包安装的 fcitx5 桥接插件文件已随包删除，
# 运行中的 fcitx5 仍持有已删除的模块，下次输入法重启时会自动消失，无需动作。
# deb 传 remove / purge，rpm 传 0；只在这两种卸载场景提示（升级传 1 / upgrade）。
case "${1:-}" in
    0|remove|purge) ;;
    *) exit 0 ;;
esac

if command -v fcitx5 >/dev/null 2>&1; then
    echo "SayIt: fcitx5 桥接插件已移除，重启输入法（注销重新登录，或在系统设置里重选一次）后生效。"
fi
exit 0
