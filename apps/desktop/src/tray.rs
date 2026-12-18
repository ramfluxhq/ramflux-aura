//! System tray icon and menu management.
//!
//! Wraps the `tray-icon` crate to show a status-area icon with a context
//! menu offering basic session control and window management actions.

use std::cell::RefCell;
use std::sync::mpsc::{Receiver, channel};

use rfa_desktop_ui::CallPhase;

use tray_icon::{
    Icon, TrayIconBuilder,
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
};

/// Actions the user can trigger from the tray context menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayAction {
    /// Bring the main window to the foreground.
    Show,
    /// Open the Call translation window.
    CallTranslation,
    /// Open the Voice message translator window.
    VoiceNote,
    /// Start a new voice session.
    StartSession,
    /// Stop the active voice session.
    StopSession,
    /// Open the settings page.
    Settings,
    /// Quit the application.
    Quit,
}

/// Manages the system tray icon and its context menu.
pub struct TrayManager {
    /// Prevent the tray icon from being dropped (which removes it).
    _tray: tray_icon::TrayIcon,
    /// The first line: what the app is doing now. A disabled item, never clicked.
    state_item: MenuItem,
    /// The text last set on the state line (to set it only when it changes).
    state_text: RefCell<String>,
    show_item: MenuItem,
    call_item: MenuItem,
    voice_note_item: MenuItem,
    start_item: MenuItem,
    stop_item: MenuItem,
    settings_item: MenuItem,
    quit_item: MenuItem,
    show_id: String,
    call_id: String,
    voice_note_id: String,
    start_id: String,
    stop_id: String,
    settings_id: String,
    quit_id: String,
    /// Menu events forwarded by the global handler (see [`TrayManager::new`]).
    events: Receiver<MenuEvent>,
}

impl TrayManager {
    /// Build the tray icon with a context menu.
    ///
    /// Menu events do not wake egui, so an event handler forwards each one to
    /// a private channel and requests a repaint of `ctx`; that runs
    /// `App::logic` even while the window is hidden. Once a handler is set
    /// the crate's own `MenuEvent::receiver()` gets nothing.
    pub fn new(ctx: egui::Context) -> Result<Self, String> {
        let (tx, events) = channel();
        MenuEvent::set_event_handler(Some(move |event| {
            let _ = tx.send(event);
            ctx.request_repaint();
        }));

        let state_text = TrayState::Idle.text();
        let state_item = MenuItem::new(state_text.clone(), false, None);
        let call_item = MenuItem::new(rfa_i18n::t("callwin.title"), true, None);
        let voice_note_item = MenuItem::new(rfa_i18n::t("voicenote.title"), true, None);
        let show_item = MenuItem::new(rfa_i18n::t("tray.show"), true, None);
        let start_item = MenuItem::new(rfa_i18n::t("session.start"), true, None);
        let stop_item = MenuItem::new(rfa_i18n::t("session.stop"), true, None);
        let settings_item = MenuItem::new(rfa_i18n::t("settings.title"), true, None);
        let quit_item = MenuItem::new(rfa_i18n::t("tray.quit"), true, None);

        // Store IDs before items are moved into the menu.
        let call_id = call_item.id().0.clone();
        let voice_note_id = voice_note_item.id().0.clone();
        let show_id = show_item.id().0.clone();
        let start_id = start_item.id().0.clone();
        let stop_id = stop_item.id().0.clone();
        let settings_id = settings_item.id().0.clone();
        let quit_id = quit_item.id().0.clone();

        let menu = Menu::new();
        menu.append(&state_item)
            .map_err(|e| format!("menu append failed: {e}"))?;
        menu.append(&PredefinedMenuItem::separator())
            .map_err(|e| format!("menu append failed: {e}"))?;
        // Call translation and voice message come first below the state line.
        menu.append(&call_item)
            .map_err(|e| format!("menu append failed: {e}"))?;
        menu.append(&voice_note_item)
            .map_err(|e| format!("menu append failed: {e}"))?;
        menu.append(&show_item)
            .map_err(|e| format!("menu append failed: {e}"))?;
        menu.append(&PredefinedMenuItem::separator())
            .map_err(|e| format!("menu append failed: {e}"))?;
        menu.append(&start_item)
            .map_err(|e| format!("menu append failed: {e}"))?;
        menu.append(&stop_item)
            .map_err(|e| format!("menu append failed: {e}"))?;
        menu.append(&PredefinedMenuItem::separator())
            .map_err(|e| format!("menu append failed: {e}"))?;
        menu.append(&settings_item)
            .map_err(|e| format!("menu append failed: {e}"))?;
        menu.append(&PredefinedMenuItem::separator())
            .map_err(|e| format!("menu append failed: {e}"))?;
        menu.append(&quit_item)
            .map_err(|e| format!("menu append failed: {e}"))?;

        let icon_rgba = create_ramflux_icon();
        let icon = Icon::from_rgba(icon_rgba, TRAY_ICON_SIZE, TRAY_ICON_SIZE)
            .map_err(|e| format!("failed to create icon: {e}"))?;

        let mut builder = TrayIconBuilder::new()
            .with_tooltip(rfa_i18n::t("app.name"))
            .with_menu(Box::new(menu))
            .with_icon(icon);

        // On macOS, mark as template image so the system auto-adapts
        // to light/dark menu bar (black ↔ white).
        #[cfg(target_os = "macos")]
        {
            builder = builder.with_icon_as_template(true);
        }

        let tray = builder
            .build()
            .map_err(|e| format!("failed to create tray: {e}"))?;

        Ok(Self {
            _tray: tray,
            state_item,
            state_text: RefCell::new(state_text),
            show_item,
            call_item,
            voice_note_item,
            start_item,
            stop_item,
            settings_item,
            quit_item,
            show_id,
            call_id,
            voice_note_id,
            start_id,
            stop_id,
            settings_id,
            quit_id,
            events,
        })
    }

    /// Show `text` on the state line; nothing happens when it is already shown.
    pub fn set_state_line(&self, text: &str) {
        if *self.state_text.borrow() != text {
            self.state_item.set_text(text);
            *self.state_text.borrow_mut() = text.to_owned();
        }
    }

    /// Update menu item labels to match current i18n locale.
    pub fn refresh_labels(&self) {
        self.call_item.set_text(rfa_i18n::t("callwin.title"));
        self.voice_note_item
            .set_text(rfa_i18n::t("voicenote.title"));
        self.show_item.set_text(rfa_i18n::t("tray.show"));
        self.start_item.set_text(rfa_i18n::t("session.start"));
        self.stop_item.set_text(rfa_i18n::t("session.stop"));
        self.settings_item.set_text(rfa_i18n::t("settings.title"));
        self.quit_item.set_text(rfa_i18n::t("tray.quit"));
    }

    /// Poll for a tray menu action (non-blocking).
    pub fn poll_action(&self) -> Option<TrayAction> {
        if let Ok(event) = self.events.try_recv() {
            let id = &event.id.0;
            if id == &self.call_id {
                return Some(TrayAction::CallTranslation);
            }
            if id == &self.voice_note_id {
                return Some(TrayAction::VoiceNote);
            }
            if id == &self.show_id {
                return Some(TrayAction::Show);
            }
            if id == &self.start_id {
                return Some(TrayAction::StartSession);
            }
            if id == &self.stop_id {
                return Some(TrayAction::StopSession);
            }
            if id == &self.settings_id {
                return Some(TrayAction::Settings);
            }
            if id == &self.quit_id {
                return Some(TrayAction::Quit);
            }
        }
        None
    }
}

/// The longest reason the state line shows, in characters.
const SHORT_REASON: usize = 48;

/// What the first line of the tray menu says (design 2.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayState {
    /// Nothing is running.
    Idle,
    /// A session listens.
    Listening,
    /// The assistant speaks.
    Speaking,
    /// Call translation runs.
    Translating,
    /// Call translation is paused.
    Paused,
    /// Something needs the user: a short reason.
    Attention(String),
}

impl TrayState {
    /// The translated line.
    pub fn text(&self) -> String {
        let key = match self {
            Self::Idle => "tray.state.idle",
            Self::Listening => "tray.state.listening",
            Self::Speaking => "tray.state.speaking",
            Self::Translating => "tray.state.translating",
            Self::Paused => "tray.state.paused",
            Self::Attention(reason) => {
                return rfa_i18n::t_with("tray.state.attention", &[reason]);
            }
        };
        rfa_i18n::t(key)
    }
}

/// The state line from what the shared state already holds: the session state, the call phase
/// and the current error. (The design's "Translating \u{b7} 12:34" needs the call's elapsed time,
/// which the shared state does not carry yet.)
pub fn tray_state(session_state: &str, call: CallPhase, error: Option<&str>) -> TrayState {
    if let Some(reason) = error.map(str::trim).filter(|r| !r.is_empty()) {
        let short: String = if reason.chars().count() > SHORT_REASON {
            reason
                .chars()
                .take(SHORT_REASON - 1)
                .chain(['\u{2026}'])
                .collect()
        } else {
            reason.to_owned()
        };
        return TrayState::Attention(short);
    }
    match call {
        CallPhase::Translating => TrayState::Translating,
        CallPhase::Paused => TrayState::Paused,
        CallPhase::Degraded | CallPhase::Recovering => {
            // The call's own words for its phase ("Degraded", "Recovering").
            TrayState::Attention(rfa_i18n::t(call.key()))
        }
        CallPhase::AudioReady | CallPhase::Initializing | CallPhase::Stopping => {
            TrayState::Listening
        }
        CallPhase::Idle => match session_state {
            "" | "Idle" | "Completed" => TrayState::Idle,
            "AssistantSpeaking" => TrayState::Speaking,
            _ => TrayState::Listening,
        },
    }
}

/// Generate a 32x32 Ramflux mark logo as RGBA pixels (4x4 supersampled).
///
/// Renders the official Ramflux symbolic mark (dot, cubic Bezier wave, open ring)
/// in template image style: pure black shape with anti-aliased alpha so macOS
/// automatically adapts between light and dark menu bars.
fn create_ramflux_icon() -> Vec<u8> {
    let size = TRAY_ICON_SIZE as usize;
    let mut pixels = vec![0u8; size * size * 4];

    // Pre-sample the two cubic Bezier wave segments in the 16x16 brand viewBox.
    let mut wave_pts: Vec<(f32, f32)> = Vec::with_capacity(65);
    let segs: [[(f32, f32); 4]; 2] = [
        [(4.67, 9.10), (5.60, 5.52), (8.39, 4.76), (8.58, 7.55)],
        [(8.58, 7.55), (8.77, 10.35), (10.45, 11.19), (11.65, 7.66)],
    ];
    for (s_idx, &[p0, p1, p2, p3]) in segs.iter().enumerate() {
        let start = usize::from(s_idx > 0);
        for i in start..=32 {
            let t = i as f32 / 32.0;
            let u = 1.0 - t;
            let x = u * u * u * p0.0
                + 3.0 * u * u * t * p1.0
                + 3.0 * u * t * t * p2.0
                + t * t * t * p3.0;
            let y = u * u * u * p0.1
                + 3.0 * u * u * t * p1.1
                + 3.0 * u * t * t * p2.1
                + t * t * t * p3.1;
            wave_pts.push((x, y));
        }
    }

    let scale = 16.0 / size as f32;
    let wave_half = 1.46 * 0.5;
    let ring_half = 1.13 * 0.5;

    for y in 0..size {
        for x in 0..size {
            let mut hits = 0u32;
            for sy in 0..4 {
                for sx in 0..4 {
                    let vx = (x as f32 + (sx as f32 + 0.5) * 0.25) * scale;
                    let vy = (y as f32 + (sy as f32 + 0.5) * 0.25) * scale;

                    // 1. Filled dot: cx=2.87, cy=11.45, r=1.67
                    let dot_d2 = (vx - 2.87).powi(2) + (vy - 11.45).powi(2);
                    let mut inside = dot_d2 <= 1.67 * 1.67;

                    // 2. Open ring: cx=12.84, cy=4.84, r=1.48, stroke=1.13
                    if !inside {
                        let ring_d = ((vx - 12.84).powi(2) + (vy - 4.84).powi(2)).sqrt();
                        inside = (ring_d - 1.48).abs() <= ring_half;
                    }

                    // 3. Cubic Bezier wave: stroke=1.46 with round caps/joins
                    if !inside {
                        let mut min_d2 = f32::MAX;
                        for w in wave_pts.windows(2) {
                            let (ax, ay) = w[0];
                            let (bx, by) = w[1];
                            let abx = bx - ax;
                            let aby = by - ay;
                            let ab2 = abx * abx + aby * aby;
                            let t = if ab2 > 1e-8 {
                                (((vx - ax) * abx + (vy - ay) * aby) / ab2).clamp(0.0, 1.0)
                            } else {
                                0.0
                            };
                            let px = ax + t * abx;
                            let py = ay + t * aby;
                            let d2 = (vx - px).powi(2) + (vy - py).powi(2);
                            if d2 < min_d2 {
                                min_d2 = d2;
                            }
                        }
                        inside = min_d2 <= wave_half * wave_half;
                    }

                    if inside {
                        hits += 1;
                    }
                }
            }

            if hits > 0 {
                let idx = (y * size + x) * 4;
                pixels[idx] = 0;
                pixels[idx + 1] = 0;
                pixels[idx + 2] = 0;
                pixels[idx + 3] = ((hits * 255 + 8) / 16) as u8;
            }
        }
    }

    pixels
}

/// Icon size for the tray (matches the generated pixel buffer).
const TRAY_ICON_SIZE: u32 = 32;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_state_follows_the_session_and_the_call() {
        assert_eq!(tray_state("Idle", CallPhase::Idle, None), TrayState::Idle);
        assert_eq!(tray_state("", CallPhase::Idle, None), TrayState::Idle);
        assert_eq!(
            tray_state("Completed", CallPhase::Idle, None),
            TrayState::Idle
        );
        assert_eq!(
            tray_state("Listening", CallPhase::Idle, None),
            TrayState::Listening
        );
        assert_eq!(
            tray_state("UserSpeaking", CallPhase::Idle, None),
            TrayState::Listening
        );
        assert_eq!(
            tray_state("AssistantSpeaking", CallPhase::Idle, None),
            TrayState::Speaking
        );
        assert_eq!(
            tray_state("Idle", CallPhase::Translating, None),
            TrayState::Translating
        );
        assert_eq!(
            tray_state("Idle", CallPhase::Paused, None),
            TrayState::Paused
        );
        assert_eq!(
            tray_state("Idle", CallPhase::AudioReady, None),
            TrayState::Listening
        );
    }

    #[test]
    fn an_error_or_a_degraded_call_needs_attention_with_a_short_reason() {
        assert_eq!(
            tray_state("Listening", CallPhase::Idle, Some("Connection lost")),
            TrayState::Attention("Connection lost".into())
        );
        let long = "x".repeat(200);
        match tray_state("Idle", CallPhase::Idle, Some(&long)) {
            TrayState::Attention(reason) => {
                assert_eq!(reason.chars().count(), SHORT_REASON);
                assert!(reason.ends_with('\u{2026}'));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            tray_state("Idle", CallPhase::Degraded, None),
            TrayState::Attention(_)
        ));
        assert!(matches!(
            tray_state("Idle", CallPhase::Recovering, None),
            TrayState::Attention(_)
        ));
        // A blank error is no error.
        assert_eq!(
            tray_state("Idle", CallPhase::Idle, Some("  ")),
            TrayState::Idle
        );
    }

    #[test]
    fn every_state_has_a_line_in_both_languages() {
        // The keys exist (the i18n crate checks that both languages hold the same keys).
        for state in [
            TrayState::Idle,
            TrayState::Listening,
            TrayState::Speaking,
            TrayState::Translating,
            TrayState::Paused,
            TrayState::Attention("x".into()),
        ] {
            assert!(
                !state.text().starts_with("tray.state."),
                "{state:?} has no text"
            );
        }
    }
}
