// SayIt 桥接插件：D-Bus 方法实现。
//
// 五大能力对应 docs/LINUX.md 的 D-Bus 契约：
// CommitText（直接上屏）/ UpdatePreedit（流式预编辑）/ ReplaceSurrounding（选区替换）/
// GetContext（前后文 + 密码框屏蔽）/ SetDictationState（录音期吞 Esc）。
//
// ⚠️ UTF-8 切片：fcitx5 的 surroundingText().cursor()/anchor() 是 Unicode 码点偏移，
// 不是字节偏移。所有切片都先经 charToByteOffset 换算，严禁直接按字节下标 substr。

#include "sayit_addon.h"

#include <fcitx/candidatelist.h>
#include <fcitx/inputpanel.h>
#include <fcitx/text.h>
#include <fcitx-utils/utf8.h>

#include <algorithm>
#include <cstddef>

namespace fcitx {

namespace {

/// 前 n 个码点占多少字节（非法序列就地停住，返回值 ≤ text.size()）。
size_t charToByteOffset(const std::string &text, size_t nChars) {
    size_t byte = 0;
    for (size_t i = 0; i < nChars && byte < text.size(); ++i) {
        const unsigned char c = static_cast<unsigned char>(text[byte]);
        size_t len = 1;
        if ((c & 0xE0) == 0xC0) {
            len = 2;
        } else if ((c & 0xF0) == 0xE0) {
            len = 3;
        } else if ((c & 0xF8) == 0xF0) {
            len = 4;
        }
        if (byte + len > text.size()) {
            break;
        }
        byte += len;
    }
    return byte;
}

/// 取文本前/后 nChars 个码点的子串（码点安全）。
std::string takeChars(const std::string &text, size_t nChars, bool fromEnd) {
    if (text.empty() || nChars == 0) {
        return {};
    }
    const size_t total = fcitx::utf8::length(text);
    // surroundingText 理论上总是合法 UTF-8；万一非法，length 返回 INVALID_LENGTH，
    // 原样返回比按坏码点切片更安全。
    if (total == fcitx::utf8::INVALID_LENGTH || total <= nChars) {
        return text;
    }
    if (fromEnd) {
        return text.substr(charToByteOffset(text, total - nChars));
    }
    return text.substr(0, charToByteOffset(text, nChars));
}

} // namespace

std::tuple<bool, std::string> SayItAddon::ping() {
    // 版本号帮助 SayIt 诊断页确认桥接与 Fcitx5 的版本对应关系。
    return {true, SAYIT_FCITX5_VERSION};
}

std::tuple<bool, std::string> SayItAddon::commitText(const std::string &text) {
    auto *ic = instance_->lastFocusedInputContext();
    if (!ic || !ic->hasFocus()) {
        return {false, "no_focused_ic"};
    }
    // 先重置输入面板（预编辑 / 候选窗），避免提交后残留上一次输入法状态。
    ic->inputPanel().reset();
    ic->commitString(text);
    return {true, "committed"};
}

bool SayItAddon::updatePreedit(const std::string &text, bool active) {
    auto *ic = instance_->lastFocusedInputContext();
    if (!ic || !ic->hasFocus()) {
        return false;
    }
    if (active) {
        Text preedit(text);
        // 预编辑光标停在文本末尾（Text 的 cursor 按字节计，UTF-8 末尾即 size()）。
        preedit.setCursor(text.size());
        ic->inputPanel().setClientPreedit(preedit);
        ic->updatePreedit();
    } else {
        // SayIt 结束流式阶段：清空预编辑。
        ic->inputPanel().setClientPreedit(Text());
        ic->updatePreedit();
    }
    return true;
}

std::tuple<bool, std::string>
SayItAddon::replaceSurrounding(int32_t offset, uint32_t length, const std::string &newText) {
    auto *ic = instance_->lastFocusedInputContext();
    if (!ic || !ic->hasFocus()) {
        return {false, "no_focused_ic"};
    }
    // 前提是目标应用声明支持 surrounding text（Wayland text-input / XIM 会上报）。
    if (!ic->capabilityFlags().test(CapabilityFlag::SurroundingText)) {
        return {false, "unsupported"};
    }
    // offset 相对光标（负 = 光标前），length 为码点数 —— 与 deleteSurroundingText 契约一致。
    ic->deleteSurroundingText(offset, length);
    ic->commitString(newText);
    return {true, "replaced"};
}

std::tuple<bool, std::string, bool, bool, std::string, std::string, std::string>
SayItAddon::getContext() {
    constexpr size_t kMaxBeforeChars = 500;
    constexpr size_t kMaxAfterChars = 200;

    auto *ic = instance_->lastFocusedInputContext();
    if (!ic || !ic->hasFocus()) {
        return {false, "", false, false, "", "", ""};
    }
    const bool isPassword = ic->capabilityFlags().test(CapabilityFlag::Password);
    // 密码框：一律返回空文本，绝不把敏感内容交给 SayIt 发往云端 AI。
    if (isPassword) {
        return {true, ic->program(), true, false, "", "", ""};
    }

    const auto &surrounding = ic->surroundingText();
    const bool hasSurrounding = surrounding.isValid();
    std::string before, selected, after;
    if (hasSurrounding) {
        const std::string &text = surrounding.text();
        const unsigned int cursor = surrounding.cursor();
        const unsigned int anchor = surrounding.anchor();
        const size_t cursorByte = charToByteOffset(text, cursor);
        const size_t anchorByte = charToByteOffset(text, anchor);
        const size_t low = std::min(cursorByte, anchorByte);
        const size_t high = std::max(cursorByte, anchorByte);

        // text_before：光标前最多 500 个码点（从末尾往前取）。
        if (low > 0) {
            before = takeChars(text.substr(0, low), kMaxBeforeChars, true);
        }
        // selected_text：anchor != cursor 时的选区。
        if (high > low) {
            selected = text.substr(low, high - low);
        }
        // text_after：光标后最多 200 个码点（从前往后取）。
        if (cursorByte < text.size()) {
            after = takeChars(text.substr(cursorByte), kMaxAfterChars, false);
        }
    }
    return {true, ic->program(), false, hasSurrounding, before, selected, after};
}

void SayItAddon::setStatus(const std::string &text) {
    auto *ic = instance_->lastFocusedInputContext();
    if (!ic || !ic->hasFocus()) {
        // 区分「没有 IC」与「IC 存在但失焦」，并列出当前真正持有焦点的应用——
        // 用户在 Wayland 下录音时状态显示不出来，靠这条日志定位是谁抢走了焦点。
        if (!ic) {
            FCITX_INFO() << "SayIt SetStatus(" << text << "): lastFocusedInputContext is null";
        } else {
            FCITX_INFO() << "SayIt SetStatus(" << text << "): lastFocused IC unfocused, program="
                         << ic->program();
        }
        instance_->inputContextManager().foreach([&](InputContext *ctx) {
            if (ctx->hasFocus()) {
                FCITX_INFO() << "  currently focused IC: program=" << ctx->program()
                             << " frontend=" << ctx->frontendName();
            }
            return true;
        });
        return;
    }
    auto &panel = ic->inputPanel();
    if (text.empty()) {
        panel.reset();
        // 必须走 updateUserInterface(InputPanel)：updatePreedit() 只刷新预编辑，
        // 不会让 UI 插件重新布局/隐藏候选窗。
        ic->updateUserInterface(UserInterfaceComponent::InputPanel);
        FCITX_INFO() << "SayIt SetStatus: cleared for " << ic->program();
        return;
    }
    auto list = std::make_unique<CommonCandidateList>();
    list->setPageSize(1);
    list->insert(0, std::make_unique<DisplayOnlyCandidateWord>(Text(text)));
    panel.setCandidateList(std::move(list));
    // 不设 preedit：classicui 会把 preedit 和候选各画一行，导致同样的文字显示两遍
    // （用户实测"转写中"出现两行）。候选列表本身已足以让候选窗弹出并定位到光标。
    panel.setPreedit(Text());
    ic->updateUserInterface(UserInterfaceComponent::InputPanel);
    FCITX_INFO() << "SayIt SetStatus(" << text << ") shown for " << ic->program()
                 << " candidates=" << panel.candidateList()->size();
}

void SayItAddon::setDictationState(bool recording, bool interceptEscape) {
    dictationActive_ = recording;
    interceptEscape_ = interceptEscape;
    // 每次调用都刷新时间戳（前端在录音/卡片生命周期内会续期）。
    dictationArmedAt_ = std::chrono::steady_clock::now();
}

} // namespace fcitx
