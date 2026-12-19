//! RFC 3533 Ogg container demuxer with unreflected CRC-32 verification via
//! `spotifast_crypto::crc32::crc32_ogg` and multi-page packet reassembly.

use std::collections::VecDeque;
use std::io::Read;

use spotifast_crypto::crc32::crc32_ogg;

use crate::AudioError;

/// Ogg page header flag: packet continues from the previous page.
pub const OGG_FLAG_CONTINUED: u8 = 0x01;
/// Ogg page header flag: beginning of logical bitstream (BOS).
pub const OGG_FLAG_BOS: u8 = 0x02;
/// Ogg page header flag: end of logical bitstream (EOS).
pub const OGG_FLAG_EOS: u8 = 0x04;

/// A single CRC-verified Ogg page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OggPage {
    pub granule_pos: i64,
    pub serial: u32,
    pub sequence: u32,
    pub flags: u8,
    pub segments: Vec<Vec<u8>>,
}

/// A complete logical Ogg packet (potentially spanning multiple Ogg pages).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OggPacket {
    pub data: Vec<u8>,
    pub granule_pos: i64,
    pub serial: u32,
    pub bos: bool,
    pub eos: bool,
}

/// Streaming Ogg demuxer reading pages from `R` and assembling packets.
pub struct OggDemuxer<R: Read> {
    reader: R,
    pending_packets: VecDeque<OggPacket>,
    partial_data: Vec<u8>,
    partial_serial: Option<u32>,
    partial_bos: bool,
    raw_page_buf: Vec<u8>,
    eof: bool,
}

impl<R: Read> OggDemuxer<R> {
    /// Creates a new Ogg demuxer wrapping `reader`.
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            pending_packets: VecDeque::new(),
            partial_data: Vec::new(),
            partial_serial: None,
            partial_bos: false,
            raw_page_buf: Vec::with_capacity(4096),
            eof: false,
        }
    }

    /// Reads and CRC-verifies the next Ogg page. Returns `Ok(None)` at clean EOF.
    pub fn next_page(&mut self) -> Result<Option<OggPage>, AudioError> {
        if self.eof {
            return Ok(None);
        }

        let mut header = [0u8; 27];
        match read_exact_or_eof(&mut self.reader, &mut header)? {
            ReadOutcome::Eof => {
                self.eof = true;
                return Ok(None);
            }
            ReadOutcome::Truncated(n) => {
                return Err(AudioError::InvalidOgg(format!(
                    "truncated Ogg page header ({n}/27 bytes)"
                )));
            }
            ReadOutcome::Complete => {}
        }

        if &header[0..4] != b"OggS" {
            return Err(AudioError::InvalidOgg(format!(
                "bad Ogg capture pattern: {:02x?}",
                &header[0..4]
            )));
        }

        let version = header[4];
        if version != 0 {
            return Err(AudioError::InvalidOgg(format!(
                "unsupported Ogg stream structure version {version}"
            )));
        }

        let flags = header[5];
        let granule_pos = i64::from_le_bytes(header[6..14].try_into().unwrap());
        let serial = u32::from_le_bytes(header[14..18].try_into().unwrap());
        let sequence = u32::from_le_bytes(header[18..22].try_into().unwrap());
        let expected_crc = u32::from_le_bytes(header[22..26].try_into().unwrap());
        let page_segments = header[26] as usize;

        let mut lacing = vec![0u8; page_segments];
        if page_segments > 0 {
            self.reader
                .read_exact(&mut lacing)
                .map_err(|e| AudioError::InvalidOgg(format!("truncated Ogg lacing table: {e}")))?;
        }

        let body_len: usize = lacing.iter().map(|&l| l as usize).sum();
        let total_len = 27 + page_segments + body_len;

        self.raw_page_buf.clear();
        self.raw_page_buf.reserve(total_len);
        self.raw_page_buf.extend_from_slice(&header);
        // Zero out CRC field for checksum verification per RFC 3533 §6.
        self.raw_page_buf[22..26].fill(0);
        self.raw_page_buf.extend_from_slice(&lacing);
        let body_start = self.raw_page_buf.len();
        self.raw_page_buf.resize(body_start + body_len, 0);
        if body_len > 0 {
            self.reader
                .read_exact(&mut self.raw_page_buf[body_start..])
                .map_err(|e| AudioError::InvalidOgg(format!("truncated Ogg page body: {e}")))?;
        }

        let actual_crc = crc32_ogg(&self.raw_page_buf);
        if actual_crc != expected_crc {
            return Err(AudioError::InvalidOgg(format!(
                "CRC-32 mismatch on page {sequence} (expected {expected_crc:#010x}, got {actual_crc:#010x})"
            )));
        }

        let mut segments = Vec::with_capacity(page_segments);
        let mut offset = body_start;
        for &seg_len in &lacing {
            let len = seg_len as usize;
            segments.push(self.raw_page_buf[offset..offset + len].to_vec());
            offset += len;
        }

        Ok(Some(OggPage {
            granule_pos,
            serial,
            sequence,
            flags,
            segments,
        }))
    }

    /// Reads the next complete logical Ogg packet, transparently spanning
    /// multiple pages as required by RFC 3533.
    pub fn next_packet(&mut self) -> Result<Option<OggPacket>, AudioError> {
        loop {
            if let Some(pkt) = self.pending_packets.pop_front() {
                return Ok(Some(pkt));
            }

            let Some(page) = self.next_page()? else {
                return Ok(None);
            };

            let continued = (page.flags & OGG_FLAG_CONTINUED) != 0;
            let bos = (page.flags & OGG_FLAG_BOS) != 0;
            let eos = (page.flags & OGG_FLAG_EOS) != 0;

            if continued {
                if let Some(prev_serial) = self.partial_serial {
                    if prev_serial != page.serial {
                        // Stream switched unexpectedly; drop stale partial packet.
                        self.partial_data.clear();
                        self.partial_serial = Some(page.serial);
                        self.partial_bos = bos;
                    }
                } else {
                    self.partial_serial = Some(page.serial);
                    self.partial_bos = bos;
                }
            } else if !self.partial_data.is_empty() {
                // Previous page ended mid-packet, but this page is not marked
                // continued; discard the incomplete fragment.
                self.partial_data.clear();
                self.partial_serial = None;
                self.partial_bos = false;
            }

            let mut completed_on_page = 0usize;
            for seg in &page.segments {
                if self.partial_serial.is_none() {
                    self.partial_serial = Some(page.serial);
                    self.partial_bos = bos;
                }
                self.partial_data.extend_from_slice(seg);
                if seg.len() < 255 {
                    let data = std::mem::take(&mut self.partial_data);
                    let pkt_bos = self.partial_bos;
                    self.partial_serial = None;
                    self.partial_bos = false;
                    self.pending_packets.push_back(OggPacket {
                        data,
                        granule_pos: -1,
                        serial: page.serial,
                        bos: pkt_bos,
                        eos: false,
                    });
                    completed_on_page += 1;
                }
            }

            if completed_on_page > 0 {
                if let Some(last) = self.pending_packets.back_mut() {
                    last.granule_pos = page.granule_pos;
                    last.eos = eos;
                }
            }
        }
    }
}

enum ReadOutcome {
    Complete,
    Eof,
    Truncated(usize),
}

fn read_exact_or_eof<R: Read>(reader: &mut R, buf: &mut [u8]) -> Result<ReadOutcome, AudioError> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => {
                return if filled == 0 {
                    Ok(ReadOutcome::Eof)
                } else {
                    Ok(ReadOutcome::Truncated(filled))
                };
            }
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(AudioError::Io(e.to_string())),
        }
    }
    Ok(ReadOutcome::Complete)
}

/// Builds a valid CRC-signed Ogg page (useful for tests and synthetic streams).
#[cfg(test)]
pub(crate) fn build_ogg_page(
    serial: u32,
    sequence: u32,
    flags: u8,
    granule_pos: i64,
    packets: &[&[u8]],
    force_continued: bool,
) -> Vec<u8> {
    let mut lacing = Vec::new();
    let mut body = Vec::new();
    for (idx, pkt) in packets.iter().enumerate() {
        let mut remaining = pkt.len();
        while remaining >= 255 {
            lacing.push(255u8);
            remaining -= 255;
        }
        // Only terminate if not forced to continue at the very end.
        let is_last = idx + 1 == packets.len();
        if !(is_last && force_continued) {
            lacing.push(remaining as u8);
        }
        body.extend_from_slice(pkt);
    }
    let mut out = Vec::with_capacity(27 + lacing.len() + body.len());
    out.extend_from_slice(b"OggS");
    out.push(0); // version
    out.push(flags);
    out.extend_from_slice(&granule_pos.to_le_bytes());
    out.extend_from_slice(&serial.to_le_bytes());
    out.extend_from_slice(&sequence.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // CRC placeholder
    out.push(lacing.len() as u8);
    out.extend_from_slice(&lacing);
    out.extend_from_slice(&body);
    let crc = crc32_ogg(&out);
    out[22..26].copy_from_slice(&crc.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn demux_multi_page_spanning_packet_and_crc_check() {
        let big_payload: Vec<u8> = (0..600).map(|i| (i % 251) as u8).collect();
        let part1 = &big_payload[..255];
        let part2 = &big_payload[255..];
        let mut stream = Vec::new();
        stream.extend_from_slice(&build_ogg_page(42, 0, OGG_FLAG_BOS, 0, &[b"hello"], false));
        stream.extend_from_slice(&build_ogg_page(42, 1, 0, -1, &[part1], true));
        stream.extend_from_slice(&build_ogg_page(
            42,
            2,
            OGG_FLAG_CONTINUED | OGG_FLAG_EOS,
            12345,
            &[part2],
            false,
        ));

        let mut demux = OggDemuxer::new(Cursor::new(&stream));
        let p0 = demux.next_packet().unwrap().unwrap();
        assert_eq!(p0.data, b"hello");
        assert!(p0.bos);
        assert!(!p0.eos);
        assert_eq!(p0.granule_pos, 0);

        let p1 = demux.next_packet().unwrap().unwrap();
        assert_eq!(p1.data, big_payload);
        assert!(!p1.bos);
        assert!(p1.eos);
        assert_eq!(p1.granule_pos, 12345);
        assert_eq!(p1.serial, 42);

        assert!(demux.next_packet().unwrap().is_none());

        // Corrupt a single byte and confirm CRC-32 rejects it.
        let mut corrupted = stream;
        let last = corrupted.len() - 1;
        corrupted[last] ^= 0x01;
        let mut bad = OggDemuxer::new(Cursor::new(&corrupted));
        assert!(bad.next_packet().unwrap().is_some());
        assert!(matches!(bad.next_packet(), Err(AudioError::InvalidOgg(_))));
    }
}
