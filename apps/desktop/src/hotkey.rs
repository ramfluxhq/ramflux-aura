//! Global hotkey registration and polling.
//!
//! Wraps the `global-hotkey` crate to register:
//! - `Ctrl+Shift+Space`: toggle the voice assistant session.
//! - `Ctrl+Shift+V`: drive the Voice Message Translator (tap-to-speak with auto-stop on silence,
//!   or hold-to-speak & release to stop immediately, plus manual fallback when armed) from inside
//!   any chat app without switching windows.

use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use global_hotkey::{
    GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState,
    hotkey::{Code, HotKey, Modifiers},
};

/// Minimum hold duration after which releasing `Ctrl+Shift+V` is treated as push-to-talk release
/// (immediately stopping an active voice-note recording instead of waiting for silence).
const HOLD_RELEASE_THRESHOLD: Duration = Duration::from_millis(350);

/// Which global shortcut event fired.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyAction {
    /// `Ctrl+Shift+Space`: toggle the voice assistant session.
    SessionToggle,
    /// `Ctrl+Shift+V` pressed: start recording, stop recording, or trigger armed injection.
    VoiceNotePress,
    /// `Ctrl+Shift+V` released after being held (`>= 350 ms`): stop an active recording.
    VoiceNoteHoldRelease,
}

/// Decide whether one hotkey event is a trigger.
///
/// The crate reports a `Pressed` and a `Released` event for every key press
/// (and, on some platforms, further `Pressed` events while the key is held).
/// Only the first `Pressed` after a release triggers; `held` carries that
/// state between calls. Events for other hotkey ids are ignored entirely.
pub fn is_trigger(hotkey_id: u32, event_id: u32, state: HotKeyState, held: &mut bool) -> bool {
    if event_id != hotkey_id {
        return false;
    }
    match state {
        HotKeyState::Pressed => !std::mem::replace(held, true),
        HotKeyState::Released => {
            *held = false;
            false
        }
    }
}

/// Pure press/hold-release transition helper for the voice-note hotkey.
pub fn voice_note_transition(
    hotkey_id: u32,
    event_id: u32,
    state: HotKeyState,
    now: Instant,
    pressed_at: &mut Option<Instant>,
) -> Option<HotkeyAction> {
    if event_id != hotkey_id {
        return None;
    }
    match state {
        HotKeyState::Pressed => {
            if pressed_at.is_none() {
                *pressed_at = Some(now);
                Some(HotkeyAction::VoiceNotePress)
            } else {
                None
            }
        }
        HotKeyState::Released => {
            let started = pressed_at.take()?;
            (now.saturating_duration_since(started) >= HOLD_RELEASE_THRESHOLD)
                .then_some(HotkeyAction::VoiceNoteHoldRelease)
        }
    }
}

/// Manages global hotkey registrations for the desktop app.
pub struct HotkeyManager {
    manager: GlobalHotKeyManager,
    session_hotkey: HotKey,
    voice_note_hotkey: Option<HotKey>,
    /// Events forwarded by the global handler (see [`HotkeyManager::new`]).
    events: Receiver<GlobalHotKeyEvent>,
    /// Whether `session_hotkey` is currently down (see [`is_trigger`]).
    session_held: bool,
    /// When `voice_note_hotkey` was pressed, while held down.
    voice_note_pressed_at: Option<Instant>,
}

impl HotkeyManager {
    /// Create and register the default global hotkeys (`Ctrl+Shift+Space` and `Ctrl+Shift+V`).
    ///
    /// Events arrive on a platform thread and do not wake egui, so an event
    /// handler forwards each one to a private channel and requests a repaint
    /// of `ctx`; that runs `App::logic` even while the window is hidden. Once
    /// a handler is set the crate's own `receiver()` gets nothing.
    pub fn new(ctx: egui::Context) -> Result<Self, String> {
        let manager = GlobalHotKeyManager::new()
            .map_err(|e| format!("failed to create hotkey manager: {e}"))?;

        let (tx, events) = channel();
        GlobalHotKeyEvent::set_event_handler(Some(move |event| {
            let _ = tx.send(event);
            ctx.request_repaint();
        }));

        let session_hotkey = HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::Space);
        manager
            .register(session_hotkey)
            .map_err(|e| format!("failed to register session hotkey: {e}"))?;

        let voice_note_candidate =
            HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyV);
        let voice_note_hotkey = match manager.register(voice_note_candidate) {
            Ok(()) => Some(voice_note_candidate),
            Err(e) => {
                tracing::warn!("Failed to register voice-note hotkey Ctrl+Shift+V: {e}");
                None
            }
        };

        Ok(Self {
            manager,
            session_hotkey,
            voice_note_hotkey,
            events,
            session_held: false,
            voice_note_pressed_at: None,
        })
    }

    /// Whether the voice-note shortcut (`Ctrl+Shift+V`) is active.
    pub fn has_voice_note_hotkey(&self) -> bool {
        self.voice_note_hotkey.is_some()
    }

    /// Drain every queued global hotkey event and return triggered actions in order (non-blocking).
    pub fn poll_actions(&mut self) -> Vec<HotkeyAction> {
        let mut actions = Vec::new();
        let now = Instant::now();
        while let Ok(event) = self.events.try_recv() {
            if is_trigger(
                self.session_hotkey.id(),
                event.id,
                event.state,
                &mut self.session_held,
            ) {
                actions.push(HotkeyAction::SessionToggle);
            }
            if let Some(vn) = self.voice_note_hotkey
                && let Some(action) = voice_note_transition(
                    vn.id(),
                    event.id,
                    event.state,
                    now,
                    &mut self.voice_note_pressed_at,
                )
            {
                actions.push(action);
            }
        }
        actions
    }
}

impl Drop for HotkeyManager {
    fn drop(&mut self) {
        let _ = self.manager.unregister(self.session_hotkey);
        if let Some(vn) = self.voice_note_hotkey {
            let _ = self.manager.unregister(vn);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: u32 = 7;

    fn run(events: &[(u32, HotKeyState)]) -> usize {
        let mut held = false;
        events
            .iter()
            .filter(|(id, st)| is_trigger(ID, *id, *st, &mut held))
            .count()
    }

    #[test]
    fn press_triggers_once() {
        assert_eq!(run(&[(ID, HotKeyState::Pressed)]), 1);
    }

    #[test]
    fn release_does_not_trigger() {
        assert_eq!(run(&[(ID, HotKeyState::Released)]), 0);
    }

    #[test]
    fn press_release_pair_triggers_once() {
        assert_eq!(
            run(&[(ID, HotKeyState::Pressed), (ID, HotKeyState::Released)]),
            1
        );
    }

    #[test]
    fn press_release_press_triggers_twice() {
        let events = [
            (ID, HotKeyState::Pressed),
            (ID, HotKeyState::Released),
            (ID, HotKeyState::Pressed),
        ];
        assert_eq!(run(&events), 2);
    }

    #[test]
    fn key_repeat_while_held_is_ignored() {
        let events = [
            (ID, HotKeyState::Pressed),
            (ID, HotKeyState::Pressed),
            (ID, HotKeyState::Pressed),
            (ID, HotKeyState::Released),
        ];
        assert_eq!(run(&events), 1);
    }

    #[test]
    fn other_hotkey_id_does_not_trigger() {
        assert_eq!(
            run(&[
                (ID + 1, HotKeyState::Pressed),
                (ID + 1, HotKeyState::Released)
            ]),
            0
        );
    }

    #[test]
    fn voice_note_short_tap_emits_only_press_while_long_hold_emits_release() {
        let t0 = Instant::now();
        let mut pressed_at = None;
        assert_eq!(
            voice_note_transition(ID, ID, HotKeyState::Pressed, t0, &mut pressed_at),
            Some(HotkeyAction::VoiceNotePress)
        );
        // Quick tap release (120 ms) does not stop recording.
        assert_eq!(
            voice_note_transition(
                ID,
                ID,
                HotKeyState::Released,
                t0 + Duration::from_millis(120),
                &mut pressed_at
            ),
            None
        );
        // Long hold (600 ms) emits push-to-talk release.
        let t1 = t0 + Duration::from_secs(1);
        assert_eq!(
            voice_note_transition(ID, ID, HotKeyState::Pressed, t1, &mut pressed_at),
            Some(HotkeyAction::VoiceNotePress)
        );
        assert_eq!(
            voice_note_transition(
                ID,
                ID,
                HotKeyState::Released,
                t1 + Duration::from_millis(600),
                &mut pressed_at
            ),
            Some(HotkeyAction::VoiceNoteHoldRelease)
        );
    }
}
