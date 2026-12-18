//! Status wording: the human label and the hint line shown for a session state.

/// The hint line shown under the state label for a session state.
pub(crate) fn state_hint(session_state: &str) -> String {
    match session_state {
        "" | "Idle" | "Completed" => rfa_i18n::t("session.hint.idle"),
        "Starting" => rfa_i18n::t("session.hint.starting"),
        "Listening" => rfa_i18n::t("session.hint.listening"),
        "AssistantSpeaking" => rfa_i18n::t("session.hint.speaking"),
        _ => String::new(),
    }
}

/// Translate a raw session state to a human-friendly i18n label for the orb UI.
pub(crate) fn translate_state_human(state: &str) -> String {
    match state {
        "" | "Idle" => rfa_i18n::t("orb.ready"),
        "Starting" => rfa_i18n::t("orb.starting"),
        "Listening" => rfa_i18n::t("orb.listening"),
        "UserSpeaking" => rfa_i18n::t("orb.hearing"),
        "Recognizing" => rfa_i18n::t("orb.processing"),
        "Thinking" => rfa_i18n::t("orb.thinking"),
        "AssistantSpeaking" => rfa_i18n::t("orb.speaking"),
        "Interrupted" => rfa_i18n::t("orb.interrupted"),
        "Completed" => rfa_i18n::t("orb.ended"),
        other => other.to_string(),
    }
}
