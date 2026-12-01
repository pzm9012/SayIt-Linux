// SayIt ↔ Fcitx5 桥接插件：D-Bus 对象 org.sayit.Fcitx5Bridge1 的定义。
//
// SayIt（Rust，zbus 客户端）通过 Session D-Bus 调用本插件，实现：
// - CommitText：绕开 IME 状态直接上屏（无乱码、无吞字）；
// - UpdatePreedit：流式 ASR 的实时预编辑；
// - GetContext：光标前后文 / 选区 / 密码框信号（密码框一律返回空文本）；
// - ReplaceSurrounding：替换光标附近文本（AI 整理场景）；
// - SetDictationState：录音期间吞掉 Esc（取消不向编辑器漏键）。
// 信号：HotkeyTriggered（吞键命中）、FocusChanged（前台程序变化）。
//
// 实现拆分：本头文件放类定义与 D-Bus 签名；sayit_addon.cpp 放构造 / 事件挂接 /
// 工厂；dbus_bridge.cpp 放各方法的实现（UTF-8 码点安全切片在后者）。

#pragma once

#include "dbus_public.h"
#include <fcitx/addoninstance.h>
#include <fcitx/addonmanager.h>
#include <fcitx/event.h>
#include <fcitx/instance.h>
#include <fcitx-utils/capabilityflags.h>
#include <fcitx-utils/dbus/bus.h>
#include <fcitx-utils/dbus/message.h>
#include <fcitx-utils/dbus/objectvtable.h>
#include <fcitx-utils/dbus/servicewatcher.h>
#include <fcitx-utils/handlertable.h>
#include <chrono>
#include <string>
#include <tuple>

namespace fcitx {

class SayItAddon : public AddonInstance, public dbus::ObjectVTable<SayItAddon> {
public:
    SayItAddon(Instance *instance);
    ~SayItAddon() override;

private:
    // 依赖 dbus 模块拿 session bus（dbus_public.h 生成的访问器）。
    FCITX_ADDON_DEPENDENCY_LOADER(dbus, instance_->addonManager());

    // ── D-Bus 方法（签名见各实现，与方法名对应）──
    // Ping () -> (bs)：健康检查。
    std::tuple<bool, std::string> ping();
    // CommitText (s) -> (bs)：提交文本到当前聚焦输入框。
    std::tuple<bool, std::string> commitText(const std::string &text);
    // UpdatePreedit (sb) -> (b)：流式预编辑。
    bool updatePreedit(const std::string &text, bool active);
    // ReplaceSurrounding (ius) -> (bs)：删除光标附近文本并提交新文本。
    std::tuple<bool, std::string> replaceSurrounding(int32_t offset, uint32_t length,
                                                     const std::string &newText);
    // GetContext () -> (bsbbsssb)：hasFocus, program, isPassword, hasSurrounding,
    // textBefore, selectedText, textAfter, selectionTruncated。
    // isPassword（或 Sensitive）时文本字段一律为空。
    std::tuple<bool, std::string, bool, bool, std::string, std::string, std::string, bool>
    getContext();
    // SetDictationState (bbs)：录音状态、是否吞 Esc、调用方的唯一总线名。
    // 唯一名用来监听 SayIt 自己是否还活着——进程崩溃时立刻解除吞键，不必等 TTL。
    void setDictationState(bool recording, bool interceptEscape, const std::string &peer);
    // SetStatus (s)：在 fcitx5 自己的候选栏/预编辑区显示 SayIt 状态
    // （"🎤 录音中" / "✨ 转写中"）。空串清除。
    // 为什么不用悬浮窗：Wayland 下任何 toplevel 窗口 show 时都会被合成器激活，
    // 抢走目标应用的输入焦点，fcitx5 随即关掉它的输入上下文，导致上屏失败。
    // 候选栏属于输入法自身 UI，不参与焦点竞争。
    void setStatus(const std::string &text);

    FCITX_OBJECT_VTABLE_METHOD(ping, "Ping", "", "bs");
    FCITX_OBJECT_VTABLE_METHOD(commitText, "CommitText", "s", "bs");
    FCITX_OBJECT_VTABLE_METHOD(updatePreedit, "UpdatePreedit", "sb", "b");
    FCITX_OBJECT_VTABLE_METHOD(replaceSurrounding, "ReplaceSurrounding", "ius", "bs");
    FCITX_OBJECT_VTABLE_METHOD(getContext, "GetContext", "", "bsbbsssb");
    FCITX_OBJECT_VTABLE_METHOD(setDictationState, "SetDictationState", "bbs", "");
    FCITX_OBJECT_VTABLE_METHOD(setStatus, "SetStatus", "s", "");

    // ── D-Bus 信号 ──
    // HotkeyTriggered (s)：录音期拦截到的按键（"escape_cancel"）等。
    FCITX_OBJECT_VTABLE_SIGNAL(hotkeyTriggered, "HotkeyTriggered", "s");
    // FocusChanged (sb)：聚焦输入上下文的程序与密码框标志。
    FCITX_OBJECT_VTABLE_SIGNAL(focusChanged, "FocusChanged", "sb");

    // 事件挂接句柄（析构时释放）。**必须存成成员**：watchEvent 返回的
    // unique_ptr 一旦在语句结束析构，回调就当场注销，等于没注册。
    std::unique_ptr<HandlerTableEntry<EventHandler>> watchKey_;
    std::unique_ptr<HandlerTableEntry<EventHandler>> watchFocusIn_;
    std::unique_ptr<HandlerTableEntry<EventHandler>> watchFocusOut_;

    Instance *instance_;
    /// D-Bus 名字是否已占用（析构时据此 releaseName）。
    bool namedOnBus_ = false;
    /// 名字与 vtable 是否**都**注册成功（供日志/诊断判断桥是否可用）。
    bool dbusRegistered_ = false;
    /// 监听调用方（SayIt）唯一总线名：进程消失 → 立即解除吞键。
    std::unique_ptr<dbus::ServiceWatcher> peerWatcher_;
    std::unique_ptr<dbus::ServiceWatcherEntry> peerWatch_;
    std::string watchedPeer_;
    bool dictationActive_ = false;
    bool interceptEscape_ = false;
    /// 上一次 Esc 按下被我们吞掉了：配对的抬起也要吞。
    bool swallowedEscapePress_ = false;
    /// 最近一次收到 SetDictationState 的时间。用于超时自愈：SayIt 崩溃/被 kill
    /// 后没人调 SetDictationState(false)，不能让 Esc 被永久吞掉。
    std::chrono::steady_clock::time_point dictationArmedAt_{};
    /// 拦截状态的兜底有效期。正常使用时由前端续期：录音/处理期每秒的 SetStatus、
    /// 结果卡每 8 秒的 setEscapeActionMode 都会刷新它。SayIt 崩溃由 ServiceWatcher
    /// 立即解除，TTL 只兜「状态推送也停了」的情况。
    static constexpr std::chrono::minutes kDictationTtl{3};
};

} // namespace fcitx
