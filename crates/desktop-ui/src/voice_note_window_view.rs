//! The Voice Message Translator window: dedicated UI for offline whole-message voice translation
//! with Mode 1 (clipboard `.m4a` audio file) and Mode 2 (zero-latency pre-synthesized virtual
//! microphone injection).

use egui::{CornerRadius, Sense, vec2};

use crate::call_view::CallPanel;
use crate::call_window_header::{language_codes, language_name};
use crate::repaint::IDLE_REPAINT_INTERVAL;
use crate::state::UiSettings;
use crate::theme::{Tokens, hairline, layout, radius, size, space};
use crate::voice_note_view::{VoiceNoteDelivery, VoiceNotePanel, VoiceNotePhase, command};
use crate::widgets::{self, ButtonKind, Tone};

fn chip_tone(phase: VoiceNotePhase) -> Tone {
    match phase {
        VoiceNotePhase::Recording | VoiceNotePhase::Injecting => Tone::Warning,
        VoiceNotePhase::Ready | VoiceNotePhase::Injected => Tone::Success,
        VoiceNotePhase::Armed | VoiceNotePhase::Processing | VoiceNotePhase::Previewing => {
            Tone::Warning
        }
        VoiceNotePhase::Idle => Tone::Neutral,
    }
}

/// Space toggles Record / Stop & translate while this window has keyboard focus.
fn handle_keys(ctx: &egui::Context, panel: &VoiceNotePanel, commands: &mut Vec<String>) {
    let focused = ctx.input(|i| i.viewport().focused != Some(false));
    if !focused || ctx.egui_wants_keyboard_input() || ctx.memory(|m| m.focused().is_some()) {
        return;
    }
    if !ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Space)) {
        return;
    }
    if panel.phase == VoiceNotePhase::Recording {
        commands.push(command::STOP.to_owned());
    } else if panel.can_record() {
        commands.push(command::RECORD.to_owned());
    }
}

/// Draw the Voice Message Translator window content; clicked commands are pushed into `commands`.
pub(crate) fn body(
    ui: &mut egui::Ui,
    tk: &Tokens,
    panel: &VoiceNotePanel,
    call: &CallPanel,
    settings: &mut UiSettings,
    commands: &mut Vec<String>,
) {
    handle_keys(ui.ctx(), panel, commands);

    let (own, peer) = language_codes(call, settings);
    let pair = rfa_i18n::t_with(
        "callwin.lang_pair",
        &[&language_name(&own), &language_name(&peer)],
    );

    // Header row: status chip + inline source/target language pickers + swap button when idle/ready.
    ui.horizontal_wrapped(|ui| {
        widgets::chip(
            ui,
            tk,
            chip_tone(panel.phase),
            &rfa_i18n::t(panel.phase.chip_key()),
        );
        if panel.can_record() {
            const LANG_CODES: [&str; 3] = ["zh", "en", "ru"];
            let lang_labels: Vec<String> = LANG_CODES.iter().map(|c| language_name(c)).collect();
            let own_idx = LANG_CODES.iter().position(|c| *c == own).unwrap_or(0);
            let peer_idx = LANG_CODES.iter().position(|c| *c == peer).unwrap_or(1);

            if let Some(i) = widgets::select_named(
                ui,
                tk,
                "voicenote_own_lang",
                104.0,
                &rfa_i18n::t("callwin.own_language"),
                &lang_labels[own_idx],
                &lang_labels,
                own_idx,
            ) {
                let picked = LANG_CODES[i];
                if picked == peer {
                    settings.call_peer_language = own.clone();
                } else if settings.call_peer_language.is_empty() {
                    settings.call_peer_language = peer.clone();
                }
                settings.call_self_language = picked.to_owned();
            }

            ui.label(widgets::text("\u{2192}", size::SECONDARY, tk.secondary));

            if let Some(i) = widgets::select_named(
                ui,
                tk,
                "voicenote_peer_lang",
                104.0,
                &rfa_i18n::t("callwin.peer_language"),
                &lang_labels[peer_idx],
                &lang_labels,
                peer_idx,
            ) {
                let picked = LANG_CODES[i];
                if picked == own {
                    settings.call_self_language = peer.clone();
                } else if settings.call_self_language.is_empty() {
                    settings.call_self_language = own.clone();
                }
                settings.call_peer_language = picked.to_owned();
            }

            if widgets::button_with(
                ui,
                tk,
                ButtonKind::Text,
                &rfa_i18n::t("callwin.swap"),
                layout::CONTROL_HEIGHT_SMALL,
                true,
            )
            .clicked()
            {
                settings.call_self_language = peer;
                settings.call_peer_language = own;
            }
        } else {
            ui.label(widgets::text(pair, size::SECONDARY, tk.text));
        }
    });

    ui.add_space(space::S12);

    // Delivery mode selector (Mode 1 vs Mode 2).
    ui.label(widgets::text(
        rfa_i18n::t("voicenote.delivery"),
        size::META,
        tk.secondary,
    ));
    ui.add_space(space::S4);
    let mode_labels = [
        rfa_i18n::t("voicenote.delivery.clipboard"),
        rfa_i18n::t("voicenote.delivery.virtual_mic"),
    ];
    let selected = match panel.delivery {
        VoiceNoteDelivery::ClipboardFile => 0,
        VoiceNoteDelivery::VirtualMic => 1,
    };
    let mode_refs = [mode_labels[0].as_str(), mode_labels[1].as_str()];
    if let Some(chosen) = widgets::segmented(ui, tk, selected, &mode_refs) {
        let cmd = if chosen == 0 {
            command::MODE_CLIPBOARD
        } else {
            command::MODE_VIRTUAL_MIC
        };
        commands.push(cmd.to_owned());
    }
    ui.add_space(space::S4);
    let desc_key = match panel.delivery {
        VoiceNoteDelivery::ClipboardFile => "voicenote.delivery.clipboard.desc",
        VoiceNoteDelivery::VirtualMic => "voicenote.delivery.virtual_mic.desc",
    };
    ui.label(widgets::text(
        rfa_i18n::t(desc_key),
        size::META,
        tk.secondary,
    ));

    ui.add_space(space::S12);

    // Primary recording controls.
    ui.horizontal_wrapped(|ui| match panel.phase {
        VoiceNotePhase::Recording => {
            if widgets::button_with(
                ui,
                tk,
                ButtonKind::Primary,
                &rfa_i18n::t("voicenote.stop_and_translate"),
                layout::CONTROL_HEIGHT,
                true,
            )
            .clicked()
            {
                commands.push(command::STOP.to_owned());
            }
            if widgets::button_with(
                ui,
                tk,
                ButtonKind::Secondary,
                &rfa_i18n::t("voicenote.cancel"),
                layout::CONTROL_HEIGHT,
                true,
            )
            .clicked()
            {
                commands.push(command::CANCEL.to_owned());
            }
        }
        VoiceNotePhase::Processing => {
            let _ = widgets::button_with(
                ui,
                tk,
                ButtonKind::Primary,
                &rfa_i18n::t("voicenote.chip.processing"),
                layout::CONTROL_HEIGHT,
                false,
            );
            if widgets::button_with(
                ui,
                tk,
                ButtonKind::Secondary,
                &rfa_i18n::t("voicenote.cancel"),
                layout::CONTROL_HEIGHT,
                true,
            )
            .clicked()
            {
                commands.push(command::CANCEL.to_owned());
            }
        }
        _ => {
            if widgets::button_with(
                ui,
                tk,
                ButtonKind::Primary,
                &rfa_i18n::t("voicenote.record"),
                layout::CONTROL_HEIGHT,
                panel.can_record(),
            )
            .clicked()
            {
                commands.push(command::RECORD.to_owned());
            }
            if panel.has_audio()
                && panel.can_record()
                && widgets::button_with(
                    ui,
                    tk,
                    ButtonKind::Secondary,
                    &rfa_i18n::t("voicenote.clear"),
                    layout::CONTROL_HEIGHT,
                    true,
                )
                .clicked()
            {
                commands.push(command::CLEAR.to_owned());
            }
        }
    });

    ui.add_space(space::S8);

    // Phase status banner / live level meter.
    match panel.phase {
        VoiceNotePhase::Recording => {
            recording_meter(ui, tk, panel.recording_ms, panel.input_peak);
            ui.add_space(space::S4);
            ui.label(widgets::text(
                rfa_i18n::t("voicenote.recording_hint"),
                size::META,
                tk.secondary,
            ));
            ui.ctx().request_repaint_after(IDLE_REPAINT_INTERVAL);
        }
        VoiceNotePhase::Processing => {
            status_banner(
                ui,
                tk,
                Tone::Warning,
                &rfa_i18n::t("voicenote.processing_hint"),
            );
            ui.ctx().request_repaint_after(IDLE_REPAINT_INTERVAL);
        }
        VoiceNotePhase::Armed => {
            status_banner(ui, tk, Tone::Warning, &rfa_i18n::t("voicenote.armed_hint"));
            ui.ctx().request_repaint_after(IDLE_REPAINT_INTERVAL);
        }
        VoiceNotePhase::Injecting => {
            status_banner(
                ui,
                tk,
                Tone::Warning,
                &rfa_i18n::t("voicenote.injecting_hint"),
            );
            ui.ctx().request_repaint_after(IDLE_REPAINT_INTERVAL);
        }
        VoiceNotePhase::Injected => {
            status_banner(
                ui,
                tk,
                Tone::Success,
                &rfa_i18n::t("voicenote.injected_hint"),
            );
        }
        VoiceNotePhase::Ready if panel.copied_to_clipboard => {
            status_banner(
                ui,
                tk,
                Tone::Success,
                &rfa_i18n::t("voicenote.copied_badge"),
            );
        }
        VoiceNotePhase::Idle => {
            ui.label(widgets::text(
                rfa_i18n::t("voicenote.empty_hint"),
                size::META,
                tk.secondary,
            ));
        }
        _ => {}
    }

    // Error notice (never silent).
    if let Some(err) = &panel.error {
        ui.add_space(space::S8);
        status_banner(ui, tk, Tone::Danger, err);
    }

    // Result card & delivery actions when audio is ready.
    if panel.has_audio() {
        ui.add_space(space::S12);
        result_card(ui, tk, panel);
        ui.add_space(space::S12);
        delivery_actions(ui, tk, panel, commands);
    }

    ui.add_space(space::S12);
    ui.label(widgets::text(
        rfa_i18n::t("voicenote.space_hint"),
        size::META,
        tk.secondary,
    ));
}

fn recording_meter(ui: &mut egui::Ui, tk: &Tokens, ms: u32, peak: f32) {
    let secs = format!("{:.1} s", ms as f32 / 1000.0);
    ui.horizontal(|ui| {
        ui.label(widgets::text(secs, size::SECONDARY, tk.text));
        let bar_w = (ui.available_width() - space::S8).max(80.0);
        let (rect, _) = ui.allocate_exact_size(vec2(bar_w, 8.0), Sense::hover());
        if ui.is_rect_visible(rect) {
            let p = ui.painter();
            p.rect_filled(rect, CornerRadius::same(4), tk.surface);
            let fill_w = (rect.width() * peak.clamp(0.0, 1.0)).max(2.0);
            let fill = egui::Rect::from_min_size(rect.min, vec2(fill_w, rect.height()));
            p.rect_filled(fill, CornerRadius::same(4), tk.warning);
        }
    });
}

fn status_banner(ui: &mut egui::Ui, tk: &Tokens, tone: Tone, text: &str) {
    let (bg, fg) = match tone {
        Tone::Success => (tk.success_bg, tk.success),
        Tone::Warning => (tk.warning_bg, tk.warning),
        Tone::Danger => (tk.danger_bg, tk.danger),
        Tone::Neutral => (tk.surface, tk.secondary),
    };
    egui::Frame::NONE
        .fill(bg)
        .corner_radius(CornerRadius::same(radius::CARD))
        .inner_margin(egui::Margin::symmetric(space::S12 as i8, space::S8 as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(widgets::text(text, size::SECONDARY, fg));
        });
}

fn result_card(ui: &mut egui::Ui, tk: &Tokens, panel: &VoiceNotePanel) {
    egui::Frame::NONE
        .fill(tk.surface)
        .stroke(hairline(tk.line))
        .corner_radius(CornerRadius::same(radius::CARD))
        .inner_margin(egui::Margin::same(space::S12 as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(widgets::text(
                rfa_i18n::t("voicenote.source_label"),
                size::META,
                tk.secondary,
            ));
            ui.label(widgets::text(&panel.source_text, size::SECONDARY, tk.text));
            ui.add_space(space::S8);
            ui.label(widgets::text(
                rfa_i18n::t("voicenote.translation_label"),
                size::META,
                tk.secondary,
            ));
            ui.label(widgets::text(&panel.translated_text, size::BODY, tk.text));
            ui.add_space(space::S8);
            let secs = format!("{:.1}", panel.audio_duration_ms as f32 / 1000.0);
            ui.label(widgets::text(
                rfa_i18n::t_with("voicenote.duration", &[&secs]),
                size::META,
                tk.secondary,
            ));
        });
}

fn delivery_actions(
    ui: &mut egui::Ui,
    tk: &Tokens,
    panel: &VoiceNotePanel,
    commands: &mut Vec<String>,
) {
    let busy_vmic = matches!(
        panel.phase,
        VoiceNotePhase::Armed | VoiceNotePhase::Injecting
    );

    // Row 1: Mode 1 clipboard file & preview actions.
    ui.horizontal_wrapped(|ui| {
        if panel.audio_path.is_some() {
            if widgets::button_with(
                ui,
                tk,
                if panel.delivery == VoiceNoteDelivery::ClipboardFile {
                    ButtonKind::Primary
                } else {
                    ButtonKind::Secondary
                },
                &rfa_i18n::t("voicenote.copy_file"),
                layout::CONTROL_HEIGHT,
                true,
            )
            .clicked()
            {
                commands.push(command::COPY_FILE.to_owned());
            }
            if widgets::button_with(
                ui,
                tk,
                ButtonKind::Secondary,
                &rfa_i18n::t("voicenote.reveal_file"),
                layout::CONTROL_HEIGHT,
                true,
            )
            .clicked()
            {
                commands.push(command::REVEAL_FILE.to_owned());
            }
        }
        if widgets::button_with(
            ui,
            tk,
            ButtonKind::Secondary,
            &rfa_i18n::t("voicenote.preview"),
            layout::CONTROL_HEIGHT,
            panel.phase != VoiceNotePhase::Previewing && !busy_vmic,
        )
        .clicked()
        {
            commands.push(command::PREVIEW.to_owned());
        }
    });

    ui.add_space(space::S8);

    // Row 2: Mode 2 zero-latency virtual mic actions.
    ui.horizontal_wrapped(|ui| {
        if busy_vmic {
            if panel.phase == VoiceNotePhase::Armed
                && widgets::button_with(
                    ui,
                    tk,
                    ButtonKind::Primary,
                    &rfa_i18n::t("voicenote.inject_now"),
                    layout::CONTROL_HEIGHT,
                    true,
                )
                .clicked()
            {
                commands.push(command::INJECT_NOW.to_owned());
            }
            if widgets::button_with(
                ui,
                tk,
                ButtonKind::Secondary,
                &rfa_i18n::t("voicenote.disarm"),
                layout::CONTROL_HEIGHT,
                true,
            )
            .clicked()
            {
                commands.push(command::DISARM_VIRTUAL_MIC.to_owned());
            }
        } else {
            let label = if panel.phase == VoiceNotePhase::Injected {
                "voicenote.rearm_virtual_mic"
            } else {
                "voicenote.arm_virtual_mic"
            };
            if widgets::button_with(
                ui,
                tk,
                if panel.delivery == VoiceNoteDelivery::VirtualMic {
                    ButtonKind::Primary
                } else {
                    ButtonKind::Secondary
                },
                &rfa_i18n::t(label),
                layout::CONTROL_HEIGHT,
                panel.phase != VoiceNotePhase::Previewing,
            )
            .clicked()
            {
                commands.push(command::ARM_VIRTUAL_MIC.to_owned());
            }
        }
    });
}
