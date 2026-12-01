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
    // dbus 插件在精简安装里可能不可用，两个返回值都必须检查：
    // 直接解引用空指针会把整个 fcitx5 进程带崩（所有应用一起失去输入法）。
    AddonInstance *dbusAddon = dbus();
    if (!dbusAddon) {
        FCITX_ERROR() << "SayIt: dbus addon unavailable; bridge disabled";
    } else if (auto *bus = dbusAddon->call<IDBusModule::bus>()) {
        peerWatcher_ = std::make_unique<dbus::ServiceWatcher>(*bus);
        // ReplaceExisting：插件重启（fcitx5 -rd）后旧名字被立即接管，SayIt 不用等清理。
        const bool named =
            bus->requestName(kBusName, dbus::RequestNameFlag::ReplaceExisting);
        const bool vtable = bus->addObjectVTable(kObjectPath, kInterface, *this);
        namedOnBus_ = named;
        dbusRegistered_ = named && vtable;
        if (dbusRegistered_) {
            FCITX_INFO() << "SayIt bridge addon installed: " << kBusName << kObjectPath;
        } else {
            FCITX_ERROR() << "SayIt: D-Bus registration failed (name=" << named
                          << " vtable=" << vtable << ")";
        }
    } else {
        FCITX_ERROR() << "SayIt: session bus unavailable; bridge disabled";
    }

    // 录音期间的 Esc 吞键：SayIt 通过 SetDictationState(true, true) 布防，
    // 命中后 filterAndAccept（按键不进编辑器）并广播信号，SayIt 侧转成取消动作。
    watchKey_ = instance_->watchEvent(
        EventType::InputContextKeyEvent, EventWatcherPhase::Default,
        [this](Event &event) {
            auto &keyEvent = static_cast<KeyEvent &>(event);

            // 配对的抬起**最先**处理：按下时已发出 escape_cancel，SayIt 会立刻调
            // SetDictationState(false) 解除布防；那次调用若在用户松手之前到达，
            // 下面的早退会让抬起漏给前台，同时把 swallowedEscapePress_ 留成脏值。
            if (keyEvent.isRelease()) {
                if (swallowedEscapePress_ && keyEvent.key().check(FcitxKey_Escape)) {
                    swallowedEscapePress_ = false;
                    keyEvent.filterAndAccept();
                }
                return;
            }

            if (!dictationActive_ || !interceptEscape_) {
                return;
            }
            // 超时自愈：SayIt 崩溃/被 kill 后不会有人调 SetDictationState(false)，
            // 若不设兜底，Esc 会被永久吞掉（终端里按 Esc 完全失效）。
            // 前端在录音与结果卡生命周期内会周期性续期，正常使用不会误到期。
            if (std::chrono::steady_clock::now() - dictationArmedAt_ > kDictationTtl) {
                dictationActive_ = false;
                interceptEscape_ = false;
                swallowedEscapePress_ = false;
                FCITX_WARN() << "SayIt: dictation intercept expired (no renew), "
                                "stop swallowing Escape";
                return;
            }
            if (!keyEvent.key().check(FcitxKey_Escape)) {
                return;
            }
            swallowedEscapePress_ = true;
            keyEvent.filterAndAccept();
            hotkeyTriggered("escape_cancel");
        });

    // 焦点离开：记录是哪个程序、什么时候。排查「录音期间目标应用丢失输入上下文」
    // 时，这条能直接指出失焦发生的时刻与来源。
    watchFocusOut_ = instance_->watchEvent(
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
    watchFocusIn_ = instance_->watchEvent(
        EventType::InputContextFocusIn, EventWatcherPhase::Default,
        [this](Event &event) {
            auto *ic = static_cast<InputContextEvent &>(event).inputContext();
            if (!ic) {
                return;
            }
            const auto flags = ic->capabilityFlags();
            focusChanged(ic->program(),
                         flags.test(CapabilityFlag::Password)
                             || flags.test(CapabilityFlag::Sensitive));
        });
}

SayItAddon::~SayItAddon() {
    watchKey_.reset();
    watchFocusIn_.reset();
    watchFocusOut_.reset();
    peerWatch_.reset();
    peerWatcher_.reset();
    // 只有在构造时真的注册成功才释放：否则会去释放一个从未占用的名字。
    // 名字拿到了但 vtable 注册失败：也要把名字还回去，否则别的实例接管不了。
    if (!namedOnBus_) {
        return;
    }
    AddonInstance *dbusAddon = dbus();
    if (!dbusAddon) {
        return;
    }
    if (auto *bus = dbusAddon->call<IDBusModule::bus>()) {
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
