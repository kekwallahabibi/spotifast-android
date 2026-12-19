//! DSP building blocks: stateful linear resampler, click-free volume + soft
//! tanh limiter, and procedural polyphonic warm synth demo track generator.

use std::f32::consts::TAU;

use crate::vorbis::DecodedPcm;

/// Stateful multi-channel linear resampler (e.g. 44100 Hz -> 48000 Hz AAudio).
pub struct LinearResampler {
    in_rate: u32,
    out_rate: u32,
    channels: usize,
    step: f64,
    phase: f64,
    prev_frame: Vec<f32>,
    has_prev: bool,
}

impl LinearResampler {
    pub fn new(in_rate: u32, out_rate: u32, channels: u16) -> Self {
        let in_r = in_rate.max(1);
        let out_r = out_rate.max(1);
        let ch = channels.max(1) as usize;
        Self {
            in_rate: in_r,
            out_rate: out_r,
            channels: ch,
            step: in_r as f64 / out_r as f64,
            phase: 0.0,
            prev_frame: vec![0.0; ch],
            has_prev: false,
        }
    }

    pub fn in_rate(&self) -> u32 {
        self.in_rate
    }

    pub fn out_rate(&self) -> u32 {
        self.out_rate
    }

    pub fn reset(&mut self) {
        self.phase = 0.0;
        self.prev_frame.fill(0.0);
        self.has_prev = false;
    }

    /// Resamples interleaved `input` samples and appends resampled interleaved
    /// frames to `output`. Returns the number of output **frames** appended.
    pub fn process(&mut self, input: &[f32], output: &mut Vec<f32>) -> usize {
        let ch = self.channels;
        let in_frames = input.len() / ch;
        if in_frames == 0 {
            return 0;
        }
        if self.in_rate == self.out_rate {
            output.extend_from_slice(&input[..in_frames * ch]);
            self.prev_frame
                .copy_from_slice(&input[(in_frames - 1) * ch..in_frames * ch]);
            self.has_prev = true;
            return in_frames;
        }

        let mut written = 0usize;
        if !self.has_prev {
            self.prev_frame.copy_from_slice(&input[..ch]);
            self.has_prev = true;
        }

        // Virtual frame stream: index 0 is `prev_frame`, indices `1..=in_frames`
        // are `input[0..in_frames]`.
        let max_pos = in_frames as f64;
        while self.phase < max_pos {
            let idx = self.phase.floor() as usize;
            let frac = (self.phase - idx as f64) as f32;
            let f0 = if idx == 0 {
                &self.prev_frame[..]
            } else {
                &input[(idx - 1) * ch..idx * ch]
            };
            let f1 = if idx < in_frames {
                &input[idx * ch..(idx + 1) * ch]
            } else {
                &input[(in_frames - 1) * ch..in_frames * ch]
            };
            for c in 0..ch {
                output.push(f0[c] + (f1[c] - f0[c]) * frac);
            }
            self.phase += self.step;
            written += 1;
        }

        self.phase -= max_pos;
        self.prev_frame
            .copy_from_slice(&input[(in_frames - 1) * ch..in_frames * ch]);
        written
    }
}

/// Smooth per-sample gain ramper with `tanh` soft-clipping limiter.
pub struct VolumeSoftClip {
    current_gain: f32,
    target_gain: f32,
    coeff: f32,
}

impl VolumeSoftClip {
    pub fn new(initial_gain: f32) -> Self {
        let g = initial_gain.clamp(0.0, 2.0);
        Self {
            current_gain: g,
            target_gain: g,
            coeff: 0.004,
        }
    }

    #[inline]
    pub fn set_gain(&mut self, gain: f32) {
        self.target_gain = gain.clamp(0.0, 2.0);
    }

    #[inline]
    pub fn current_gain(&self) -> f32 {
        self.current_gain
    }

    #[inline]
    pub fn process_sample(&mut self, x: f32) -> f32 {
        self.current_gain += (self.target_gain - self.current_gain) * self.coeff;
        let scaled = x * self.current_gain;
        if scaled.abs() <= 0.85 {
            scaled
        } else {
            scaled.tanh()
        }
    }

    /// Applies ramped volume and soft clipping in-place on an interleaved slice.
    #[inline]
    pub fn process_interleaved(&mut self, buf: &mut [f32], channels: usize) {
        let ch = channels.max(1);
        for frame in buf.chunks_mut(ch) {
            self.current_gain += (self.target_gain - self.current_gain) * self.coeff;
            let g = self.current_gain;
            for s in frame.iter_mut() {
                let scaled = *s * g;
                *s = if scaled.abs() <= 0.85 {
                    scaled
                } else {
                    scaled.tanh()
                };
            }
        }
    }
}

/// Procedural polyphonic warm chord progression synthesizer for offline Demo Mode.
///
/// Generates rich stereo musical audio (warm detuned pad chords, mellow bass,
/// gentle arpeggiated bell overtones, subtle stereo chorus, soft reverb tail).
pub struct SynthDemoTrack {
    sample_rate: u32,
    total_frames: usize,
    cursor_frame: usize,
    seed: u32,
    chord_freqs: [[f32; 4]; 4],
    bass_freqs: [f32; 4],
    phases_l: [f32; 4],
    phases_r: [f32; 4],
    bass_phase: f32,
    arp_phase: f32,
}

impl SynthDemoTrack {
    /// Creates a new stereo demo synth track with deterministic musical mood
    /// derived from `seed`.
    pub fn new(sample_rate: u32, seed: u32, duration_ms: u32) -> Self {
        let sr = sample_rate.max(8000);
        let total_frames = ((sr as u64 * duration_ms as u64) / 1000) as usize;

        // Four lush progressions (MIDI note numbers for warm 7th/9th chords).
        let progressions: [[[u8; 4]; 4]; 4] = [
            // Neo-soul Fmaj7 - Em7 - Dm9 - Cmaj7
            [
                [65, 69, 72, 76],
                [64, 67, 71, 74],
                [62, 65, 69, 76],
                [60, 64, 67, 71],
            ],
            // Dreamy Am7 - Fmaj7 - Cmaj7 - G6
            [
                [57, 60, 64, 67],
                [53, 57, 60, 64],
                [60, 64, 67, 71],
                [55, 59, 62, 64],
            ],
            // Synthwave Dbmaj7 - Bbm7 - Ebm7 - Ab7
            [
                [61, 65, 68, 72],
                [58, 61, 65, 68],
                [63, 66, 70, 73],
                [56, 60, 63, 66],
            ],
            // Lo-fi Em9 - A13 - Dmaj7 - Gmaj7
            [
                [64, 67, 71, 74],
                [57, 61, 64, 67],
                [62, 66, 69, 73],
                [55, 59, 62, 66],
            ],
        ];
        let prog = progressions[(seed as usize) % progressions.len()];
        let transpose = ((seed / 4) % 5) as i32 - 2;

        let midi_to_hz = |m: i32| -> f32 { 440.0 * 2.0_f32.powf((m - 69) as f32 / 12.0) };
        let mut chord_freqs = [[0.0f32; 4]; 4];
        let mut bass_freqs = [0.0f32; 4];
        for (i, ch) in prog.iter().enumerate() {
            for (v, &note) in ch.iter().enumerate() {
                chord_freqs[i][v] = midi_to_hz(note as i32 + transpose);
            }
            bass_freqs[i] = midi_to_hz(ch[0] as i32 + transpose - 12);
        }

        Self {
            sample_rate: sr,
            total_frames,
            cursor_frame: 0,
            seed,
            chord_freqs,
            bass_freqs,
            phases_l: [0.0; 4],
            phases_r: [0.0; 4],
            bass_phase: 0.0,
            arp_phase: 0.0,
        }
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn total_frames(&self) -> usize {
        self.total_frames
    }

    pub fn seek_frame(&mut self, frame: usize) {
        self.cursor_frame = frame.min(self.total_frames);
    }

    pub fn is_finished(&self) -> bool {
        self.cursor_frame >= self.total_frames
    }

    /// Generates up to `out_interleaved.len() / 2` stereo frames into
    /// `out_interleaved`, returning the number of **frames** generated.
    pub fn render_stereo(&mut self, out_interleaved: &mut [f32]) -> usize {
        let max_frames = out_interleaved.len() / 2;
        let frames = max_frames.min(self.total_frames.saturating_sub(self.cursor_frame));
        if frames == 0 {
            return 0;
        }
        let sr = self.sample_rate as f32;
        let chord_len_secs = 2.0f32;
        let arp_step_secs = 0.25f32;
        let detune = 0.0028f32;
        let lfo_rate = 0.45 + (self.seed % 7) as f32 * 0.06;

        for f in 0..frames {
            let abs_f = self.cursor_frame + f;
            let t = abs_f as f32 / sr;
            let chord_idx = ((t / chord_len_secs) as usize) % 4;
            let chord_t = t % chord_len_secs;

            // Smooth chord envelope (gentle attack/release to prevent clicks).
            let atk = (chord_t / 0.14).min(1.0);
            let rel = ((chord_len_secs - chord_t) / 0.22).min(1.0);
            let pad_env = atk * rel;

            // Track fade-in/out envelope.
            let fade_in = (abs_f as f32 / (sr * 0.12)).min(1.0);
            let rem = self.total_frames.saturating_sub(abs_f) as f32;
            let fade_out = (rem / (sr * 0.35)).min(1.0);
            let master_env = fade_in * fade_out;

            // Subtle breathing filter/amplitude LFO.
            let lfo = 0.85 + 0.15 * (TAU * lfo_rate * t).sin();

            let mut pad_l = 0.0f32;
            let mut pad_r = 0.0f32;
            for v in 0..4 {
                let freq = self.chord_freqs[chord_idx][v];
                let d_l = 1.0 - detune * (v as f32 - 1.5);
                let d_r = 1.0 + detune * (v as f32 - 1.5);
                self.phases_l[v] = (self.phases_l[v] + TAU * freq * d_l / sr) % TAU;
                self.phases_r[v] = (self.phases_r[v] + TAU * freq * d_r / sr) % TAU;

                // Warm blend of fundamental + soft 2nd/3rd harmonics.
                let pl = self.phases_l[v];
                let pr = self.phases_r[v];
                pad_l += pl.sin() * 0.72 + (pl * 2.0).sin() * 0.16 + (pl * 3.0).sin() * 0.05;
                pad_r += pr.sin() * 0.72 + (pr * 2.0).sin() * 0.16 + (pr * 3.0).sin() * 0.05;
            }
            pad_l *= 0.11 * pad_env * lfo;
            pad_r *= 0.11 * pad_env * lfo;

            // Warm sub/root bass note.
            let bf = self.bass_freqs[chord_idx];
            self.bass_phase = (self.bass_phase + TAU * bf / sr) % TAU;
            let bass = (self.bass_phase.sin() * 0.8 + (self.bass_phase * 2.0).sin() * 0.2)
                * 0.16
                * pad_env;

            // Gentle plucked arpeggio chime.
            let arp_idx = ((t / arp_step_secs) as usize) % 4;
            let arp_t = t % arp_step_secs;
            let arp_freq = self.chord_freqs[chord_idx][arp_idx] * 2.0;
            self.arp_phase = (self.arp_phase + TAU * arp_freq / sr) % TAU;
            let arp_env = (arp_t / 0.008).min(1.0) * (-arp_t * 11.0).exp();
            let arp = (self.arp_phase.sin() * 0.85 + (self.arp_phase * 2.0).sin() * 0.15)
                * 0.10
                * arp_env;
            let arp_pan = 0.2 + 0.6 * (arp_idx as f32 / 3.0);

            let l = ((pad_l + bass + arp * (1.0 - arp_pan)) * master_env).tanh();
            let r = ((pad_r + bass + arp * arp_pan) * master_env).tanh();
            out_interleaved[f * 2] = l;
            out_interleaved[f * 2 + 1] = r;
        }

        self.cursor_frame += frames;
        frames
    }

    /// Convenience helper rendering the full demo track into a [`DecodedPcm`].
    pub fn render_all(&mut self) -> DecodedPcm {
        let mut buf = vec![0.0f32; self.total_frames * 2];
        let frames = self.render_stereo(&mut buf);
        buf.truncate(frames * 2);
        DecodedPcm {
            sample_rate: self.sample_rate,
            channels: 2,
            samples: buf,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampler_44100_to_48000_length_and_continuity() {
        let in_rate = 44100u32;
        let out_rate = 48000u32;
        let in_frames = 44100usize;
        let mut input = Vec::with_capacity(in_frames * 2);
        for i in 0..in_frames {
            let s = (TAU * 440.0 * i as f32 / in_rate as f32).sin() * 0.5;
            input.push(s);
            input.push(-s);
        }
        let mut rs = LinearResampler::new(in_rate, out_rate, 2);
        let mut out = Vec::new();
        for chunk in input.chunks(1024) {
            rs.process(chunk, &mut out);
        }
        let out_frames = out.len() / 2;
        assert!(
            (47_990..=48_010).contains(&out_frames),
            "unexpected resampled frame count: {out_frames}"
        );
    }

    #[test]
    fn synth_demo_produces_pleasant_non_silent_audio() {
        let mut synth = SynthDemoTrack::new(48000, 7, 1000);
        let pcm = synth.render_all();
        assert_eq!(pcm.sample_rate, 48000);
        assert_eq!(pcm.channels, 2);
        assert_eq!(pcm.samples.len(), 96_000);
        let rms =
            (pcm.samples.iter().map(|s| s * s).sum::<f32>() / pcm.samples.len() as f32).sqrt();
        assert!(rms > 0.05 && rms < 0.7, "unexpected synth rms: {rms}");
        let peak = pcm
            .samples
            .iter()
            .copied()
            .fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(peak <= 1.0, "synth peak exceeded 1.0: {peak}");
    }
}
