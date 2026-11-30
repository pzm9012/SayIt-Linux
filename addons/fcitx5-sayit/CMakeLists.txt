cmake_minimum_required(VERSION 3.20)
project(fcitx5-sayit VERSION 0.1.0 LANGUAGES CXX)

# 依赖：Fcitx5Core（AddonInstance / Instance / InputContext）、Fcitx5Module 的 dbus 模块
#（提供 session bus，最低 5.0.0，与 data/sayit.conf.in 的 Addon/Dependencies 一致）。
find_package(Fcitx5Core REQUIRED)
find_package(Fcitx5Module REQUIRED COMPONENTS DBus)

include(GNUInstallDirs)

add_library(fcitx5sayit MODULE
    src/sayit_addon.cpp
    src/dbus_bridge.cpp
)
target_link_libraries(fcitx5sayit PRIVATE Fcitx5::Core Fcitx5::Module::DBus)
# dbus 模块的头（fcitx-module/dbus/dbus_public.h）在 Fcitx5/Module 下，部分发行版的
# Fcitx5::Module::DBus 目标不自动携带这个 include 路径，这里显式补上。
target_include_directories(fcitx5sayit PRIVATE "${FCITX_INSTALL_INCLUDEDIR}/Module")
target_compile_features(fcitx5sayit PRIVATE cxx_std_17)
# Ping 返回 Fcitx5 版本，供 SayIt 诊断页核对桥接与 Fcitx5 版本对应关系。
target_compile_definitions(fcitx5sayit PRIVATE
    SAYIT_FCITX5_VERSION="${Fcitx5Core_VERSION}")

# Addon 注册元数据。Version 由 project 版本填充。
configure_file(data/sayit.conf.in "${CMAKE_CURRENT_BINARY_DIR}/sayit.conf" @ONLY)

install(TARGETS fcitx5sayit
    LIBRARY DESTINATION "${FCITX_INSTALL_ADDONDIR}"
)
install(FILES "${CMAKE_CURRENT_BINARY_DIR}/sayit.conf"
    DESTINATION "${FCITX_INSTALL_PKGDATADIR}/addon"
)

# ── 开发者提示 ──
# 系统安装（默认，需要 root）：
#   cmake -B build && cmake --build build && sudo cmake --install build && fcitx5 -rd
# 验证：busctl --user introspect org.sayit.Fcitx5Bridge /org/sayit/Fcitx5Bridge
