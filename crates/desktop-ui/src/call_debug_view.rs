//! The raw call-mode diagnostics inside the debug window: the state, devices, levels, counters and latency figures, and a link to the Call translation window (which runs the call).
//!
//! Every string goes through i18n and every button has its label as accessible name.

use crate::call_view::{ActivityView, CallPanel, Heard, LaneView};
use crate::theme::{Tokens, size, space};
use crate::widgets::{self, ButtonKind};

/// Draw the raw diagnostics of call mode: the state, devices, levels, counters and latency figures,
/// and a link to the Call translation window, where the call is run. Sets `open_window` when the
/// link is clicked.
pub(crate) fn call_section(
    ui: &mut egui::Ui,
    tk: &Tokens,
    panel: &CallPanel,
    open_window: &mut bool,
) {
    widgets::section_header(ui, tk, &rfa_i18n::t("call.title"), false);
    if widgets::button_with(
        ui,
        tk,
        ButtonKind::Secondary,
        &rfa_i18n::t("callwin.debug_link"),
        crate::theme::layout::CONTROL_HEIGHT,
        true,
    )
    .clicked()
    {
        *open_window = true;
    }
    ui.add_space(space::S8);

    row(ui, tk, "call.state", &rfa_i18n::t(panel.phase.key()));
    row(ui, tk, "call.microphone", dash(&panel.microphone));
    row(ui, tk, "call.virtual_sink", dash(&panel.virtual_sink));
    let app_label = if panel.call_app == "*" {
        rfa_i18n::t("call.app.all")
    } else {
        dash(&panel.call_app).to_owned()
    };
    row(ui, tk, "call.app", &app_label);
    row(ui, tk, "call.default_input", &default_input_text(panel));
    row(ui, tk, "call.activity", &activity_text(panel));

    ui.add_space(space::S8);
    lane(
        ui,
        tk,
        "call.path.outgoing",
        "call.they_hear",
        &panel.outgoing,
    );
    lane(
        ui,
        tk,
        "call.path.incoming",
        "call.you_hear",
        &panel.incoming,
    );

    if panel.outgoing.input_gated {
        ui.label(widgets::text(
            rfa_i18n::t("call.input_gated"),
            size::META,
            tk.secondary,
        ));
    }
}

fn dash(s: &str) -> &str {
    if s.is_empty() { "-" } else { s }
}

fn row(ui: &mut egui::Ui, tk: &Tokens, label_key: &str, value: &str) {
    ui.horizontal_wrapped(|ui| {
        ui.label(widgets::text(
            rfa_i18n::t(label_key),
            size::META,
            tk.secondary,
        ));
        ui.label(widgets::text(value, size::META, tk.text));
    });
}

fn default_input_text(panel: &CallPanel) -> String {
    if !panel.in_call_mode {
        rfa_i18n::t("call.default_input.off")
    } else if panel.default_input_ours {
        rfa_i18n::t("call.default_input.ours")
    } else {
        rfa_i18n::t_with("call.default_input.displaced", &[dash(&panel.displaced_to)])
    }
}

fn activity_text(panel: &CallPanel) -> String {
    match panel.activity {
        ActivityView::Unknown => rfa_i18n::t("call.activity.unknown"),
        ActivityView::Unavailable => rfa_i18n::t("call.activity.unavailable"),
        ActivityView::NotRunning => rfa_i18n::t("call.activity.not_running"),
        ActivityView::Idle => rfa_i18n::t("call.activity.idle"),
        ActivityView::OnOurMicrophone => rfa_i18n::t("call.activity.on_ours"),
        ActivityView::OnOtherMicrophone => {
            rfa_i18n::t_with("call.activity.on_other", &[dash(&panel.activity_devices)])
        }
    }
}

fn lane(ui: &mut egui::Ui, tk: &Tokens, title_key: &str, hear_key: &str, lane: &LaneView) {
    ui.label(widgets::text(
        rfa_i18n::t(title_key),
        size::SECONDARY,
        tk.text,
    ));
    if !lane.running && !lane.translating {
        ui.label(widgets::text(
            rfa_i18n::t("call.path.off"),
            size::META,
            tk.secondary,
        ));
        return;
    }
    row(ui, tk, hear_key, &heard_text(hear_key, lane.hears));
    row(ui, tk, "call.path.device", dash(&lane.device));
    let level = rfa_i18n::t_with("call.path.level", &[&db(lane.rms), &db(lane.peak)]);
    ui.label(widgets::text(level, size::META, tk.text));
    let counters = rfa_i18n::t_with(
        "call.path.counters",
        &[
            &lane.frames.to_string(),
            &lane.overruns.to_string(),
            &lane.drops.to_string(),
            &lane.gaps.to_string(),
            &lane.gap_ms.to_string(),
        ],
    );
    ui.label(widgets::text(counters, size::META, tk.text));
    crate::call_captions_view::translation_detail(ui, tk, lane);
}

fn heard_text(hear_key: &str, hears: Heard) -> String {
    match hears {
        Heard::Translation => rfa_i18n::t("call.hears.translation"),
        // The local user hears the original from the call application itself in this build.
        Heard::Original if hear_key == "call.you_hear" => rfa_i18n::t("call.hears.original_by_app"),
        Heard::Original => rfa_i18n::t("call.hears.original"),
        Heard::Nothing => rfa_i18n::t("call.hears.nothing"),
    }
}

/// A linear level in dBFS as text.
pub(crate) fn db(linear: f32) -> String {
    if linear <= 0.0 {
        "-inf".to_owned()
    } else {
        format!("{:.1}", 20.0 * linear.log10())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_are_shown_in_dbfs() {
        assert_eq!(db(1.0), "0.0");
        assert_eq!(db(0.5), "-6.0");
        assert_eq!(db(0.0), "-inf");
    }
}
