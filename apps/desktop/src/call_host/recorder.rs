//! Local non-blocking 4-track call audio recorder so the owner can audit both translated streams
//! and both original voices after a call.
//!
//! Each translated call saves a timestamped folder under `<data_dir>/call-recordings/call-.../`:
//! - `01_translated_stereo.m4a` (Left = outgoing translated sent to peer, Right = incoming
//!   translated heard locally) — single file to replay the entire dual-stream translated call.
//! - `02_original_stereo.m4a` (Left = local mic original, Right = peer original).
//! - `outgoing_translated.wav`, `incoming_translated.wav`, `outgoing_original.wav`,
//!   `incoming_original.wav` (24 kHz mono 16-bit PCM, wall-clock aligned).
//!
//! All disk I/O and resampling run on a dedicated background thread (`rfa-call-rec`). Audio
//! pumps forward frames via `try_send` on a bounded channel so recording can never block real-time
//! audio or introduce latency.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use chrono::Local;
use rfa_audio::resample::MonoResampler;
use rfa_media::AudioFrame;
use rfa_ports::{
    AudioSink, AudioSource, EndpointError, EndpointHealth, SinkInfo, SourceInfo, WriteOutcome,
};

/// Recording sample rate: preserves Qwen3-TTS's full 24 kHz bandwidth at half the size of 48 kHz.
const RECORD_RATE: u32 = 24_000;
/// Bounded queue depth between audio pumps and the disk writer (~10 s of 4-track 20 ms frames).
const CHANNEL_CAPACITY: usize = 2048;
/// Gap threshold above which silent padding is inserted to keep all 4 tracks wall-clock aligned.
const ALIGN_GAP_SAMPLES: usize = (RECORD_RATE as usize) / 10; // 100 ms
/// Maximum number of call recording folders retained in `data_dir/call-recordings/`.
const MAX_KEPT_CALLS: usize = 20;

/// Which of the four synchronized call tracks a frame belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Track {
    OutgoingOriginal = 0,
    OutgoingTranslated = 1,
    IncomingOriginal = 2,
    IncomingTranslated = 3,
}

impl Track {
    const ALL: [Self; 4] = [
        Self::OutgoingOriginal,
        Self::OutgoingTranslated,
        Self::IncomingOriginal,
        Self::IncomingTranslated,
    ];

    const fn file_name(self) -> &'static str {
        match self {
            Self::OutgoingOriginal => "outgoing_original.wav",
            Self::OutgoingTranslated => "outgoing_translated.wav",
            Self::IncomingOriginal => "incoming_original.wav",
            Self::IncomingTranslated => "incoming_translated.wav",
        }
    }
}

struct ChunkMsg {
    track: Track,
    elapsed_ms: u64,
    rate_hz: u32,
    samples: Vec<f32>,
}

/// Shared handle cloned by `TeeSource` / `TeeSink` wrappers on the outgoing and incoming pumps.
#[derive(Clone)]
pub(crate) struct RecorderTap {
    tx: SyncSender<ChunkMsg>,
    started: Instant,
}

impl RecorderTap {
    fn push(&self, track: Track, frame: &AudioFrame) {
        let samples = frame.samples();
        if samples.is_empty() {
            return;
        }
        let elapsed_ms = self.started.elapsed().as_millis() as u64;
        let _ = self.tx.try_send(ChunkMsg {
            track,
            elapsed_ms,
            rate_hz: frame.rate().hz(),
            samples: samples.to_vec(),
        });
    }
}

/// Owns the call recording session; dropping it closes the sender once all wrapped endpoints drop
/// and lets the background writer finalize the WAV + stereo `.m4a` files cleanly.
pub(crate) struct CallRecorder {
    tap: RecorderTap,
    dir: PathBuf,
    _writer: Arc<WriterGuard>,
}

struct WriterGuard(Option<JoinHandle<()>>);

impl Drop for WriterGuard {
    fn drop(&mut self) {
        // Detached on drop if pumps are still draining; the thread exits immediately once all
        // `RecorderTap` senders drop when the pumps stop.
        let _ = self.0.take();
    }
}

impl CallRecorder {
    /// Start a new timestamped call recording under `data_dir/call-recordings/`.
    pub(crate) fn start(data_dir: &Path) -> Option<Self> {
        let root = data_dir.join("call-recordings");
        let stamp = Local::now().format("%Y%m%d-%H%M%S");
        let dir = root.join(format!("call-{stamp}"));
        let (tx, rx) = mpsc::sync_channel(CHANNEL_CAPACITY);
        let started = Instant::now();
        let writer_dir = dir.clone();
        let writer_root = root;
        let handle = std::thread::Builder::new()
            .name("rfa-call-rec".into())
            .spawn(move || run_writer(rx, &writer_root, &writer_dir))
            .ok()?;
        tracing::info!(dir = %dir.display(), "call audio recording started");
        Some(Self {
            tap: RecorderTap { tx, started },
            dir,
            _writer: Arc::new(WriterGuard(Some(handle))),
        })
    }

    /// Directory where this call's recordings will be written.
    #[allow(dead_code)]
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// Clone a non-blocking tap handle for wrapping an endpoint.
    pub(crate) fn tap(&self) -> RecorderTap {
        self.tap.clone()
    }
}

/// Wraps an [`AudioSource`] and non-blockingly forwards captured frames to [`RecorderTap`].
pub(crate) struct TeeSource<S> {
    inner: S,
    tap: RecorderTap,
    track: Track,
}

impl<S> TeeSource<S> {
    pub(crate) fn new(inner: S, tap: RecorderTap, track: Track) -> Self {
        Self { inner, tap, track }
    }
}

impl<S: AudioSource> AudioSource for TeeSource<S> {
    fn start(&mut self) -> Result<SourceInfo, EndpointError> {
        self.inner.start()
    }

    fn read(&mut self, out: &mut Vec<AudioFrame>, max_wait: Duration) -> Result<(), EndpointError> {
        let before = out.len();
        self.inner.read(out, max_wait)?;
        for frame in &out[before..] {
            self.tap.push(self.track, frame);
        }
        Ok(())
    }

    fn health(&self) -> EndpointHealth {
        self.inner.health()
    }

    fn stop(&mut self) {
        self.inner.stop();
    }
}

/// Wraps an [`AudioSink`] and non-blockingly forwards played frames to [`RecorderTap`].
pub(crate) struct TeeSink<S> {
    inner: S,
    tap: RecorderTap,
    track: Track,
}

impl<S> TeeSink<S> {
    pub(crate) fn new(inner: S, tap: RecorderTap, track: Track) -> Self {
        Self { inner, tap, track }
    }
}

impl<S: AudioSink> AudioSink for TeeSink<S> {
    fn start(&mut self) -> Result<SinkInfo, EndpointError> {
        self.inner.start()
    }

    fn write(&mut self, frame: &AudioFrame) -> WriteOutcome {
        let outcome = self.inner.write(frame);
        if outcome.accepted > 0 {
            self.tap.push(self.track, frame);
        }
        outcome
    }

    fn flush(&mut self) {
        self.inner.flush();
    }

    fn queued(&self) -> Duration {
        self.inner.queued()
    }

    fn health(&self) -> EndpointHealth {
        self.inner.health()
    }

    fn stop(&mut self) {
        self.inner.stop();
    }
}

#[derive(Default)]
struct TrackBuffer {
    samples: Vec<f32>,
    resampler: Option<(u32, MonoResampler)>,
}

impl TrackBuffer {
    fn push(&mut self, elapsed_ms: u64, rate_hz: u32, input: &[f32]) {
        if input.is_empty() || rate_hz == 0 {
            return;
        }
        let target_pos = ((elapsed_ms * u64::from(RECORD_RATE)) / 1000) as usize;
        if target_pos > self.samples.len().saturating_add(ALIGN_GAP_SAMPLES) {
            self.samples.resize(target_pos, 0.0);
        }
        if rate_hz == RECORD_RATE {
            self.samples.extend_from_slice(input);
            return;
        }
        let need_new = self.resampler.as_ref().is_none_or(|(r, _)| *r != rate_hz);
        if need_new {
            match MonoResampler::new(rate_hz, RECORD_RATE) {
                Ok(conv) => self.resampler = Some((rate_hz, conv)),
                Err(_) => return,
            }
        }
        if let Some((_, conv)) = self.resampler.as_mut()
            && let Ok(out) = conv.push_samples(input)
        {
            self.samples.extend_from_slice(&out);
        }
    }
}

fn run_writer(rx: Receiver<ChunkMsg>, root: &Path, dir: &Path) {
    let mut tracks: [TrackBuffer; 4] = std::array::from_fn(|_| TrackBuffer::default());
    while let Ok(msg) = rx.recv() {
        tracks[msg.track as usize].push(msg.elapsed_ms, msg.rate_hz, &msg.samples);
    }

    let max_len = tracks.iter().map(|t| t.samples.len()).max().unwrap_or(0);
    // Skip creating empty directories if the call failed before any audio flowed.
    if max_len < (RECORD_RATE as usize) / 4 {
        return;
    }

    if let Err(e) = std::fs::create_dir_all(dir) {
        tracing::warn!(error = %e, dir = %dir.display(), "cannot create call recording directory");
        return;
    }

    for track in Track::ALL {
        let buf = &tracks[track as usize].samples;
        if buf.is_empty() {
            continue;
        }
        let wav = encode_wav_mono_i16(buf, RECORD_RATE);
        let path = dir.join(track.file_name());
        if let Err(e) = std::fs::write(&path, wav) {
            tracing::warn!(error = %e, path = %path.display(), "failed to write call track WAV");
        }
    }

    write_stereo_mix(
        dir,
        "01_translated_stereo",
        &tracks[Track::OutgoingTranslated as usize].samples,
        &tracks[Track::IncomingTranslated as usize].samples,
    );
    write_stereo_mix(
        dir,
        "02_original_stereo",
        &tracks[Track::OutgoingOriginal as usize].samples,
        &tracks[Track::IncomingOriginal as usize].samples,
    );

    prune_old_recordings(root, MAX_KEPT_CALLS);
    let duration_s = max_len as f64 / f64::from(RECORD_RATE);
    tracing::info!(
        dir = %dir.display(),
        duration_s = format_args!("{duration_s:.1}"),
        "call audio recording saved"
    );
}

fn write_stereo_mix(dir: &Path, stem: &str, left: &[f32], right: &[f32]) {
    if left.is_empty() && right.is_empty() {
        return;
    }
    let wav_bytes = encode_wav_stereo_i16(left, right, RECORD_RATE);
    let wav_path = dir.join(format!("{stem}.wav"));
    if let Err(e) = std::fs::write(&wav_path, wav_bytes) {
        tracing::warn!(error = %e, path = %wav_path.display(), "failed to write stereo mix WAV");
        return;
    }
    #[cfg(target_os = "macos")]
    {
        let m4a_path = dir.join(format!("{stem}.m4a"));
        let ok = Command::new("/usr/bin/afconvert")
            .args(["-f", "m4af", "-d", "aac", "-b", "96000"])
            .arg(&wav_path)
            .arg(&m4a_path)
            .output()
            .is_ok_and(|o| o.status.success());
        if ok {
            let _ = std::fs::remove_file(&wav_path);
        }
    }
}

fn sample_to_i16(sample: f32) -> i16 {
    (sample.clamp(-1.0, 1.0) * 32_767.0).round() as i16
}

fn encode_wav_mono_i16(pcm: &[f32], sample_rate: u32) -> Vec<u8> {
    let data_bytes = (pcm.len() * 2) as u32;
    let mut out = wav_header(1, sample_rate, data_bytes);
    for &s in pcm {
        out.extend_from_slice(&sample_to_i16(s).to_le_bytes());
    }
    out
}

fn encode_wav_stereo_i16(left: &[f32], right: &[f32], sample_rate: u32) -> Vec<u8> {
    let len = left.len().max(right.len());
    let data_bytes = (len * 4) as u32;
    let mut out = wav_header(2, sample_rate, data_bytes);
    for i in 0..len {
        let l = left.get(i).copied().unwrap_or(0.0);
        let r = right.get(i).copied().unwrap_or(0.0);
        out.extend_from_slice(&sample_to_i16(l).to_le_bytes());
        out.extend_from_slice(&sample_to_i16(r).to_le_bytes());
    }
    out
}

fn wav_header(channels: u16, sample_rate: u32, data_bytes: u32) -> Vec<u8> {
    let riff_size = 36u32.saturating_add(data_bytes);
    let block_align = channels.saturating_mul(2);
    let byte_rate = sample_rate.saturating_mul(u32::from(block_align));
    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    out
}

fn prune_old_recordings(root: &Path, keep: usize) {
    let Ok(read) = std::fs::read_dir(root) else {
        return;
    };
    let mut dirs: Vec<(SystemTime, PathBuf)> = read
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_dir() {
                return None;
            }
            let name = path.file_name()?.to_str()?;
            if !name.starts_with("call-") {
                return None;
            }
            let modified = entry.metadata().ok()?.modified().ok()?;
            Some((modified, path))
        })
        .collect();
    if dirs.len() <= keep {
        return;
    }
    dirs.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (_, path) in dirs.into_iter().skip(keep) {
        let _ = std::fs::remove_dir_all(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_wav_interleaves_left_and_right_channels_and_pads_shorter_side() {
        let wav = encode_wav_stereo_i16(&[1.0, -1.0], &[0.5], 24_000);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(u16::from_le_bytes([wav[22], wav[23]]), 2);
        assert_eq!(wav.len(), 44 + 8);
        assert_eq!(i16::from_le_bytes([wav[44], wav[45]]), 32_767);
        assert_eq!(i16::from_le_bytes([wav[46], wav[47]]), 16_384);
        assert_eq!(i16::from_le_bytes([wav[48], wav[49]]), -32_767);
        assert_eq!(i16::from_le_bytes([wav[50], wav[51]]), 0);
    }

    #[test]
    fn track_buffer_pads_large_wall_clock_gaps_and_resamples_48k_to_24k() {
        let mut buf = TrackBuffer::default();
        let samples_48k = vec![0.25f32; 9600]; // 200 ms at 48 kHz
        buf.push(500, 48_000, &samples_48k);
        // 500 ms padding = 12_000 samples + resampled 24 kHz blocks (~4096+ samples).
        assert!(buf.samples.len() >= 15_000, "got {}", buf.samples.len());
        assert!(buf.samples[..12_000].iter().all(|&s| s == 0.0));
        assert!(buf.samples[12_500..].iter().any(|&s| s > 0.1));
    }
}
