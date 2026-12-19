//! Lock-free audio playback engine bridging decode/synth worker threads and a
//! real-time audio callback (e.g. Android AAudio or [`HeadlessSink`]).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::dsp::{LinearResampler, SynthDemoTrack};
use crate::ringbuf::{spsc_channel, SpscConsumer, SpscProducer};
use crate::vorbis::{decode_ogg_vorbis, DecodedPcm};
use crate::AudioError;

const DEFAULT_SAMPLE_RATE: u32 = 48_000;
const DEFAULT_CHANNELS: u16 = 2;
const RINGBUF_SECONDS: usize = 2;

/// Platform audio output sink abstraction.
pub trait AudioSink: Send {
    fn sample_rate(&self) -> u32;
    fn channels(&self) -> u16;
    fn start(&mut self) -> Result<(), AudioError>;
    fn pause(&mut self) -> Result<(), AudioError>;
    fn stop(&mut self) -> Result<(), AudioError>;
}

/// Non-hardware sink draining an [`SpscConsumer`] for tests and benchmarks.
pub struct HeadlessSink {
    sample_rate: u32,
    channels: u16,
    consumer: SpscConsumer,
    running: bool,
}

impl HeadlessSink {
    pub fn new(sample_rate: u32, channels: u16, consumer: SpscConsumer) -> Self {
        Self {
            sample_rate,
            channels,
            consumer,
            running: false,
        }
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    /// Reads interleaved samples from the consumer ring buffer into `out`.
    pub fn read_samples(&mut self, out: &mut [f32]) -> usize {
        if !self.running {
            out.fill(0.0);
            return 0;
        }
        let n = self.consumer.pop_slice(out);
        if n < out.len() {
            out[n..].fill(0.0);
        }
        n
    }
}

impl AudioSink for HeadlessSink {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn channels(&self) -> u16 {
        self.channels
    }

    fn start(&mut self) -> Result<(), AudioError> {
        self.running = true;
        Ok(())
    }

    fn pause(&mut self) -> Result<(), AudioError> {
        self.running = false;
        Ok(())
    }

    fn stop(&mut self) -> Result<(), AudioError> {
        self.running = false;
        self.consumer.clear();
        Ok(())
    }
}

/// Lightweight UI-visible snapshot of playback telemetry.
#[derive(Debug, Clone, PartialEq)]
pub struct PlaybackSnapshot {
    pub playing: bool,
    pub position_ms: u32,
    pub duration_ms: u32,
    pub volume: f32,
    pub rms_left: f32,
    pub rms_right: f32,
    pub buffered_pct: f32,
    pub xruns: u32,
    pub track_id: String,
}

enum SourceSpec {
    Pcm(Arc<DecodedPcm>),
    Synth { seed: u32, duration_ms: u32 },
}

struct SharedState {
    playing: AtomicBool,
    position_frames: AtomicU64,
    duration_ms: AtomicU32,
    volume_bits: AtomicU32,
    rms_left_bits: AtomicU32,
    rms_right_bits: AtomicU32,
    xruns: AtomicU32,
    generation: AtomicU64,
    seek_target_frames: AtomicU64,
    seek_pending: AtomicBool,
    stop_worker: AtomicBool,
    track_id: Mutex<String>,
}

/// Real-time-safe audio playback engine with background decode/synth worker
/// and lock-free SPSC sample transport.
pub struct AudioEngine {
    sample_rate: u32,
    channels: u16,
    consumer: SpscConsumer,
    state: Arc<SharedState>,
    worker: Mutex<Option<JoinHandle<SpscProducer>>>,
    idle_producer: Mutex<Option<SpscProducer>>,
    /// Dedicated atomic gain state read/updated directly by the RT callback (no mutex).
    rt_gain_current_bits: AtomicU32,
}

impl Default for AudioEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioEngine {
    /// Creates an engine targeting stereo 48 kHz output (Android AAudio default).
    pub fn new() -> Self {
        Self::new_with_format(DEFAULT_SAMPLE_RATE, DEFAULT_CHANNELS)
    }

    /// Creates an engine targeting a specific output sample rate and channel count.
    pub fn new_with_format(sample_rate: u32, channels: u16) -> Self {
        let sr = sample_rate.max(8000);
        let ch = channels.max(1);
        let cap_samples = sr as usize * ch as usize * RINGBUF_SECONDS;
        let (producer, consumer) = spsc_channel(cap_samples);

        Self {
            sample_rate: sr,
            channels: ch,
            consumer,
            state: Arc::new(SharedState {
                playing: AtomicBool::new(false),
                position_frames: AtomicU64::new(0),
                duration_ms: AtomicU32::new(0),
                volume_bits: AtomicU32::new(0.85f32.to_bits()),
                rms_left_bits: AtomicU32::new(0.0f32.to_bits()),
                rms_right_bits: AtomicU32::new(0.0f32.to_bits()),
                xruns: AtomicU32::new(0),
                generation: AtomicU64::new(0),
                seek_target_frames: AtomicU64::new(0),
                seek_pending: AtomicBool::new(false),
                stop_worker: AtomicBool::new(false),
                track_id: Mutex::new(String::new()),
            }),
            worker: Mutex::new(None),
            idle_producer: Mutex::new(Some(producer)),
            rt_gain_current_bits: AtomicU32::new(0.85f32.to_bits()),
        }
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn channels(&self) -> u16 {
        self.channels
    }

    /// Decodes an Ogg Vorbis track and starts streaming it through the SPSC buffer.
    pub fn play_ogg(
        &self,
        track_id: impl Into<String>,
        bytes: impl AsRef<[u8]>,
    ) -> Result<(), AudioError> {
        let pcm = decode_ogg_vorbis(bytes.as_ref())?;
        self.play_pcm(track_id, pcm);
        Ok(())
    }

    /// Plays an already-decoded PCM buffer with resampling to the engine rate.
    pub fn play_pcm(&self, track_id: impl Into<String>, pcm: DecodedPcm) {
        let frames = pcm.samples.len() / pcm.channels.max(1) as usize;
        let duration_ms = ((frames as u64 * 1000) / pcm.sample_rate.max(1) as u64) as u32;
        self.start_source(track_id.into(), duration_ms, SourceSpec::Pcm(Arc::new(pcm)));
    }

    /// Plays a procedural warm polyphonic chord synth track (offline demo mode).
    pub fn play_demo_synth(&self, track_id: impl Into<String>, seed: u32, duration_ms: u32) {
        self.start_source(
            track_id.into(),
            duration_ms,
            SourceSpec::Synth { seed, duration_ms },
        );
    }

    fn reclaim_producer(&self) -> SpscProducer {
        self.state.stop_worker.store(true, Ordering::Release);
        if let Some(handle) = self.worker.lock().unwrap().take() {
            if let Ok(prod) = handle.join() {
                *self.idle_producer.lock().unwrap() = Some(prod);
            }
        }
        self.state.stop_worker.store(false, Ordering::Release);
        self.idle_producer
            .lock()
            .unwrap()
            .take()
            .expect("SPSC producer must be available after worker join")
    }

    fn start_source(&self, track_id: String, duration_ms: u32, spec: SourceSpec) {
        let new_gen = self.state.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let mut producer = self.reclaim_producer();

        // Drain stale audio from the previous track.
        self.consumer.clear_shared();

        self.state.position_frames.store(0, Ordering::Release);
        self.state.duration_ms.store(duration_ms, Ordering::Release);
        self.state.seek_pending.store(false, Ordering::Release);
        self.state.playing.store(true, Ordering::Release);
        self.state.xruns.store(0, Ordering::Release);
        self.state
            .rms_left_bits
            .store(0.0f32.to_bits(), Ordering::Release);
        self.state
            .rms_right_bits
            .store(0.0f32.to_bits(), Ordering::Release);
        *self.state.track_id.lock().unwrap() = track_id;

        let out_sr = self.sample_rate;
        let out_ch = self.channels as usize;
        let state = Arc::clone(&self.state);

        let handle = thread::Builder::new()
            .name("spotifast-audio-decode".into())
            .spawn(move || {
                worker_loop(spec, out_sr, out_ch, new_gen, &state, &mut producer);
                producer
            })
            .expect("spawn audio worker");

        *self.worker.lock().unwrap() = Some(handle);
    }

    pub fn toggle_play_pause(&self) {
        let prev = self.state.playing.load(Ordering::Acquire);
        self.state.playing.store(!prev, Ordering::Release);
    }

    pub fn pause(&self) {
        self.state.playing.store(false, Ordering::Release);
    }

    pub fn resume(&self) {
        self.state.playing.store(true, Ordering::Release);
    }

    pub fn stop(&self) {
        self.state.playing.store(false, Ordering::Release);
        self.state.generation.fetch_add(1, Ordering::AcqRel);
        let prod = self.reclaim_producer();
        *self.idle_producer.lock().unwrap() = Some(prod);
        self.consumer.clear_shared();
        self.state.position_frames.store(0, Ordering::Release);
    }

    pub fn seek_ms(&self, ms: u32) {
        let dur = self.state.duration_ms.load(Ordering::Acquire);
        let clamped = if dur > 0 { ms.min(dur) } else { ms };
        let frame = (clamped as u64 * self.sample_rate as u64) / 1000;
        self.state
            .seek_target_frames
            .store(frame, Ordering::Release);
        self.state.seek_pending.store(true, Ordering::Release);
        self.state.position_frames.store(frame, Ordering::Release);
        self.consumer.clear_shared();
    }

    pub fn set_volume(&self, volume: f32) {
        let v = volume.clamp(0.0, 1.0);
        self.state.volume_bits.store(v.to_bits(), Ordering::Release);
    }

    pub fn snapshot(&self) -> PlaybackSnapshot {
        let playing = self.state.playing.load(Ordering::Acquire);
        let pos_frames = self.state.position_frames.load(Ordering::Acquire);
        let position_ms = ((pos_frames * 1000) / self.sample_rate.max(1) as u64) as u32;
        let duration_ms = self.state.duration_ms.load(Ordering::Acquire);
        let volume = f32::from_bits(self.state.volume_bits.load(Ordering::Acquire));
        let rms_left = f32::from_bits(self.state.rms_left_bits.load(Ordering::Acquire));
        let rms_right = f32::from_bits(self.state.rms_right_bits.load(Ordering::Acquire));
        let buffered_pct = (self.consumer.len() as f32 / self.consumer.capacity().max(1) as f32
            * 100.0)
            .clamp(0.0, 100.0);
        let xruns = self.state.xruns.load(Ordering::Acquire);
        let track_id = self.state.track_id.lock().unwrap().clone();

        PlaybackSnapshot {
            playing,
            position_ms,
            duration_ms,
            volume,
            rms_left,
            rms_right,
            buffered_pct,
            xruns,
            track_id,
        }
    }

    /// Real-time-safe audio callback entry point (e.g. for Android AAudio).
    ///
    /// Strictly **zero mutexes** and **zero heap allocations**. Uses only
    /// `Acquire`/`Release` atomics and the lock-free SPSC ring buffer.
    pub fn render_callback_f32(&self, out: &mut [f32]) {
        if out.is_empty() {
            return;
        }
        if !self.state.playing.load(Ordering::Acquire) {
            out.fill(0.0);
            self.state
                .rms_left_bits
                .store(0.0f32.to_bits(), Ordering::Release);
            self.state
                .rms_right_bits
                .store(0.0f32.to_bits(), Ordering::Release);
            return;
        }

        let got = self.consumer.pop_slice_shared(out);
        if got < out.len() {
            out[got..].fill(0.0);
            self.state.xruns.fetch_add(1, Ordering::Relaxed);
        }

        let ch = self.channels.max(1) as usize;
        let frames_read = got / ch;
        self.state
            .position_frames
            .fetch_add(frames_read as u64, Ordering::Relaxed);

        let target_gain = f32::from_bits(self.state.volume_bits.load(Ordering::Acquire));
        let mut gain = f32::from_bits(self.rt_gain_current_bits.load(Ordering::Relaxed));
        let coeff = 0.004f32;

        let mut sum_l = 0.0f32;
        let mut sum_r = 0.0f32;
        let mut n_frames = 0usize;

        for frame in out.chunks_mut(ch) {
            gain += (target_gain - gain) * coeff;
            for (c, s) in frame.iter_mut().enumerate() {
                let scaled = *s * gain;
                let limited = if scaled.abs() <= 0.85 {
                    scaled
                } else {
                    scaled.tanh()
                };
                *s = limited;
                if c == 0 {
                    sum_l += limited * limited;
                } else if c == 1 {
                    sum_r += limited * limited;
                }
            }
            n_frames += 1;
        }
        self.rt_gain_current_bits
            .store(gain.to_bits(), Ordering::Relaxed);

        if n_frames > 0 {
            let rms_l = (sum_l / n_frames as f32).sqrt();
            let rms_r = if ch >= 2 {
                (sum_r / n_frames as f32).sqrt()
            } else {
                rms_l
            };
            self.state
                .rms_left_bits
                .store(rms_l.to_bits(), Ordering::Release);
            self.state
                .rms_right_bits
                .store(rms_r.to_bits(), Ordering::Release);
        }
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.state.stop_worker.store(true, Ordering::Release);
        self.state.playing.store(false, Ordering::Release);
        if let Some(handle) = self.worker.lock().unwrap().take() {
            let _ = handle.join();
        }
    }
}

fn worker_loop(
    spec: SourceSpec,
    out_sr: u32,
    out_ch: usize,
    gen: u64,
    state: &SharedState,
    producer: &mut SpscProducer,
) {
    match spec {
        SourceSpec::Pcm(pcm) => {
            let in_ch = pcm.channels.max(1) as usize;
            let in_frames = pcm.samples.len() / in_ch;
            let mut cursor_frame = 0usize;
            let mut resampler = LinearResampler::new(pcm.sample_rate, out_sr, out_ch as u16);
            let mut converted = Vec::with_capacity(4096 * out_ch);
            let mut resampled = Vec::with_capacity(4096 * out_ch);
            let chunk_frames = 1024usize;

            while !state.stop_worker.load(Ordering::Acquire)
                && state.generation.load(Ordering::Acquire) == gen
            {
                if state.seek_pending.swap(false, Ordering::AcqRel) {
                    let target_out = state.seek_target_frames.load(Ordering::Acquire);
                    let target_in = (target_out * pcm.sample_rate as u64) / out_sr.max(1) as u64;
                    cursor_frame = (target_in as usize).min(in_frames);
                    resampler.reset();
                    resampled.clear();
                }

                if cursor_frame >= in_frames {
                    // Wait briefly for possible seek; otherwise stay idle.
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }

                let end = (cursor_frame + chunk_frames).min(in_frames);
                converted.clear();
                for f in cursor_frame..end {
                    let base = f * in_ch;
                    for c in 0..out_ch {
                        let src_c = if c < in_ch { c } else { in_ch - 1 };
                        converted.push(pcm.samples[base + src_c]);
                    }
                }
                cursor_frame = end;

                resampled.clear();
                resampler.process(&converted, &mut resampled);

                let mut written = 0usize;
                while written < resampled.len()
                    && !state.stop_worker.load(Ordering::Acquire)
                    && state.generation.load(Ordering::Acquire) == gen
                {
                    if state.seek_pending.load(Ordering::Acquire) {
                        break;
                    }
                    let n = producer.push_slice(&resampled[written..]);
                    written += n;
                    if n == 0 {
                        thread::sleep(Duration::from_millis(4));
                    }
                }
            }
        }
        SourceSpec::Synth { seed, duration_ms } => {
            let mut synth = SynthDemoTrack::new(out_sr, seed, duration_ms);
            let mut buf = vec![0.0f32; 1024 * out_ch.max(2)];
            let mut out_buf = vec![0.0f32; 1024 * out_ch];

            while !state.stop_worker.load(Ordering::Acquire)
                && state.generation.load(Ordering::Acquire) == gen
            {
                if state.seek_pending.swap(false, Ordering::AcqRel) {
                    let target_out = state.seek_target_frames.load(Ordering::Acquire) as usize;
                    synth.seek_frame(target_out);
                }
                if synth.is_finished() {
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }
                let frames = synth.render_stereo(&mut buf[..1024 * 2]);
                if frames == 0 {
                    continue;
                }
                let slice = if out_ch == 2 {
                    &buf[..frames * 2]
                } else {
                    for f in 0..frames {
                        for c in 0..out_ch {
                            out_buf[f * out_ch + c] = if c == 0 {
                                (buf[f * 2] + buf[f * 2 + 1]) * 0.5
                            } else {
                                buf[f * 2 + (c % 2)]
                            };
                        }
                    }
                    &out_buf[..frames * out_ch]
                };

                let mut written = 0usize;
                while written < slice.len()
                    && !state.stop_worker.load(Ordering::Acquire)
                    && state.generation.load(Ordering::Acquire) == gen
                {
                    if state.seek_pending.load(Ordering::Acquire) {
                        break;
                    }
                    let n = producer.push_slice(&slice[written..]);
                    written += n;
                    if n == 0 {
                        thread::sleep(Duration::from_millis(4));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_demo_synth_and_rt_callback() {
        let engine = AudioEngine::new();
        engine.play_demo_synth("demo-1", 3, 5_000);
        // Let background worker prefill the lock-free SPSC ring buffer.
        let mut waited = 0;
        while engine.snapshot().buffered_pct < 10.0 && waited < 200 {
            thread::sleep(Duration::from_millis(5));
            waited += 1;
        }
        let mut out = vec![0.0f32; 1024 * 2];
        // Advance past the initial soft fade-in ramp (120 ms).
        for _ in 0..8 {
            engine.render_callback_f32(&mut out);
        }
        let snap = engine.snapshot();
        assert!(snap.playing);
        assert_eq!(snap.track_id, "demo-1");
        assert!(snap.duration_ms == 5_000);
        assert!(snap.rms_left > 0.01 && snap.rms_right > 0.01);
        assert!(snap.position_ms > 0);

        engine.set_volume(0.5);
        engine.toggle_play_pause();
        assert!(!engine.snapshot().playing);
        engine.render_callback_f32(&mut out);
        assert!(out.iter().all(|&s| s == 0.0));

        engine.seek_ms(2_500);
        assert_eq!(engine.snapshot().position_ms, 2_500);
        engine.stop();
        assert!(!engine.snapshot().playing);
    }

    #[test]
    fn headless_sink_drains_ringbuf() {
        let (mut tx, rx) = spsc_channel(32);
        let mut sink = HeadlessSink::new(48000, 2, rx);
        assert_eq!(sink.sample_rate(), 48000);
        assert_eq!(sink.channels(), 2);
        sink.start().unwrap();
        tx.push_slice(&[0.2, -0.2, 0.4, -0.4]);
        let mut buf = [0.0f32; 4];
        assert_eq!(sink.read_samples(&mut buf), 4);
        assert_eq!(buf, [0.2, -0.2, 0.4, -0.4]);
        sink.pause().unwrap();
        sink.read_samples(&mut buf);
        assert_eq!(buf, [0.0; 4]);
        sink.stop().unwrap();
    }
}
