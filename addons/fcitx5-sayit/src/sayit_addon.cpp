// SayIt 桥接插件：构造 / 析构 / 事件挂接 / 工厂。

#include "sayit_addon.h"

#include <fcitx/addonfactory.h>
#include <fcitx/inputcontext.h>
#include <fcitx-utils/log.h>

namespace fcitx {

namespace {
constexpr const char *kBusName = "org.sayit.Fcitx5Bridge";
constexpr const char *kObjectPath = "/org/sayit/Fcitx5Bridge";
constexpr const char *kInterface = "org.sayit.Fcitx5Bridge1";
} // namespace

SayItAddon::SayItAddon(Instance *instance) : instance_(instance) {
    auto *bus = dbus()->call<IDBusModule::bus>();
    // ReplaceExisting：插件重启（fcitx5 -rd）后旧名字被立即接管，SayIt 不用等清理。
    bus->requestName(kBusName, dbus::RequestNameFlag::ReplaceExisting);
    bus->addObjectVTable(kObjectPath, kInterface, *this);
    FCITX_INFO() << "SayIt bridge addon installed: " << kBusName << kObjectPath;

    // 录音期间的 Esc 吞键：SayIt 通过 SetDictationState(true, true) 布防，
    // 命中后 filterAndAccept（按键不进编辑器）并广播信号，SayIt 侧转成取消动作。
    watchKey_ = instance_->watchEvent(
        EventType::InputContextKeyEvent, EventWatcherPhase::Default,
        [this](Event &event) {
            if (!dictationActive_ || !interceptEscape_) {
                return;
            }
            // 超时自愈：SayIt 崩溃/被 kill 后不会有人调 SetDictationState(false)，
            // 若不设兜底，Esc 会被永久吞掉（终端里按 Esc 完全失效）。
            // 前端在录音与结果卡生命周期内会周期性续期，正常使用不会误到期。
            if (std::chrono::steady_clock::now() - dictationArmedAt_ > kDictationTtl) {
                dictationActive_ = false;
                interceptEscape_ = false;
                FCITX_WARN() << "SayIt: dictation intercept expired (no renew), "
                                "stop swallowing Escape";
                return;
            }
            auto &keyEvent = static_cast<KeyEvent &>(event);
            if (keyEvent.isRelease()) {
                return;
            }
            if (keyEvent.key().check(FcitxKey_Escape)) {
                keyEvent.filterAndAccept();
                hotkeyTriggered("escape_cancel");
            }
        });

    // 焦点离开：记录是哪个程序、什么时候。排查「录音期间目标应用丢失输入上下文」
    // 时，这条能直接指出失焦发生的时刻与来源。
    instance_->watchEvent(
        EventType::InputContextFocusOut, EventWatcherPhase::Default,
        [this](Event &event) {
            auto *ic = static_cast<InputContextEvent &>(event).inputContext();
            if (!ic) {
                return;
            }
            FCITX_INFO() << "SayIt: input context focus OUT program=" << ic->program()
                         << " frontend=" << ic->frontendName();
            focusChanged(ic->program(), false);
        });

    // 聚焦程序变化：SayIt 借此刷新 AppContext 以匹配按应用 AI 规则。
    watchFocus_ = instance_->watchEvent(
        EventType::InputContextFocusIn, EventWatcherPhase::Default,
        [this](Event &event) {
            auto *ic = static_cast<InputContextEvent &>(event).inputContext();
            if (!ic) {
                return;
            }
            focusChanged(ic->program(), ic->capabilityFlags().test(CapabilityFlag::Password));
        });
}

SayItAddon::~SayItAddon() {
    watchKey_.reset();
    watchFocus_.reset();
    if (auto *bus = dbus()->call<IDBusModule::bus>()) {
        bus->releaseName(kBusName);
    }
}

// ── 工厂注册 ──

class SayItAddonFactory : public AddonFactory {
public:
    AddonInstance *create(AddonManager *manager) override {
        FCITX_UNUSED(manager);
        return new SayItAddon(manager->instance());
    }
};

FCITX_ADDON_FACTORY(SayItAddonFactory);

} // namespace fcitx
