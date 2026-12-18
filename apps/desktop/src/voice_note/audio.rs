//! Pure audio helpers for Voice Message Translator: silence trimming, lead-in padding,
//! 16-bit WAV encoding, macOS `.m4a` AAC export, clipboard file copy and local preview playback.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rfa_audio::cpal_output;
use rfa_media::{AudioFrame, MonoTime, SampleRate};
use rfa_ports::AudioSink;

/// Amplitude threshold below which leading/trailing samples count as silence (~-44 dBFS).
const SILENCE_THRESHOLD: f32 = 0.006;
/// Margin kept before the first speech sample and after the last speech sample.
const EDGE_MARGIN_MS: usize = 15;
/// Short cosine/linear fade-in and fade-out to avoid edge clicks.
const FADE_MS: usize = 5;
/// Maximum number of exported `.m4a` files kept in `data_dir/voice-notes/`.
const MAX_KEPT_NOTES: usize = 20;

/// Trim leading and trailing dead silence while preserving a tiny natural margin and fade.
///
/// Returns an empty `Vec` only when `pcm` itself is empty; if every sample is quiet, returns
/// `pcm` unchanged so a quiet voice is never erased.
pub(crate) fn trim_silence(pcm: &[f32], sample_rate: u32) -> Vec<f32> {
    if pcm.is_empty() || sample_rate == 0 {
        return Vec::new();
    }
    let Some(first) = pcm.iter().position(|s| s.abs() >= SILENCE_THRESHOLD) else {
        return pcm.to_vec();
    };
    let last = pcm
        .iter()
        .rposition(|s| s.abs() >= SILENCE_THRESHOLD)
        .unwrap_or(first);
    let margin = (sample_rate as usize * EDGE_MARGIN_MS) / 1000;
    let start = first.saturating_sub(margin);
    let end = (last + 1 + margin).min(pcm.len());
    let mut out = pcm[start..end].to_vec();

    let fade = ((sample_rate as usize * FADE_MS) / 1000).min(out.len() / 2);
    for (i, sample) in out.iter_mut().take(fade).enumerate() {
        *sample *= (i + 1) as f32 / (fade + 1) as f32;
    }
    let len = out.len();
    for i in 0..fade {
        let idx = len - 1 - i;
        out[idx] *= (i + 1) as f32 / (fade + 1) as f32;
    }
    out
}

/// Prepend `lead_ms` milliseconds of silence before `pcm` (used for Mode 2 virtual-mic
/// injection so a chat app's recorder spin-up never clips the opening consonant).
pub(crate) fn prepend_silence(pcm: &[f32], sample_rate: u32, lead_ms: u32) -> Vec<f32> {
    let lead_samples = (u64::from(sample_rate) * u64::from(lead_ms) / 1000) as usize;
    let mut out = Vec::with_capacity(lead_samples + pcm.len());
    out.resize(lead_samples, 0.0);
    out.extend_from_slice(pcm);
    out
}

/// Duration of `pcm` at `sample_rate`, in milliseconds.
pub(crate) fn duration_ms(samples: usize, sample_rate: u32) -> u32 {
    if sample_rate == 0 {
        return 0;
    }
    ((samples as u64 * 1000) / u64::from(sample_rate)).min(u64::from(u32::MAX)) as u32
}

/// Encode mono float32 PCM (`-1.0..=1.0`) into a standard 16-bit PCM WAV byte vector.
pub(crate) fn encode_wav_i16(pcm: &[f32], sample_rate: u32) -> Vec<u8> {
    let data_bytes = (pcm.len() * 2) as u32;
    let riff_size = 36u32.saturating_add(data_bytes);
    let byte_rate = sample_rate.saturating_mul(2);
    let mut out = Vec::with_capacity(44 + pcm.len() * 2);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // PCM chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for &sample in pcm {
        let clamped = sample.clamp(-1.0, 1.0);
        let i16_sample = (clamped * 32_767.0).round() as i16;
        out.extend_from_slice(&i16_sample.to_le_bytes());
    }
    out
}

/// Export `pcm` to an `.m4a` (AAC) file inside `out_dir` using macOS `/usr/bin/afconvert`.
/// Falls back to keeping the `.wav` file only on non-macOS hosts.
///
/// # Errors
/// Returns an explicit error if directory creation, file write, or `afconvert` fails.
pub(crate) fn export_audio_file(
    pcm: &[f32],
    sample_rate: u32,
    out_dir: &Path,
) -> Result<PathBuf, String> {
    std::fs::create_dir_all(out_dir)
        .map_err(|e| format!("cannot create voice-notes directory: {e}"))?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let wav_path = out_dir.join(format!("voice-note-{stamp}.wav"));
    let wav_bytes = encode_wav_i16(pcm, sample_rate);
    std::fs::write(&wav_path, wav_bytes).map_err(|e| format!("cannot write WAV file: {e}"))?;

    #[cfg(target_os = "macos")]
    let final_path = {
        let m4a_path = out_dir.join(format!("voice-note-{stamp}.m4a"));
        let status = Command::new("/usr/bin/afconvert")
            .args(["-f", "m4af", "-d", "aac", "-b", "64000"])
            .arg(&wav_path)
            .arg(&m4a_path)
            .output()
            .map_err(|e| format!("failed to run afconvert: {e}"))?;
        let _ = std::fs::remove_file(&wav_path);
        if !status.status.success() {
            let stderr = String::from_utf8_lossy(&status.stderr).trim().to_owned();
            return Err(format!("afconvert failed: {stderr}"));
        }
        m4a_path
    };

    #[cfg(not(target_os = "macos"))]
    let final_path = wav_path;

    prune_old_notes(out_dir, MAX_KEPT_NOTES);
    Ok(final_path)
}

/// Keep at most `keep` most recent voice-note files in `dir`.
fn prune_old_notes(dir: &Path, keep: usize) {
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(SystemTime, PathBuf)> = read
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let name = path.file_name()?.to_str()?;
            if !name.starts_with("voice-note-") {
                return None;
            }
            let modified = entry.metadata().ok()?.modified().ok()?;
            Some((modified, path))
        })
        .collect();
    if files.len() <= keep {
        return;
    }
    files.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (_, path) in files.into_iter().skip(keep) {
        let _ = std::fs::remove_file(path);
    }
}

/// Copy `path` as a native macOS file URL (`«class furl»`) onto the system clipboard so `Cmd+V`
/// pastes the audio file into WhatsApp, Telegram, WeChat or Finder.
///
/// # Errors
/// Returns an explicit error if the file is missing or clipboard write fails.
pub(crate) fn copy_file_to_clipboard(path: &Path) -> Result<(), String> {
    if !path.is_file() {
        return Err(format!("audio file does not exist: {}", path.display()));
    }
    #[cfg(target_os = "macos")]
    {
        let output = Command::new("/usr/bin/osascript")
            .args([
                "-e",
                "on run argv",
                "-e",
                "set the clipboard to (POSIX file (item 1 of argv))",
                "-e",
                "end run",
                "--",
            ])
            .arg(path)
            .output()
            .map_err(|e| format!("failed to copy audio file to clipboard: {e}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(format!("clipboard copy failed: {stderr}"));
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        Err("file clipboard export is currently supported on macOS only".to_owned())
    }
}

/// Reveal `path` in Finder.
pub(crate) fn reveal_in_finder(path: &Path) -> Result<(), String> {
    if !path.is_file() {
        return Err(format!("audio file does not exist: {}", path.display()));
    }
    #[cfg(target_os = "macos")]
    {
        let status = Command::new("/usr/bin/open")
            .arg("-R")
            .arg(path)
            .status()
            .map_err(|e| format!("failed to open Finder: {e}"))?;
        if !status.success() {
            return Err(format!("open -R exited with {status}"));
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        Err("reveal in Finder is macOS only".to_owned())
    }
}

/// Stream `pcm` into any [`AudioSink`] in 20 ms chunks, respecting `cancel`, and wait until drained.
pub(crate) fn write_pcm_to_sink<S: AudioSink>(
    sink: &mut S,
    pcm: &[f32],
    sample_rate: u32,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let rate = SampleRate::new(sample_rate).map_err(|e| e.to_string())?;
    let chunk_len = ((sample_rate as usize) / 50).max(160); // 20 ms
    let mut seq = 0u64;
    let mut offset = 0usize;
    while offset < pcm.len() {
        if cancel.load(Ordering::Acquire) {
            sink.flush();
            return Ok(());
        }
        let end = (offset + chunk_len).min(pcm.len());
        let frame = AudioFrame::new(pcm[offset..end].to_vec(), rate, MonoTime::ZERO, seq)
            .map_err(|e| e.to_string())?;
        seq += 1;
        let outcome = sink.write(&frame);
        offset += outcome.accepted;
        if outcome.dropped > 0 {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    // Wait until the sink's playback ring drains (with a safety cap).
    let max_wait = Duration::from_millis(u64::from(duration_ms(pcm.len(), sample_rate)) + 1500);
    let started = std::time::Instant::now();
    while !cancel.load(Ordering::Acquire)
        && sink.queued() > Duration::from_millis(10)
        && started.elapsed() < max_wait
    {
        std::thread::sleep(Duration::from_millis(15));
    }
    if cancel.load(Ordering::Acquire) {
        sink.flush();
    }
    Ok(())
}

/// Subtle system sound cues for hotkey-driven voice notes.
#[derive(Clone, Copy, Debug)]
pub(crate) enum CueKind {
    /// Recording started (played synchronously BEFORE opening the mic so it never leaks).
    Start,
    /// Synthesized audio is ready (clipboard copied or virtual mic armed).
    Ready,
    /// Virtual-mic injection finished; user can release the chat app's record button to send.
    Done,
    /// Warning (e.g., chat app is recording from the wrong microphone instead of Ramflux Aura Mic).
    Warning,
}

#[cfg(target_os = "macos")]
fn cue_sound_path(kind: CueKind) -> &'static str {
    match kind {
        CueKind::Start => "/System/Library/Sounds/Tink.aiff",
        CueKind::Ready => "/System/Library/Sounds/Glass.aiff",
        CueKind::Done => "/System/Library/Sounds/Pop.aiff",
        CueKind::Warning => "/System/Library/Sounds/Basso.aiff",
    }
}

/// Play a gentle macOS system cue asynchronously so the user gets audio feedback without looking
/// away from WhatsApp / Telegram / WeChat. Best-effort: failures are silently ignored.
pub(crate) fn play_cue(kind: CueKind) {
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("/usr/bin/afplay")
            .args(["-v", "0.35", cue_sound_path(kind)])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = kind;
    }
}

/// Play a short cue and wait briefly for it to complete (used before opening the physical mic so
/// the start chime never leaks into the recorded speech).
pub(crate) fn play_cue_blocking(kind: CueKind) {
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("/usr/bin/afplay")
            .args(["-v", "0.35", cue_sound_path(kind)])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = kind;
    }
}

/// Play `pcm` locally on the configured output device (or system default) for preview.
pub(crate) fn play_preview(
    pcm: &[f32],
    sample_rate: u32,
    output_device: &str,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let dev = output_device.trim();
    let mut sink = if dev.is_empty() {
        cpal_output::open_default()
    } else {
        cpal_output::open_named(dev)
    }
    .map_err(|e| format!("cannot open local output for preview: {e}"))?;
    sink.start()
        .map_err(|e| format!("cannot start preview playback: {e}"))?;
    let result = write_pcm_to_sink(&mut sink, pcm, sample_rate, cancel);
    sink.stop();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_silence_removes_leading_and_trailing_zeros_keeping_margin() {
        let rate = 1000;
        let mut pcm = vec![0.0f32; 200];
        pcm.extend(vec![0.5f32; 100]);
        pcm.extend(vec![0.0f32; 200]);

        let trimmed = trim_silence(&pcm, rate);
        // 15 ms margin on each side -> 100 + 30 = 130 samples.
        assert_eq!(trimmed.len(), 130);
        assert!(trimmed.iter().any(|s| *s > 0.4));
    }

    #[test]
    fn trim_silence_keeps_quiet_audio_rather_than_erasing_it() {
        let quiet = vec![0.001f32; 50];
        assert_eq!(trim_silence(&quiet, 16_000), quiet);
        assert!(trim_silence(&[], 16_000).is_empty());
    }

    #[test]
    fn prepend_silence_adds_exact_lead_in() {
        let padded = prepend_silence(&[0.5, -0.5], 24_000, 30);
        assert_eq!(padded.len(), 720 + 2);
        assert!(padded[..720].iter().all(|&s| s == 0.0));
        assert_eq!(&padded[720..], &[0.5, -0.5]);
    }

    #[test]
    fn wav_encoding_writes_valid_riff_header_and_i16_payload() {
        let wav = encode_wav_i16(&[0.0, 1.0, -1.0], 24_000);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(wav.len(), 44 + 6);
        assert_eq!(i16::from_le_bytes([wav[44], wav[45]]), 0);
        assert_eq!(i16::from_le_bytes([wav[46], wav[47]]), 32_767);
        assert_eq!(i16::from_le_bytes([wav[48], wav[49]]), -32_767);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn export_audio_file_produces_non_empty_m4a() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pcm: Vec<f32> = (0..2400).map(|i| (i as f32 * 0.05).sin() * 0.3).collect();
        let path = export_audio_file(&pcm, 24_000, dir.path()).expect("m4a export");
        assert_eq!(path.extension().and_then(|e| e.to_str()), Some("m4a"));
        assert!(std::fs::metadata(&path).expect("meta").len() > 500);
    }
}
