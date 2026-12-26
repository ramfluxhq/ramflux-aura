//! Streaming filter that turns Markdown-formatted LLM text into clean spoken prose for TTS.
//!
//! Strips fenced code blocks (`` ```...``` ``), inline code spans (`` `...` ``), bare URLs
//! (`http://...`, `https://...`, `www....`), and Markdown syntax markers while preserving natural
//! prose, link labels (`[label](url)` -> `label`), and sentence punctuation across arbitrary chunk
//! boundaries (including CJK and other multibyte UTF-8 text).

/// Streaming Markdown-to-speech text filter.
#[derive(Clone, Debug, Default)]
pub struct SpokenTextFilter {
    state: State,
    /// Trailing characters held back while deciding if a fence, URL, or Markdown link is starting.
    pending: String,
    /// Accumulated link display text while inside `[label]` or `[label](url)`.
    link_label: String,
    /// Whether the last emitted character was ASCII whitespace (prevents runs of spaces).
    last_was_space: bool,
    /// Whether we are at the start of a line (for stripping heading `#`, blockquote `>`, bullets).
    at_line_start: bool,
    /// Whether we have emitted any character yet.
    emitted_any: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    Normal,
    /// Inside a fenced code block (`` ```...``` ``).
    InFencedCode { closing_ticks: u8 },
    /// Inside an inline code span (`` `...` ``).
    InInlineCode,
    /// Skipping a bare URL until whitespace or sentence-ending punctuation.
    InUrl,
    /// Collecting `[label]` before checking whether `(` follows.
    InLinkLabel,
    /// Saw `]` right after `[label]`; waiting for next char to see if `(` starts a URL.
    AfterLinkLabel,
    /// Skipping `(url)` after `[label](`.
    InLinkUrl { paren_depth: u16 },
}

impl SpokenTextFilter {
    /// Create a fresh filter positioned at the start of a stream.
    pub fn new() -> Self {
        Self {
            state: State::Normal,
            pending: String::new(),
            link_label: String::new(),
            last_was_space: false,
            at_line_start: true,
            emitted_any: false,
        }
    }

    /// Feed the next streaming text delta and return the newly speakable prose fragment.
    pub fn push(&mut self, delta: &str) -> String {
        let mut out = String::new();
        for ch in delta.chars() {
            self.step(ch, &mut out);
        }
        out
    }

    /// Flush any buffered trailing characters at end-of-stream and reset line state.
    pub fn finish(&mut self) -> String {
        let mut out = String::new();
        match self.state {
            State::Normal => {
                let pending = std::mem::take(&mut self.pending);
                self.flush_normal_pending(&pending, &mut out);
            }
            State::InLinkLabel | State::AfterLinkLabel => {
                let label = std::mem::take(&mut self.link_label);
                self.emit_clean_text(&label, &mut out);
            }
            State::InFencedCode { .. }
            | State::InInlineCode
            | State::InUrl
            | State::InLinkUrl { .. } => {
                self.pending.clear();
                self.link_label.clear();
            }
        }
        self.state = State::Normal;
        out
    }

    fn step(&mut self, ch: char, out: &mut String) {
        match self.state {
            State::InFencedCode { closing_ticks } => {
                if ch == '`' {
                    let next = closing_ticks.saturating_add(1);
                    if next >= 3 {
                        self.state = State::Normal;
                        self.emit_space(out);
                    } else {
                        self.state = State::InFencedCode {
                            closing_ticks: next,
                        };
                    }
                } else {
                    self.state = State::InFencedCode { closing_ticks: 0 };
                }
            }
            State::InInlineCode => {
                if ch == '`' {
                    self.state = State::Normal;
                    self.emit_space(out);
                }
            }
            State::InUrl => {
                if ch.is_whitespace() || matches!(ch, ')' | ']' | '>' | '"' | '\'') {
                    self.state = State::Normal;
                    if ch == '\n' {
                        self.at_line_start = true;
                    }
                    self.emit_space(out);
                } else if matches!(ch, '。' | '，' | '！' | '？' | '；') {
                    self.state = State::Normal;
                    self.emit_char(ch, out);
                }
            }
            State::InLinkLabel => {
                if ch == ']' {
                    self.state = State::AfterLinkLabel;
                } else if ch == '\n' {
                    let label = std::mem::take(&mut self.link_label);
                    self.state = State::Normal;
                    self.emit_clean_text(&label, out);
                    self.at_line_start = true;
                    self.emit_space(out);
                } else {
                    self.link_label.push(ch);
                }
            }
            State::AfterLinkLabel => {
                if ch == '(' {
                    let label = std::mem::take(&mut self.link_label);
                    self.emit_clean_text(&label, out);
                    self.state = State::InLinkUrl { paren_depth: 1 };
                } else {
                    let label = std::mem::take(&mut self.link_label);
                    self.emit_clean_text(&label, out);
                    self.state = State::Normal;
                    self.step_normal(ch, out);
                }
            }
            State::InLinkUrl { paren_depth } => {
                if ch == '(' {
                    self.state = State::InLinkUrl {
                        paren_depth: paren_depth.saturating_add(1),
                    };
                } else if ch == ')' {
                    let next = paren_depth.saturating_sub(1);
                    if next == 0 {
                        self.state = State::Normal;
                    } else {
                        self.state = State::InLinkUrl { paren_depth: next };
                    }
                }
            }
            State::Normal => self.step_normal(ch, out),
        }
    }

    fn step_normal(&mut self, ch: char, out: &mut String) {
        // Handle pending backticks (1 = inline code, 3 = fenced code block).
        if !self.pending.is_empty() && self.pending.bytes().all(|b| b == b'`') {
            if ch == '`' {
                self.pending.push('`');
                if self.pending.len() >= 3 {
                    self.pending.clear();
                    self.state = State::InFencedCode { closing_ticks: 0 };
                }
                return;
            }
            let ticks = self.pending.len();
            self.pending.clear();
            if ticks == 1 {
                self.state = State::InInlineCode;
                self.step(ch, out);
                return;
            }
            // Two backticks followed by non-backtick: empty inline code span.
        }

        if ch == '`' {
            let pending = std::mem::take(&mut self.pending);
            self.flush_normal_pending(&pending, out);
            self.pending.push('`');
            return;
        }

        // Check for URL prefix match (`http://`, `https://`, `www.`).
        if !self.pending.is_empty() {
            self.pending.push(ch);
            if is_url_trigger(&self.pending) {
                self.pending.clear();
                self.state = State::InUrl;
                return;
            }
            if is_url_prefix(&self.pending) {
                return;
            }
            let pending = std::mem::take(&mut self.pending);
            self.flush_normal_pending(&pending, out);
            return;
        }

        if matches!(ch, 'h' | 'H' | 'w' | 'W') {
            self.pending.push(ch);
            return;
        }

        self.emit_normal_char(ch, out);
    }

    fn flush_normal_pending(&mut self, pending: &str, out: &mut String) {
        if pending.is_empty() || pending.bytes().all(|b| b == b'`') {
            return;
        }
        for c in pending.chars() {
            self.emit_normal_char(c, out);
        }
    }

    fn emit_normal_char(&mut self, ch: char, out: &mut String) {
        if ch == '[' {
            self.link_label.clear();
            self.state = State::InLinkLabel;
            return;
        }
        if ch == '\n' || ch == '\r' {
            self.at_line_start = true;
            self.emit_space(out);
            return;
        }
        if self.at_line_start {
            if ch.is_whitespace() || matches!(ch, '#' | '>' | '-' | '*' | '+') {
                return;
            }
            self.at_line_start = false;
        }
        if matches!(ch, '*' | '_' | '~' | '#') {
            return;
        }
        if ch.is_whitespace() {
            self.emit_space(out);
            return;
        }
        self.emit_char(ch, out);
    }

    fn emit_clean_text(&mut self, text: &str, out: &mut String) {
        for ch in text.chars() {
            if matches!(ch, '*' | '_' | '~' | '`') {
                continue;
            }
            if ch.is_whitespace() {
                self.emit_space(out);
            } else {
                self.at_line_start = false;
                self.emit_char(ch, out);
            }
        }
    }

    fn emit_space(&mut self, out: &mut String) {
        if self.emitted_any && !self.last_was_space {
            out.push(' ');
            self.last_was_space = true;
        }
    }

    fn emit_char(&mut self, ch: char, out: &mut String) {
        out.push(ch);
        self.emitted_any = true;
        self.last_was_space = false;
    }
}

fn is_url_trigger(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    lower == "http://" || lower == "https://" || lower == "www."
}

fn is_url_prefix(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    "http://".starts_with(&lower) || "https://".starts_with(&lower) || "www.".starts_with(&lower)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_fenced_code_inline_code_and_urls_across_stream_chunks() {
        let mut filter = SpokenTextFilter::new();
        let chunks = [
            "## Summary\n",
            "I checked ",
            "`Cargo.toml`",
            " and pushed the fix. ",
            "```ru",
            "st\nfn secret_code() { panic!(); }\n``",
            "`\nSee ",
            "https://github.com/ramfluxhq/ramflux-aura",
            " or read [the guide](https://example.com/docs) now.",
        ];
        let mut out = String::new();
        for c in chunks {
            out.push_str(&filter.push(c));
        }
        out.push_str(&filter.finish());

        assert!(out.contains("Summary"));
        assert!(out.contains("I checked"));
        assert!(out.contains("and pushed the fix."));
        assert!(out.contains("the guide"));
        assert!(out.contains("now."));
        assert!(!out.contains("secret_code"));
        assert!(!out.contains("Cargo.toml"));
        assert!(!out.contains("https://"));
        assert!(!out.contains("github.com"));
        assert!(!out.contains("example.com"));
        assert!(!out.contains("```"));
    }

    #[test]
    fn preserves_cjk_and_mixed_multibyte_prose() {
        let mut filter = SpokenTextFilter::new();
        let mut out = filter.push("已经完成部署！详情见 https://status.example.com/123，请确认。");
        out.push_str(&filter.finish());

        assert!(out.contains("已经完成部署！"));
        assert!(out.contains("请确认。"));
        assert!(!out.contains("https://"));
        assert!(!out.contains("status.example.com"));
    }
}
