//! RIFF/WAVE decoder (PCM 16-bit LE & IEEE float32 LE) and PCM16 encoder.

use crate::vorbis::DecodedPcm;
use crate::AudioError;

const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

/// Decodes a WAV buffer (PCM 16-bit LE or IEEE float32 LE) into [`DecodedPcm`].
pub fn decode_wav(data: &[u8]) -> Result<DecodedPcm, AudioError> {
    if data.len() < 12 || &data[0..4] != b"RIFF" || &data[8..12] != b"WAVE" {
        return Err(AudioError::InvalidWav("missing RIFF/WAVE header".into()));
    }

    let mut pos = 12usize;
    let mut format_tag: Option<u16> = None;
    let mut channels: u16 = 0;
    let mut sample_rate: u32 = 0;
    let mut bits_per_sample: u16 = 0;
    let mut pcm_data: Option<&[u8]> = None;

    while pos + 8 <= data.len() {
        let id = &data[pos..pos + 4];
        let size = u32::from_le_bytes(data[pos + 4..pos + 8].try_into().unwrap()) as usize;
        pos += 8;
        let end = pos
            .checked_add(size)
            .ok_or_else(|| AudioError::InvalidWav("chunk size overflow".into()))?;
        if end > data.len() {
            return Err(AudioError::InvalidWav("truncated WAV chunk".into()));
        }
        let chunk = &data[pos..end];

        match id {
            b"fmt " => {
                if chunk.len() < 16 {
                    return Err(AudioError::InvalidWav("fmt chunk too short".into()));
                }
                let mut tag = u16::from_le_bytes(chunk[0..2].try_into().unwrap());
                channels = u16::from_le_bytes(chunk[2..4].try_into().unwrap());
                sample_rate = u32::from_le_bytes(chunk[4..8].try_into().unwrap());
                bits_per_sample = u16::from_le_bytes(chunk[14..16].try_into().unwrap());
                if tag == WAVE_FORMAT_EXTENSIBLE {
                    if chunk.len() < 40 {
                        return Err(AudioError::InvalidWav(
                            "extensible fmt chunk too short".into(),
                        ));
                    }
                    tag = u16::from_le_bytes(chunk[24..26].try_into().unwrap());
                }
                format_tag = Some(tag);
            }
            b"data" => {
                pcm_data = Some(chunk);
            }
            _ => {}
        }

        // Chunks are padded to an even byte boundary.
        pos = end.saturating_add(size & 1);
    }

    let fmt = format_tag.ok_or_else(|| AudioError::InvalidWav("missing fmt chunk".into()))?;
    let raw = pcm_data.ok_or_else(|| AudioError::InvalidWav("missing data chunk".into()))?;
    if channels == 0 || sample_rate == 0 {
        return Err(AudioError::InvalidWav(
            "invalid channel count or sample rate".into(),
        ));
    }

    let samples = match (fmt, bits_per_sample) {
        (WAVE_FORMAT_PCM, 16) => {
            if raw.len() % 2 != 0 {
                return Err(AudioError::InvalidWav("odd byte count for PCM16".into()));
            }
            let mut out = Vec::with_capacity(raw.len() / 2);
            for &frame in raw.as_chunks::<2>().0 {
                let s = i16::from_le_bytes(frame);
                out.push(s as f32 / 32768.0);
            }
            out
        }
        (WAVE_FORMAT_IEEE_FLOAT, 32) => {
            if raw.len() % 4 != 0 {
                return Err(AudioError::InvalidWav(
                    "invalid byte count for IEEE float32".into(),
                ));
            }
            let mut out = Vec::with_capacity(raw.len() / 4);
            for &frame in raw.as_chunks::<4>().0 {
                out.push(f32::from_le_bytes(frame));
            }
            out
        }
        _ => {
            return Err(AudioError::InvalidWav(format!(
                "unsupported WAV format tag {fmt} with {bits_per_sample} bits/sample"
            )));
        }
    };

    Ok(DecodedPcm {
        sample_rate,
        channels,
        samples,
    })
}

/// Encodes [`DecodedPcm`] as a standard 16-bit signed little-endian PCM WAV file.
pub fn encode_wav(pcm: &DecodedPcm) -> Vec<u8> {
    let channels = pcm.channels.max(1);
    let byte_rate = pcm.sample_rate * u32::from(channels) * 2;
    let block_align = channels * 2;
    let data_bytes = (pcm.samples.len() * 2) as u32;
    let riff_size = 36u32.saturating_add(data_bytes);

    let mut out = Vec::with_capacity(44 + pcm.samples.len() * 2);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&WAVE_FORMAT_PCM.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&pcm.sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in &pcm.samples {
        let clamped = s.clamp(-1.0, 1.0);
        let q = (clamped * 32767.0).round() as i16;
        out.extend_from_slice(&q.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_pcm16_wav() {
        let src = DecodedPcm {
            sample_rate: 44100,
            channels: 2,
            samples: vec![0.0, 0.5, -0.5, 1.0, -1.0, 0.25],
        };
        let bytes = encode_wav(&src);
        let decoded = decode_wav(&bytes).unwrap();
        assert_eq!(decoded.sample_rate, 44100);
        assert_eq!(decoded.channels, 2);
        assert_eq!(decoded.samples.len(), src.samples.len());
        for (a, b) in src.samples.iter().zip(&decoded.samples) {
            assert!((a - b).abs() < 1e-3, "{a} vs {b}");
        }
    }

    #[test]
    fn decode_float32_wav() {
        let samples = [0.0f32, 0.25, -0.75, 0.99];
        let data_len = (samples.len() * 4) as u32;
        let mut buf = Vec::new();
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(36 + data_len).to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&WAVE_FORMAT_IEEE_FLOAT.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&48000u32.to_le_bytes());
        buf.extend_from_slice(&(48000u32 * 4).to_le_bytes());
        buf.extend_from_slice(&4u16.to_le_bytes());
        buf.extend_from_slice(&32u16.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_len.to_le_bytes());
        for s in samples {
            buf.extend_from_slice(&s.to_le_bytes());
        }
        let decoded = decode_wav(&buf).unwrap();
        assert_eq!(decoded.sample_rate, 48000);
        assert_eq!(decoded.channels, 1);
        assert_eq!(decoded.samples, samples);
    }
}
