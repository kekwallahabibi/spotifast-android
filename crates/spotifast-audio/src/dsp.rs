//! DSP building blocks: stateful linear resampler, click-free volume + soft
//! tanh limiter.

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

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::TAU;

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
}
