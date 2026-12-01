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

/// 敏感输入框（密码框或应用标记的 Sensitive 字段）：绝不读取、绝不替换。
///
/// 只测 Password 是不够的：终端、sudo 提示等会设置 Sensitive 而不设 Password。
bool isSensitiveInputContext(const InputContext *ic) {
    const auto flags = ic->capabilityFlags();
    return flags.test(CapabilityFlag::Password) || flags.test(CapabilityFlag::Sensitive);
}

/// 前 n 个码点占多少字节（码点偏移 → 字节偏移）。
///
/// 用 fcitx 自己的 UTF-8 实现而不是手写首字节判断：手写版本不校验续字节，
/// 遇到非法序列会按「首字节声明长度」往后跳，切出半个字符。
size_t charToByteOffset(const std::string &text, size_t nChars) {
    if (nChars == 0 || text.empty()) {
        return 0;
    }
    const size_t total = fcitx::utf8::length(text);
    if (total != fcitx::utf8::INVALID_LENGTH && nChars >= total) {
        return text.size();
    }
    const ssize_t bytes = fcitx::utf8::ncharByteLength(text.begin(), nChars);
    if (bytes < 0) {
        return 0;
    }
    return std::min(static_cast<size_t>(bytes), text.size());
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
    if (isSensitiveInputContext(ic)) {
        return {false, "sensitive"};
    }
    if (!ic->capabilityFlags().test(CapabilityFlag::SurroundingText)) {
        return {false, "unsupported"};
    }
    // offset 相对光标（负 = 光标前），length 为码点数 —— 与 deleteSurroundingText 契约一致。
    ic->deleteSurroundingText(offset, length);
    ic->commitString(newText);
    return {true, "replaced"};
}

std::tuple<bool, std::string, bool, bool, std::string, std::string, std::string, bool>
SayItAddon::getContext() {
    constexpr size_t kMaxBeforeChars = 500;
    constexpr size_t kMaxAfterChars = 200;
    /// 选区上限（对齐 Windows 的 SELECTED_TEXT_LIMIT）：超限时丢弃选区并打标，
    /// 既不把整篇文档塞进 D-Bus，也不让「替换选区」误伤。
    constexpr size_t kMaxSelectedChars = 6000;

    auto *ic = instance_->lastFocusedInputContext();
    if (!ic || !ic->hasFocus()) {
        return {false, "", false, false, "", "", "", false};
    }
    const bool isSensitive = isSensitiveInputContext(ic);
    // 敏感框：一律返回空文本，绝不把内容交给 SayIt 发往云端 AI。
    if (isSensitive) {
        return {true, ic->program(), true, false, "", "", "", false};
    }

    const auto &surrounding = ic->surroundingText();
    // 非法 UTF-8 直接当「没有前后文」：原样返回会破坏 D-Bus 的 `s` 类型，
    // 整条回复失败，SayIt 侧拿不到任何上下文。
    const bool hasSurrounding = surrounding.isValid() && fcitx::utf8::validate(surrounding.text());
    std::string before, selected, after;
    bool selectionTruncated = false;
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
        // selected_text：anchor != cursor 时的选区（超过上限就丢弃并打标）。
        if (high > low) {
            std::string candidate = text.substr(low, high - low);
            const size_t selectedChars = fcitx::utf8::length(candidate);
            if (selectedChars != fcitx::utf8::INVALID_LENGTH && selectedChars <= kMaxSelectedChars) {
                selected = std::move(candidate);
            } else {
                selectionTruncated = true;
            }
        }
        // text_after：选区之后最多 200 个码点（从前往后取）。
        // 必须从 high（选区右端）而不是 cursorByte 切：反向选区（Shift+Left，
        // cursor < anchor）时 cursorByte 在选区左边，切出来的 after 会把
        // selected_text 原样再拼一遍，模型/云端同一段文字收到两次。
        if (high < text.size()) {
            after = takeChars(text.substr(high), kMaxAfterChars, false);
        }
    }
    return {true, ic->program(), false, hasSurrounding, before, selected, after,
            selectionTruncated};
}

void SayItAddon::setStatus(const std::string &text) {
    // 录音/处理期间前端每秒推一次状态，这里顺带续期 Esc 拦截。
    // 否则免提最长 5 分钟的录音会在第 3 分钟静默失去 Esc 取消（TTL 到期），
    // 而 SayIt 只在 Esc 模式**变化**时调 SetDictationState，录音中途不会续期。
    if (dictationActive_ && interceptEscape_) {
        dictationArmedAt_ = std::chrono::steady_clock::now();
    }

    auto *ic = instance_->lastFocusedInputContext();
    if (!ic || !ic->hasFocus()) {
        // 区分「没有 IC」与「IC 存在但失焦」，并列出当前真正持有焦点的应用——
        // 用户在 Wayland 下录音时状态显示不出来，靠这条日志定位是谁抢走了焦点。
        if (!ic) {
            FCITX_DEBUG() << "SayIt SetStatus(" << text << "): lastFocusedInputContext is null";
        } else {
            FCITX_DEBUG() << "SayIt SetStatus(" << text << "): lastFocused IC unfocused, program="
                         << ic->program();
        }
        instance_->inputContextManager().foreach([&](InputContext *ctx) {
            if (ctx->hasFocus()) {
                FCITX_DEBUG() << "  currently focused IC: program=" << ctx->program()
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
        FCITX_DEBUG() << "SayIt SetStatus: cleared for " << ic->program();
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
    auto *candidateList = panel.candidateList().get();
    FCITX_DEBUG() << "SayIt SetStatus(" << text << ") shown for " << ic->program()
                 << " candidates=" << (candidateList ? candidateList->size() : 0);
}

void SayItAddon::setDictationState(bool recording, bool interceptEscape,
                                  const std::string &peer) {
    dictationActive_ = recording;
    interceptEscape_ = interceptEscape;
    // 每次调用都刷新时间戳（前端在录音/卡片生命周期内会续期）。
    dictationArmedAt_ = std::chrono::steady_clock::now();

    // 监听调用方的唯一总线名：SayIt 被 kill -9 或崩溃时没机会发
    // SetDictationState(false)，只靠 TTL 会让 Esc 被吞好几分钟。
    if (peer.empty() || peer == watchedPeer_ || !peerWatcher_) {
        return;
    }
    watchedPeer_ = peer;
    peerWatch_ = peerWatcher_->watchService(
        peer, [this](const std::string &, const std::string &, const std::string &newOwner) {
            // 注册时先回调一次当前 owner；只有 owner 变成空串才是「调用方没了」。
            if (!newOwner.empty()) {
                return;
            }
            if (!dictationActive_ && !interceptEscape_) {
                return;
            }
            dictationActive_ = false;
            interceptEscape_ = false;
            // 调用方没了就没人会再处理配对抬起，脏标志必须一起清。
            swallowedEscapePress_ = false;
            FCITX_INFO() << "SayIt: caller exited; dictation intercept cleared";
        });
}

} // namespace fcitx
