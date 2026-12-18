//! Strings for Voice Message Translator (offline whole-message recording, clipboard audio export,
//! and zero-latency pre-synthesized virtual microphone injection), English and Simplified Chinese.
//! Same keys in both tables, in the same order; a test checks it.

/// English strings.
pub(crate) const EN: &[(&str, &str)] = &[
    ("voicenote.title", "Voice message"),
    ("voicenote.chip.idle", "Ready"),
    ("voicenote.chip.recording", "Recording"),
    ("voicenote.chip.processing", "Translating"),
    ("voicenote.chip.ready", "Audio ready"),
    ("voicenote.chip.previewing", "Previewing"),
    ("voicenote.chip.armed", "Waiting for app"),
    ("voicenote.chip.injecting", "Injecting"),
    ("voicenote.chip.injected", "Done"),
    ("voicenote.delivery", "Delivery mode"),
    ("voicenote.delivery.clipboard", "Clipboard audio (Cmd+V)"),
    ("voicenote.delivery.virtual_mic", "Virtual mic (<50 ms)"),
    (
        "voicenote.delivery.clipboard.desc",
        "Record here, synthesize clean audio with no leading silence, and auto-copy the .m4a file so Cmd+V sends it in WhatsApp, Telegram or WeChat.",
    ),
    (
        "voicenote.delivery.virtual_mic.desc",
        "Pre-synthesize the full translation first, then switch to the virtual mic and inject from 0 ms the moment WhatsApp, Telegram or WeChat starts recording.",
    ),
    ("voicenote.record", "Record"),
    ("voicenote.stop_and_translate", "Stop & translate"),
    ("voicenote.cancel", "Cancel"),
    ("voicenote.clear", "Clear"),
    ("voicenote.copy_file", "Copy audio (Cmd+V)"),
    (
        "voicenote.copied_badge",
        "Audio file copied — press Cmd+V in chat",
    ),
    ("voicenote.reveal_file", "Reveal in Finder"),
    ("voicenote.preview", "Preview"),
    ("voicenote.arm_virtual_mic", "Arm virtual mic"),
    ("voicenote.rearm_virtual_mic", "Inject again"),
    ("voicenote.inject_now", "Play now"),
    ("voicenote.disarm", "Restore mic"),
    ("voicenote.source_label", "You said"),
    ("voicenote.translation_label", "Translation"),
    ("voicenote.duration", "Audio length: {0} s"),
    (
        "voicenote.recording_hint",
        "Speak naturally — stops automatically after a short pause (or release Ctrl+Shift+V if held).",
    ),
    (
        "voicenote.processing_hint",
        "Recognizing, translating and synthesizing with your voice...",
    ),
    (
        "voicenote.armed_hint",
        "Virtual mic is armed. Hold record in WhatsApp / Telegram / WeChat — injection starts automatically within 50 ms.",
    ),
    (
        "voicenote.injecting_hint",
        "Playing translated voice into the virtual mic... Keep holding record until the done chime.",
    ),
    (
        "voicenote.injected_hint",
        "Playback finished — you can release to send now.",
    ),
    (
        "voicenote.empty_hint",
        "Record a voice message here first so your sent audio has zero leading silence and never gets cut off.",
    ),
    (
        "voicenote.space_hint",
        "Global shortcut Ctrl+Shift+V: tap & speak (auto-stops on pause) or hold-to-speak, then hold record in WA / TG",
    ),
];

/// Simplified Chinese strings.
pub(crate) const ZH_CN: &[(&str, &str)] = &[
    ("voicenote.title", "语音条翻译"),
    ("voicenote.chip.idle", "就绪"),
    ("voicenote.chip.recording", "录音中"),
    ("voicenote.chip.processing", "生成中"),
    ("voicenote.chip.ready", "音频已就绪"),
    ("voicenote.chip.previewing", "试听中"),
    ("voicenote.chip.armed", "等待录音"),
    ("voicenote.chip.injecting", "注入中"),
    ("voicenote.chip.injected", "已完成"),
    ("voicenote.delivery", "发送方式"),
    ("voicenote.delivery.clipboard", "剪贴板音频（⌘V 发送）"),
    ("voicenote.delivery.virtual_mic", "虚拟麦零延迟注入"),
    (
        "voicenote.delivery.clipboard.desc",
        "先在这里说完中文，自动合成无开头静音的 .m4a 克隆语音并写入剪贴板，切到 WA / TG / 微信直接 ⌘V 粘贴发送。",
    ),
    (
        "voicenote.delivery.virtual_mic.desc",
        "先预合成完整译文音频，再自动切换虚拟麦；当 WA / TG / 微信按下录音键瞬间（<50ms）从头注入，保留原生语音条气泡。",
    ),
    ("voicenote.record", "开始录音"),
    ("voicenote.stop_and_translate", "停止并生成"),
    ("voicenote.cancel", "取消"),
    ("voicenote.clear", "清空"),
    ("voicenote.copy_file", "复制音频文件（⌘V）"),
    (
        "voicenote.copied_badge",
        "已复制音频文件 — 去聊天窗口按 ⌘V 发送",
    ),
    ("voicenote.reveal_file", "在访达中显示"),
    ("voicenote.preview", "试听"),
    ("voicenote.arm_virtual_mic", "准备虚拟麦注入"),
    ("voicenote.rearm_virtual_mic", "再次注入"),
    ("voicenote.inject_now", "立即注入"),
    ("voicenote.disarm", "取消并恢复麦克风"),
    ("voicenote.source_label", "你说的话"),
    ("voicenote.translation_label", "译文"),
    ("voicenote.duration", "译文音频时长：{0} 秒"),
    (
        "voicenote.recording_hint",
        "直接说话即可，停顿约 0.9 秒自动结束并生成（或长按 Ctrl+Shift+V 说完松手立即生成）。",
    ),
    (
        "voicenote.processing_hint",
        "正在识别、翻译并用你的声纹合成语音……",
    ),
    (
        "voicenote.armed_hint",
        "虚拟麦已接管：直接在 WA / TG / 微信按住录音键即可，检测到录音 50ms 内自动从头注入。",
    ),
    (
        "voicenote.injecting_hint",
        "正在零延迟注入虚拟麦……请保持按住录音键，听到提示音后松手发送。",
    ),
    (
        "voicenote.injected_hint",
        "译文已全部注入完成，现在可以松手发送。",
    ),
    (
        "voicenote.empty_hint",
        "先在这里录完再发，彻底消除开头静音等待与松手截断。",
    ),
    (
        "voicenote.space_hint",
        "全局快捷键 ⌃⇧V：按一下说完自动停（或长按说完松手）→ 听到提示音后去 WA / TG 按住录音到松手全自动",
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_tables_have_the_same_keys_in_the_same_order() {
        let keys = |t: &[(&str, &str)]| t.iter().map(|(k, _)| (*k).to_owned()).collect::<Vec<_>>();
        assert_eq!(keys(EN), keys(ZH_CN));
    }

    #[test]
    fn duration_carries_its_placeholder_in_both_languages() {
        for table in [EN, ZH_CN] {
            let text = table
                .iter()
                .find(|(k, _)| *k == "voicenote.duration")
                .unwrap()
                .1;
            assert!(text.contains("{0}"));
        }
    }
}
