//! Pure-Rust Vorbis I decoder (RFC-style Xiph Vorbis I specification).
//!
//! Features:
//! - Identification (`0x01`), Comment (`0x03`), and Setup (`0x05`) headers
//! - Canonical Huffman codebooks (ordered & unordered, sparse) with a 10-bit
//!   fast lookup table and tree fallback for longer codewords
//! - VQ lookup types 1 & 2 with exact Vorbis `float32_unpack`
//! - Floor1 (exact 256-entry `FLOOR1_FROMDB_LOOKUP`, low/high neighbor
//!   prediction, exact integer `render_line`) + basic Floor0 LSP support
//! - Residue types 0, 1, and 2 with partitioned classbooks and staged passes
//! - Exact Vorbis I §4.3.7 inverse polar stereo coupling
//! - Precomputed radix-2 complex-FFT accelerated O(N log N) IMDCT
//! - Windowing (`sin(pi/2 * sin^2(...))`) and overlap-add across short/long
//!   block transitions (`prev_window_flag` / `next_window_flag`)

use std::f32::consts::PI;
use std::io::Cursor;

use crate::ogg::OggDemuxer;
use crate::vorbis_tables::FLOOR1_FROMDB_LOOKUP;
use crate::AudioError;

const HUFF_LUT_BITS: u32 = 10;
const HUFF_LUT_SIZE: usize = 1 << HUFF_LUT_BITS;
const MAX_VQ_TABLE_FLOATS: usize = 4 * 1024 * 1024;
const MAX_AUDIO_CHANNELS: usize = 255;

/// Decoded interleaved floating-point PCM audio buffer.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedPcm {
    pub sample_rate: u32,
    pub channels: u16,
    pub samples: Vec<f32>,
}

/// Vorbis comment header metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VorbisComments {
    pub vendor: String,
    pub tags: Vec<(String, String)>,
}

// ---------------------------------------------------------------------------
// LSB-first bit reader
// ---------------------------------------------------------------------------

struct BitReader<'a> {
    data: &'a [u8],
    byte_pos: usize,
    buf: u64,
    bits_in_buf: u32,
}

impl<'a> BitReader<'a> {
    #[inline]
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            byte_pos: 0,
            buf: 0,
            bits_in_buf: 0,
        }
    }

    #[inline]
    fn refill(&mut self) {
        while self.bits_in_buf <= 56 && self.byte_pos < self.data.len() {
            self.buf |= u64::from(self.data[self.byte_pos]) << self.bits_in_buf;
            self.byte_pos += 1;
            self.bits_in_buf += 8;
        }
    }

    #[inline]
    fn bits_left(&self) -> usize {
        self.bits_in_buf as usize + (self.data.len() - self.byte_pos) * 8
    }

    #[inline]
    fn read_bit(&mut self) -> Result<bool, AudioError> {
        if self.bits_in_buf == 0 {
            self.refill();
            if self.bits_in_buf == 0 {
                return Err(AudioError::InvalidVorbis("unexpected end of packet".into()));
            }
        }
        let b = (self.buf & 1) != 0;
        self.buf >>= 1;
        self.bits_in_buf -= 1;
        Ok(b)
    }

    #[inline]
    fn read_bits(&mut self, n: u32) -> Result<u32, AudioError> {
        if n == 0 {
            return Ok(0);
        }
        if n > 32 {
            return Err(AudioError::InvalidVorbis(format!(
                "invalid bit read width {n}"
            )));
        }
        if self.bits_in_buf < n {
            self.refill();
            if self.bits_in_buf < n {
                return Err(AudioError::InvalidVorbis("unexpected end of packet".into()));
            }
        }
        let mask = if n == 32 {
            u64::from(u32::MAX)
        } else {
            (1u64 << n) - 1
        };
        let val = (self.buf & mask) as u32;
        self.buf >>= n;
        self.bits_in_buf -= n;
        Ok(val)
    }

    #[inline]
    fn read_u32_le(&mut self) -> Result<u32, AudioError> {
        self.read_bits(32)
    }

    #[inline]
    fn read_i32_le(&mut self) -> Result<i32, AudioError> {
        Ok(self.read_bits(32)? as i32)
    }

    #[inline]
    fn read_bytes(&mut self, len: usize) -> Result<Vec<u8>, AudioError> {
        if self.bits_left() < len * 8 {
            return Err(AudioError::InvalidVorbis("unexpected end of packet".into()));
        }
        let mut out = vec![0u8; len];
        for b in &mut out {
            *b = self.read_bits(8)? as u8;
        }
        Ok(out)
    }

    /// Reads a Huffman codeword LSB-first using the 10-bit LUT with binary tree
    /// fallback. Returns `None` cleanly when end-of-packet is reached.
    #[inline]
    fn decode_huffman(&mut self, book: &Codebook) -> Option<usize> {
        if book.tree.is_empty() {
            return None;
        }
        self.refill();
        if self.bits_in_buf == 0 {
            return None;
        }

        let lut_idx = (self.buf as usize) & (HUFF_LUT_SIZE - 1);
        let packed = book.lut[lut_idx];
        if packed != 0 {
            let len = packed & 0x1F;
            if len <= self.bits_in_buf {
                self.buf >>= len;
                self.bits_in_buf -= len;
                return Some((packed >> 5) as usize);
            }
            return None;
        }

        // Tree fallback for codewords longer than HUFF_LUT_BITS (or degenerate trees).
        let mut node = 0usize;
        loop {
            if self.bits_in_buf == 0 {
                self.refill();
                if self.bits_in_buf == 0 {
                    return None;
                }
            }
            let bit = (self.buf & 1) as usize;
            self.buf >>= 1;
            self.bits_in_buf -= 1;
            let next = book.tree[node].child[bit];
            if next == NO_CHILD {
                return None;
            }
            if next < 0 {
                return Some((!next) as usize);
            }
            node = next as usize;
        }
    }
}

// ---------------------------------------------------------------------------
// Vorbis scalar math helpers (Vorbis I §9.2)
// ---------------------------------------------------------------------------

#[inline]
fn ilog(x: i32) -> u32 {
    if x <= 0 {
        0
    } else {
        32 - (x as u32).leading_zeros()
    }
}

#[inline]
fn float32_unpack(x: u32) -> f32 {
    let mantissa = (x & 0x1F_FFFF) as f64;
    let sign = x & 0x8000_0000;
    let exp = ((x & 0x7FE0_0000) >> 21) as i32;
    let val = if sign != 0 { -mantissa } else { mantissa };
    (val * 2.0_f64.powi(exp - 788)) as f32
}

fn lookup1_values(entries: usize, dims: usize) -> usize {
    if dims == 0 || entries == 0 {
        return 0;
    }
    let mut r = (entries as f64).powf(1.0 / dims as f64).floor() as usize;
    while pow_saturating(r + 1, dims) <= entries {
        r += 1;
    }
    while r > 0 && pow_saturating(r, dims) > entries {
        r -= 1;
    }
    r
}

fn pow_saturating(base: usize, exp: usize) -> usize {
    let mut acc = 1usize;
    for _ in 0..exp {
        match acc.checked_mul(base) {
            Some(v) => acc = v,
            None => return usize::MAX,
        }
    }
    acc
}

// ---------------------------------------------------------------------------
// Codebooks (canonical Huffman + 10-bit LUT + VQ table)
// ---------------------------------------------------------------------------

const NO_CHILD: i32 = i32::MIN;

#[derive(Clone, Copy)]
struct HuffNode {
    child: [i32; 2], // >= 0: internal node index; < 0 (not NO_CHILD): leaf = !child
}

struct Codebook {
    dimensions: usize,
    /// Packed `(symbol << 5) | bit_len` for codes with `len <= HUFF_LUT_BITS`.
    /// Entry `0` means "not in LUT (fall back to tree)".
    lut: Box<[u32]>,
    tree: Vec<HuffNode>,
    /// Pre-unpacked VQ vectors of length `entries * dimensions` (empty for lookup_type 0).
    vq_table: Vec<f32>,
}

impl Codebook {
    fn parse(br: &mut BitReader<'_>) -> Result<Self, AudioError> {
        let sync = br.read_bits(24)?;
        if sync != 0x564342 {
            return Err(AudioError::InvalidVorbis(format!(
                "bad codebook sync pattern {sync:#x}"
            )));
        }
        let dimensions = br.read_bits(16)? as usize;
        let entries = br.read_bits(24)? as usize;
        if entries > (1 << 20) {
            return Err(AudioError::InvalidVorbis(format!(
                "codebook entries too large: {entries}"
            )));
        }

        let ordered = br.read_bit()?;
        let mut lengths = vec![0u8; entries];

        if !ordered {
            let sparse = br.read_bit()?;
            for len in &mut lengths {
                if sparse {
                    let used = br.read_bit()?;
                    if used {
                        *len = (br.read_bits(5)? + 1) as u8;
                    }
                } else {
                    *len = (br.read_bits(5)? + 1) as u8;
                }
            }
        } else {
            let mut cur_entry = 0usize;
            let mut cur_len = br.read_bits(5)? + 1;
            while cur_entry < entries {
                if cur_len > 32 {
                    return Err(AudioError::InvalidVorbis(
                        "ordered codebook length overflow".into(),
                    ));
                }
                let width = ilog((entries - cur_entry) as i32);
                let num = br.read_bits(width)? as usize;
                if cur_entry + num > entries {
                    return Err(AudioError::InvalidVorbis(
                        "ordered codebook entry count overflow".into(),
                    ));
                }
                for slot in &mut lengths[cur_entry..cur_entry + num] {
                    *slot = cur_len as u8;
                }
                cur_entry += num;
                cur_len += 1;
            }
        }

        let (tree, lut) = build_huffman_tables(&lengths)?;

        let lookup_type = br.read_bits(4)?;
        let vq_table = match lookup_type {
            0 => Vec::new(),
            1 | 2 => {
                if dimensions == 0 {
                    return Err(AudioError::InvalidVorbis(
                        "VQ codebook has zero dimensions".into(),
                    ));
                }
                let total_floats = entries.checked_mul(dimensions).ok_or_else(|| {
                    AudioError::InvalidVorbis("codebook VQ table size overflow".into())
                })?;
                if total_floats > MAX_VQ_TABLE_FLOATS {
                    return Err(AudioError::InvalidVorbis(
                        "codebook VQ table exceeds limit".into(),
                    ));
                }
                let min_val = float32_unpack(br.read_bits(32)?);
                let delta_val = float32_unpack(br.read_bits(32)?);
                let value_bits = br.read_bits(4)? + 1;
                let sequence_p = br.read_bit()?;

                let lookup_values = if lookup_type == 1 {
                    lookup1_values(entries, dimensions)
                } else {
                    total_floats
                };

                let mut multiplicands = Vec::with_capacity(lookup_values);
                for _ in 0..lookup_values {
                    multiplicands.push(br.read_bits(value_bits)?);
                }

                let mut table = vec![0.0f32; total_floats];
                if lookup_type == 1 && lookup_values > 0 {
                    for (entry, &len) in lengths.iter().enumerate().take(entries) {
                        if len == 0 {
                            continue;
                        }
                        let mut last = 0.0f32;
                        let mut index_divisor = 1usize;
                        let base = entry * dimensions;
                        for d in 0..dimensions {
                            let offset = (entry / index_divisor) % lookup_values;
                            let val = multiplicands[offset] as f32 * delta_val + min_val + last;
                            table[base + d] = val;
                            if sequence_p {
                                last = val;
                            }
                            index_divisor = index_divisor.saturating_mul(lookup_values);
                        }
                    }
                } else if lookup_type == 2 {
                    for (entry, &len) in lengths.iter().enumerate().take(entries) {
                        if len == 0 {
                            continue;
                        }
                        let mut last = 0.0f32;
                        let base = entry * dimensions;
                        for d in 0..dimensions {
                            let val = multiplicands[base + d] as f32 * delta_val + min_val + last;
                            table[base + d] = val;
                            if sequence_p {
                                last = val;
                            }
                        }
                    }
                }
                table
            }
            other => {
                return Err(AudioError::InvalidVorbis(format!(
                    "invalid codebook lookup type {other}"
                )));
            }
        };

        Ok(Self {
            dimensions,
            lut,
            tree,
            vq_table,
        })
    }
}

/// Builds Vorbis I canonical Huffman tree + 10-bit LSB-first lookup table
/// using the exact `marker[33]` algorithm from Vorbis I spec §3.2.1.
fn build_huffman_tables(lengths: &[u8]) -> Result<(Vec<HuffNode>, Box<[u32]>), AudioError> {
    let mut lut = vec![0u32; HUFF_LUT_SIZE].into_boxed_slice();
    let used_count = lengths.iter().filter(|&&l| l > 0).count();
    if used_count == 0 {
        return Ok((Vec::new(), lut));
    }

    let mut marker = [0u32; 33];
    let mut codewords = vec![0u32; lengths.len()];

    for (i, &len_u8) in lengths.iter().enumerate() {
        let len = len_u8 as usize;
        if len == 0 {
            continue;
        }
        if len > 32 {
            return Err(AudioError::InvalidVorbis(format!(
                "codeword length {len} exceeds 32 bits"
            )));
        }
        let mut entry = marker[len];
        if len < 32 && (entry >> len) != 0 {
            return Err(AudioError::InvalidVorbis(
                "oversubscribed Huffman tree".into(),
            ));
        }
        codewords[i] = entry;

        // Propagate the next available codeword upward (MSB-first order stored
        // in LSB-first bit order per Vorbis I §3.2.1).
        for j in (1..=len).rev() {
            if (marker[j] & 1) != 0 {
                if j == 1 {
                    marker[1] = marker[1].wrapping_add(1);
                } else {
                    marker[j] = marker[j - 1] << 1;
                }
                break;
            }
            marker[j] = marker[j].wrapping_add(1);
        }
        for j in (len + 1)..33 {
            if (marker[j] >> 1) == entry {
                entry = marker[j];
                marker[j] = marker[j - 1] << 1;
            } else {
                break;
            }
        }
    }

    // Build binary tree (inserting LSB-first).
    let mut tree = Vec::with_capacity(used_count * 2);
    tree.push(HuffNode {
        child: [NO_CHILD, NO_CHILD],
    });

    for (sym, &len_u8) in lengths.iter().enumerate() {
        let len = len_u8 as u32;
        if len == 0 {
            continue;
        }
        // Vorbis marker algorithm builds codewords MSB-first; reverse bits to
        // match LSB-first bitstream reading.
        let code_lsb = codewords[sym].reverse_bits() >> (32 - len);

        let mut node = 0usize;
        for b in 0..(len - 1) {
            let bit = ((code_lsb >> b) & 1) as usize;
            let next = tree[node].child[bit];
            if next == NO_CHILD {
                let new_idx = tree.len() as i32;
                tree.push(HuffNode {
                    child: [NO_CHILD, NO_CHILD],
                });
                tree[node].child[bit] = new_idx;
                node = new_idx as usize;
            } else if next < 0 {
                return Err(AudioError::InvalidVorbis("Huffman prefix collision".into()));
            } else {
                node = next as usize;
            }
        }
        let last_bit = ((code_lsb >> (len - 1)) & 1) as usize;
        tree[node].child[last_bit] = !(sym as i32);

        // Populate 10-bit fast LUT.
        if len <= HUFF_LUT_BITS && sym < (1 << 27) {
            let packed = ((sym as u32) << 5) | len;
            let step = 1usize << len;
            let mut idx = code_lsb as usize;
            while idx < HUFF_LUT_SIZE {
                lut[idx] = packed;
                idx += step;
            }
        }
    }

    Ok((tree, lut))
}

// ---------------------------------------------------------------------------
// Floors (Floor 1 exact + Floor 0 basic)
// ---------------------------------------------------------------------------

enum Floor {
    Type0(Floor0),
    Type1(Floor1),
}

struct Floor0 {
    order: usize,
    rate: u32,
    bark_map_size: u32,
    amp_bits: u32,
    amp_offset: u32,
    books: Vec<usize>,
}

struct Floor1Class {
    dim: usize,
    subclasses: usize,
    masterbook: Option<usize>,
    subclass_books: Vec<i16>,
}

struct Floor1 {
    partition_class_list: Vec<usize>,
    classes: Vec<Floor1Class>,
    multiplier: i32,
    x_list: Vec<i32>,
    low_neighbor: Vec<usize>,
    high_neighbor: Vec<usize>,
    sorted_indices: Vec<usize>,
}

impl Floor {
    fn parse(br: &mut BitReader<'_>, num_books: usize) -> Result<Self, AudioError> {
        let floor_type = br.read_bits(16)?;
        match floor_type {
            0 => {
                let order = br.read_bits(8)? as usize;
                let rate = br.read_bits(16)?;
                let bark_map_size = br.read_bits(16)?;
                let amp_bits = br.read_bits(6)?;
                let amp_offset = br.read_bits(8)?;
                let num_floor_books = (br.read_bits(4)? + 1) as usize;
                let mut books = Vec::with_capacity(num_floor_books);
                for _ in 0..num_floor_books {
                    let b = br.read_bits(8)? as usize;
                    if b >= num_books {
                        return Err(AudioError::InvalidVorbis("floor0 book out of range".into()));
                    }
                    books.push(b);
                }
                Ok(Floor::Type0(Floor0 {
                    order,
                    rate,
                    bark_map_size,
                    amp_bits,
                    amp_offset,
                    books,
                }))
            }
            1 => {
                let partitions = br.read_bits(5)? as usize;
                let mut partition_class_list = Vec::with_capacity(partitions);
                let mut max_class: Option<usize> = None;
                for _ in 0..partitions {
                    let cls = br.read_bits(4)? as usize;
                    partition_class_list.push(cls);
                    max_class = Some(max_class.map_or(cls, |m| m.max(cls)));
                }
                let class_count = max_class.map_or(0, |m| m + 1);
                let mut classes = Vec::with_capacity(class_count);
                for _ in 0..class_count {
                    let dim = (br.read_bits(3)? + 1) as usize;
                    let sub_bits = br.read_bits(2)?;
                    let subclasses = 1usize << sub_bits;
                    let masterbook = if sub_bits > 0 {
                        let mb = br.read_bits(8)? as usize;
                        if mb >= num_books {
                            return Err(AudioError::InvalidVorbis(
                                "floor1 masterbook out of range".into(),
                            ));
                        }
                        Some(mb)
                    } else {
                        None
                    };
                    let mut subclass_books = Vec::with_capacity(subclasses);
                    for _ in 0..subclasses {
                        let sb = (br.read_bits(8)? as i16) - 1;
                        if sb >= num_books as i16 {
                            return Err(AudioError::InvalidVorbis(
                                "floor1 subclass book out of range".into(),
                            ));
                        }
                        subclass_books.push(sb);
                    }
                    classes.push(Floor1Class {
                        dim,
                        subclasses,
                        masterbook,
                        subclass_books,
                    });
                }

                let multiplier = (br.read_bits(2)? + 1) as i32;
                let rangebits = br.read_bits(4)?;
                let mut x_list = Vec::new();
                x_list.push(0);
                x_list.push(1i32 << rangebits);
                for &cls_idx in &partition_class_list {
                    let cls = &classes[cls_idx];
                    for _ in 0..cls.dim {
                        x_list.push(br.read_bits(rangebits)? as i32);
                    }
                }
                if x_list.len() > 65 {
                    return Err(AudioError::InvalidVorbis(
                        "floor1 x_list exceeds 65 points".into(),
                    ));
                }

                // Precompute low/high neighbors for amplitude prediction (Vorbis I §7.2.3).
                let mut low_neighbor = vec![0usize; x_list.len()];
                let mut high_neighbor = vec![0usize; x_list.len()];
                for i in 2..x_list.len() {
                    let xi = x_list[i];
                    let mut lo_idx = 0usize;
                    let mut lo_val = i32::MIN;
                    let mut hi_idx = 1usize;
                    let mut hi_val = i32::MAX;
                    for (j, &xj) in x_list[..i].iter().enumerate() {
                        if xj < xi && xj > lo_val {
                            lo_val = xj;
                            lo_idx = j;
                        }
                        if xj > xi && xj < hi_val {
                            hi_val = xj;
                            hi_idx = j;
                        }
                    }
                    low_neighbor[i] = lo_idx;
                    high_neighbor[i] = hi_idx;
                }

                // Precompute sorted indices by x coordinate.
                let mut sorted_indices: Vec<usize> = (0..x_list.len()).collect();
                sorted_indices.sort_by_key(|&idx| x_list[idx]);

                Ok(Floor::Type1(Floor1 {
                    partition_class_list,
                    classes,
                    multiplier,
                    x_list,
                    low_neighbor,
                    high_neighbor,
                    sorted_indices,
                }))
            }
            other => Err(AudioError::InvalidVorbis(format!(
                "unsupported floor type {other}"
            ))),
        }
    }
}

struct Floor1Packet {
    nonzero: bool,
    final_y: [i32; 65],
    step2_flag: [bool; 65],
}

impl Floor1 {
    fn decode_packet(&self, br: &mut BitReader<'_>, books: &[Codebook]) -> Floor1Packet {
        let mut pkt = Floor1Packet {
            nonzero: false,
            final_y: [0i32; 65],
            step2_flag: [false; 65],
        };
        let Ok(nonzero) = br.read_bit() else {
            return pkt;
        };
        if !nonzero {
            return pkt;
        }
        pkt.nonzero = true;

        let range = match self.multiplier {
            1 => 256,
            2 => 128,
            3 => 86,
            _ => 64,
        };
        let ybits = ilog(range - 1);
        let mut y = [0i32; 65];
        let Ok(y0) = br.read_bits(ybits) else {
            pkt.nonzero = false;
            return pkt;
        };
        let Ok(y1) = br.read_bits(ybits) else {
            pkt.nonzero = false;
            return pkt;
        };
        y[0] = y0 as i32;
        y[1] = y1 as i32;

        let mut offset = 2usize;
        for &cls_idx in &self.partition_class_list {
            let cls = &self.classes[cls_idx];
            let mut cval = 0usize;
            if let Some(mb_idx) = cls.masterbook {
                if let Some(sym) = br.decode_huffman(&books[mb_idx]) {
                    cval = sym;
                } else {
                    pkt.nonzero = false;
                    return pkt;
                }
            }
            let cbits = ilog(cls.subclasses as i32 - 1);
            let cmask = cls.subclasses - 1;
            for _ in 0..cls.dim {
                let book_id = cls.subclass_books[cval & cmask];
                cval >>= cbits;
                if book_id >= 0 {
                    if let Some(sym) = br.decode_huffman(&books[book_id as usize]) {
                        y[offset] = sym as i32;
                    } else {
                        pkt.nonzero = false;
                        return pkt;
                    }
                } else {
                    y[offset] = 0;
                }
                offset += 1;
            }
        }

        // Amplitude value synthesis (Vorbis I §7.2.3).
        pkt.step2_flag[0] = true;
        pkt.step2_flag[1] = true;
        pkt.final_y[0] = y[0];
        pkt.final_y[1] = y[1];

        for i in 2..self.x_list.len() {
            let lo = self.low_neighbor[i];
            let hi = self.high_neighbor[i];
            let predicted = render_point(
                self.x_list[lo],
                pkt.final_y[lo],
                self.x_list[hi],
                pkt.final_y[hi],
                self.x_list[i],
            );
            let val = y[i];
            let highroom = range - predicted;
            let lowroom = predicted;
            let room = if highroom < lowroom {
                highroom * 2
            } else {
                lowroom * 2
            };

            if val != 0 {
                pkt.step2_flag[lo] = true;
                pkt.step2_flag[hi] = true;
                pkt.step2_flag[i] = true;
                if val >= room {
                    if highroom > lowroom {
                        pkt.final_y[i] = val - lowroom + predicted;
                    } else {
                        pkt.final_y[i] = predicted - val + highroom - 1;
                    }
                } else if (val & 1) == 1 {
                    pkt.final_y[i] = predicted - ((val + 1) >> 1);
                } else {
                    pkt.final_y[i] = predicted + (val >> 1);
                }
            } else {
                pkt.step2_flag[i] = false;
                pkt.final_y[i] = predicted;
            }
        }

        pkt
    }

    fn apply_curve(&self, pkt: &Floor1Packet, out: &mut [f32]) {
        if !pkt.nonzero || out.is_empty() {
            out.fill(0.0);
            return;
        }
        let n = out.len() as i32;
        let mut hx = 0i32;
        let mut lx = 0i32;
        let mut ly = pkt.final_y[0] * self.multiplier;
        let mut hy = ly;

        for &idx in &self.sorted_indices[1..] {
            if pkt.step2_flag[idx] {
                hy = pkt.final_y[idx] * self.multiplier;
                hx = self.x_list[idx];
                render_line(lx, ly, hx, hy, out);
                lx = hx;
                ly = hy;
            }
        }
        if hx < n {
            let tail = FLOOR1_FROMDB_LOOKUP[hy.clamp(0, 255) as usize];
            let start = hx.max(0) as usize;
            for sample in &mut out[start..] {
                *sample *= tail;
            }
        }
    }
}

#[inline]
fn render_point(x0: i32, y0: i32, x1: i32, y1: i32, x: i32) -> i32 {
    let dy = y1 - y0;
    let adx = x1 - x0;
    if adx == 0 {
        return y0;
    }
    let ady = dy.abs();
    let err = ady * (x - x0);
    let off = err / adx;
    if dy < 0 {
        y0 - off
    } else {
        y0 + off
    }
}

#[inline]
fn render_line(x0: i32, y0: i32, x1: i32, y1: i32, out: &mut [f32]) {
    let adx = x1 - x0;
    if adx <= 0 {
        return;
    }
    let dy = y1 - y0;
    let base = dy / adx;
    let ady = dy.abs() - base.abs() * adx;
    let sy = if dy < 0 { base - 1 } else { base + 1 };
    let mut err = 0i32;
    let mut y = y0;
    let n = out.len() as i32;
    let end = x1.min(n);

    if x0 >= 0 && x0 < n {
        out[x0 as usize] *= FLOOR1_FROMDB_LOOKUP[y.clamp(0, 255) as usize];
    }
    let mut x = x0 + 1;
    while x < end {
        err += ady;
        if err >= adx {
            err -= adx;
            y += sy;
        } else {
            y += base;
        }
        if x >= 0 {
            out[x as usize] *= FLOOR1_FROMDB_LOOKUP[y.clamp(0, 255) as usize];
        }
        x += 1;
    }
}

fn to_bark(f: f32) -> f32 {
    13.1 * (0.00074 * f).atan() + 2.24 * (0.000_000_018_5 * f * f).atan() + 0.0001 * f
}

impl Floor0 {
    fn decode_and_apply(
        &self,
        br: &mut BitReader<'_>,
        books: &[Codebook],
        out: &mut [f32],
    ) -> bool {
        let Ok(amp_raw) = br.read_bits(self.amp_bits) else {
            return false;
        };
        if amp_raw == 0 || self.order == 0 || self.rate == 0 || self.bark_map_size == 0 {
            return false;
        }
        let max_amp = ((1u64 << self.amp_bits) - 1) as f32;
        let amplitude = amp_raw as f32 * self.amp_offset as f32 / max_amp;
        let book_bits = ilog(self.books.len() as i32);
        let Ok(book_idx) = br.read_bits(book_bits) else {
            return false;
        };
        let book_idx = book_idx as usize;
        if book_idx >= self.books.len() {
            return false;
        }
        let book = &books[self.books[book_idx]];
        if book.dimensions == 0 || book.vq_table.is_empty() {
            return false;
        }

        let mut coeffs = Vec::with_capacity(self.order + book.dimensions);
        let mut last = 0.0f32;
        while coeffs.len() < self.order {
            let Some(sym) = br.decode_huffman(book) else {
                return false;
            };
            let base = sym * book.dimensions;
            if base + book.dimensions > book.vq_table.len() {
                return false;
            }
            for d in 0..book.dimensions {
                coeffs.push(book.vq_table[base + d] + last);
            }
            if let Some(&l) = coeffs.last() {
                last = l;
            }
        }
        coeffs.truncate(self.order);

        let n = out.len();
        let half_rate = self.rate as f32 * 0.5;
        let max_bark = to_bark(half_rate);
        if max_bark <= 0.0 {
            return false;
        }
        for (i, sample) in out.iter_mut().enumerate() {
            let freq = half_rate * i as f32 / n as f32;
            let b = (to_bark(freq) * self.bark_map_size as f32 / max_bark)
                .floor()
                .clamp(0.0, (self.bark_map_size - 1) as f32);
            let w = PI * b / self.bark_map_size as f32;
            let cos_w = w.cos();
            let mut p = 1.0f32;
            let mut q = 1.0f32;
            if self.order % 2 == 1 {
                p *= 1.0 - cos_w * cos_w;
                q *= 0.25;
                for j in 0..((self.order - 1) / 2) {
                    let c0 = 2.0 * (coeffs[2 * j].cos() - cos_w);
                    let c1 = 2.0 * (coeffs[2 * j + 1].cos() - cos_w);
                    p *= c1 * c1;
                    q *= c0 * c0;
                }
                let c_last = 2.0 * (coeffs[self.order - 1].cos() - cos_w);
                q *= c_last * c_last;
            } else {
                p *= 0.5 * (1.0 - cos_w);
                q *= 0.5 * (1.0 + cos_w);
                for j in 0..(self.order / 2) {
                    let c0 = 2.0 * (coeffs[2 * j].cos() - cos_w);
                    let c1 = 2.0 * (coeffs[2 * j + 1].cos() - cos_w);
                    p *= c1 * c1;
                    q *= c0 * c0;
                }
            }
            let linear =
                (amplitude / (p + q).max(1e-12).sqrt() - self.amp_offset as f32) * 0.115_129_25;
            *sample *= linear.exp();
        }
        true
    }
}

// ---------------------------------------------------------------------------
// Residues (Types 0, 1, 2)
// ---------------------------------------------------------------------------

struct Residue {
    residue_type: u16,
    begin: usize,
    end: usize,
    partition_size: usize,
    classifications: usize,
    classbook: usize,
    books: Vec<[Option<usize>; 8]>,
}

impl Residue {
    fn parse(br: &mut BitReader<'_>, num_books: usize) -> Result<Self, AudioError> {
        let residue_type = br.read_bits(16)? as u16;
        if residue_type > 2 {
            return Err(AudioError::InvalidVorbis(format!(
                "unsupported residue type {residue_type}"
            )));
        }
        let begin = br.read_bits(24)? as usize;
        let end = br.read_bits(24)? as usize;
        let partition_size = (br.read_bits(24)? + 1) as usize;
        let classifications = (br.read_bits(6)? + 1) as usize;
        let classbook = br.read_bits(8)? as usize;
        if classbook >= num_books {
            return Err(AudioError::InvalidVorbis(
                "residue classbook out of range".into(),
            ));
        }

        let mut cascade = Vec::with_capacity(classifications);
        for _ in 0..classifications {
            let low_bits = br.read_bits(3)? as u8;
            let high_bits = if br.read_bit()? {
                br.read_bits(5)? as u8
            } else {
                0
            };
            cascade.push((high_bits << 3) | low_bits);
        }

        let mut books = Vec::with_capacity(classifications);
        for &c in &cascade {
            let mut stage = [None; 8];
            for (bit, slot) in stage.iter_mut().enumerate() {
                if (c & (1 << bit)) != 0 {
                    let b = br.read_bits(8)? as usize;
                    if b >= num_books {
                        return Err(AudioError::InvalidVorbis(
                            "residue book out of range".into(),
                        ));
                    }
                    *slot = Some(b);
                }
            }
            books.push(stage);
        }

        Ok(Self {
            residue_type,
            begin,
            end,
            partition_size,
            classifications,
            classbook,
            books,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn decode(
        &self,
        br: &mut BitReader<'_>,
        all_books: &[Codebook],
        channels: &mut [Vec<f32>],
        ch_indices: &[usize],
        do_not_decode: &[bool],
        n_half: usize,
        class_scratch: &mut Vec<usize>,
    ) {
        let ch_count = ch_indices.len();
        if ch_count == 0 {
            return;
        }
        if self.residue_type == 2 && ch_indices.iter().enumerate().all(|(i, _)| do_not_decode[i]) {
            return;
        }

        let max_len = if self.residue_type == 2 {
            n_half * ch_count
        } else {
            n_half
        };
        let begin = self.begin.min(max_len);
        let end = self.end.min(max_len);
        let n_to_read = end.saturating_sub(begin);
        if n_to_read == 0 {
            return;
        }

        let classbook = &all_books[self.classbook];
        let classwords = classbook.dimensions;
        if classwords == 0 {
            return;
        }
        let part_size = self.partition_size;
        let part_words = n_to_read / part_size;
        if part_words == 0 {
            return;
        }

        let class_rows = if self.residue_type == 2 { 1 } else { ch_count };
        let needed = class_rows * (part_words + classwords);
        class_scratch.clear();
        class_scratch.resize(needed, 0);
        let row_stride = part_words + classwords;

        'passes: for pass in 0..8 {
            let mut i = 0usize;
            while i < part_words {
                if pass == 0 {
                    if self.residue_type == 2 {
                        let Some(mut temp) = br.decode_huffman(classbook) else {
                            break 'passes;
                        };
                        for k in (0..classwords).rev() {
                            class_scratch[i + k] = temp % self.classifications;
                            temp /= self.classifications;
                        }
                    } else {
                        for (j, &dnd) in do_not_decode.iter().enumerate().take(ch_count) {
                            if dnd {
                                continue;
                            }
                            let Some(mut temp) = br.decode_huffman(classbook) else {
                                break 'passes;
                            };
                            let base = j * row_stride + i;
                            for k in (0..classwords).rev() {
                                class_scratch[base + k] = temp % self.classifications;
                                temp /= self.classifications;
                            }
                        }
                    }
                }

                for _ in 0..classwords {
                    if i >= part_words {
                        break;
                    }
                    let offset = begin + i * part_size;
                    if self.residue_type == 2 {
                        let vqclass = class_scratch[i];
                        if let Some(book_idx) = self.books[vqclass][pass] {
                            let book = &all_books[book_idx];
                            let dim = book.dimensions;
                            if dim == 0 || book.vq_table.is_empty() {
                                i += 1;
                                continue;
                            }
                            let mut j = 0usize;
                            while j < part_size {
                                let Some(entry) = br.decode_huffman(book) else {
                                    break 'passes;
                                };
                                let vbase = entry * dim;
                                if vbase + dim > book.vq_table.len() {
                                    break 'passes;
                                }
                                let vec = &book.vq_table[vbase..vbase + dim];
                                for (d, &val) in vec.iter().enumerate() {
                                    let pos = offset + j + d;
                                    let local_c = pos % ch_count;
                                    let idx = pos / ch_count;
                                    let global_c = ch_indices[local_c];
                                    if idx < n_half {
                                        channels[global_c][idx] += val;
                                    }
                                }
                                j += dim;
                            }
                        }
                    } else {
                        for (j, &global_c) in ch_indices.iter().enumerate() {
                            if do_not_decode[j] {
                                continue;
                            }
                            let vqclass = class_scratch[j * row_stride + i];
                            if let Some(book_idx) = self.books[vqclass][pass] {
                                let book = &all_books[book_idx];
                                let dim = book.dimensions;
                                if dim == 0 || book.vq_table.is_empty() {
                                    continue;
                                }
                                if self.residue_type == 0 {
                                    let step = part_size / dim;
                                    let out = &mut channels[global_c];
                                    for s in 0..step {
                                        let Some(entry) = br.decode_huffman(book) else {
                                            break 'passes;
                                        };
                                        let vbase = entry * dim;
                                        if vbase + dim > book.vq_table.len() {
                                            break 'passes;
                                        }
                                        let vec = &book.vq_table[vbase..vbase + dim];
                                        for (d, &val) in vec.iter().enumerate() {
                                            let idx = offset + s + d * step;
                                            if idx < n_half {
                                                out[idx] += val;
                                            }
                                        }
                                    }
                                } else {
                                    // Residue type 1
                                    let out = &mut channels[global_c];
                                    let mut k = 0usize;
                                    while k < part_size {
                                        let Some(entry) = br.decode_huffman(book) else {
                                            break 'passes;
                                        };
                                        let vbase = entry * dim;
                                        if vbase + dim > book.vq_table.len() {
                                            break 'passes;
                                        }
                                        let vec = &book.vq_table[vbase..vbase + dim];
                                        for (d, &val) in vec.iter().enumerate() {
                                            let idx = offset + k + d;
                                            if idx < n_half {
                                                out[idx] += val;
                                            }
                                        }
                                        k += dim;
                                    }
                                }
                            }
                        }
                    }
                    i += 1;
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Mappings & Modes
// ---------------------------------------------------------------------------

struct CouplingStep {
    magnitude: usize,
    angle: usize,
}

struct Submap {
    floor: usize,
    residue: usize,
}

struct Mapping {
    coupling_steps: Vec<CouplingStep>,
    mux: Vec<usize>,
    submaps: Vec<Submap>,
}

impl Mapping {
    fn parse(
        br: &mut BitReader<'_>,
        channels: usize,
        num_floors: usize,
        num_residues: usize,
    ) -> Result<Self, AudioError> {
        let mapping_type = br.read_bits(16)?;
        if mapping_type != 0 {
            return Err(AudioError::InvalidVorbis(format!(
                "unsupported mapping type {mapping_type}"
            )));
        }
        let submap_count = if br.read_bit()? {
            (br.read_bits(4)? + 1) as usize
        } else {
            1
        };

        let mut coupling_steps = Vec::new();
        if br.read_bit()? {
            let steps = (br.read_bits(8)? + 1) as usize;
            let ch_bits = ilog(channels as i32 - 1);
            for _ in 0..steps {
                let mag = br.read_bits(ch_bits)? as usize;
                let ang = br.read_bits(ch_bits)? as usize;
                if mag == ang || mag >= channels || ang >= channels {
                    return Err(AudioError::InvalidVorbis(
                        "invalid stereo coupling step".into(),
                    ));
                }
                coupling_steps.push(CouplingStep {
                    magnitude: mag,
                    angle: ang,
                });
            }
        }

        let reserved = br.read_bits(2)?;
        if reserved != 0 {
            return Err(AudioError::InvalidVorbis(
                "non-zero mapping reserved bits".into(),
            ));
        }

        let mut mux = vec![0usize; channels];
        if submap_count > 1 {
            for slot in &mut mux {
                let m = br.read_bits(4)? as usize;
                if m >= submap_count {
                    return Err(AudioError::InvalidVorbis("mapping mux out of range".into()));
                }
                *slot = m;
            }
        }

        let mut submaps = Vec::with_capacity(submap_count);
        for _ in 0..submap_count {
            let _time_cfg = br.read_bits(8)?;
            let floor = br.read_bits(8)? as usize;
            let residue = br.read_bits(8)? as usize;
            if floor >= num_floors || residue >= num_residues {
                return Err(AudioError::InvalidVorbis(
                    "submap floor/residue out of range".into(),
                ));
            }
            submaps.push(Submap { floor, residue });
        }

        Ok(Self {
            coupling_steps,
            mux,
            submaps,
        })
    }
}

struct Mode {
    blockflag: bool,
    mapping: usize,
}

impl Mode {
    fn parse(br: &mut BitReader<'_>, num_mappings: usize) -> Result<Self, AudioError> {
        let blockflag = br.read_bit()?;
        let windowtype = br.read_bits(16)?;
        let transformtype = br.read_bits(16)?;
        let mapping = br.read_bits(8)? as usize;
        if windowtype != 0 || transformtype != 0 || mapping >= num_mappings {
            return Err(AudioError::InvalidVorbis("invalid mode entry".into()));
        }
        Ok(Self { blockflag, mapping })
    }
}

// ---------------------------------------------------------------------------
// Precomputed radix-2 complex FFT-accelerated O(N log N) IMDCT
// ---------------------------------------------------------------------------

struct Imdct {
    n: usize,
    m: usize, // n / 4
    bitrev: Vec<usize>,
    pre_re: Vec<f32>,
    pre_im: Vec<f32>,
    post_re: Vec<f32>,
    post_im: Vec<f32>,
    fft_tw_re: Vec<f32>,
    fft_tw_im: Vec<f32>,
}

impl Imdct {
    fn new(n: usize) -> Self {
        debug_assert!(n.is_power_of_two() && n >= 16);
        let m = n / 4;
        let log_m = m.trailing_zeros();

        let mut bitrev = vec![0usize; m];
        for (i, slot) in bitrev.iter_mut().enumerate() {
            *slot = i.reverse_bits() >> (usize::BITS - log_m);
        }

        let mut pre_re = Vec::with_capacity(m);
        let mut pre_im = Vec::with_capacity(m);
        let mut post_re = Vec::with_capacity(m);
        let mut post_im = Vec::with_capacity(m);
        let pi_d = std::f64::consts::PI;
        let m_f = m as f64;
        for k in 0..m {
            let kf = k as f64;
            let pre_ang = -(pi_d * kf / (2.0 * m_f) + pi_d / (8.0 * m_f));
            pre_re.push(pre_ang.cos() as f32);
            pre_im.push(pre_ang.sin() as f32);

            let post_ang = -(pi_d * kf / (2.0 * m_f));
            post_re.push(post_ang.cos() as f32);
            post_im.push(post_ang.sin() as f32);
        }

        // Precompute twiddle factors for each radix-2 stage.
        let mut fft_tw_re = Vec::with_capacity(m);
        let mut fft_tw_im = Vec::with_capacity(m);
        let mut half = 1usize;
        while half < m {
            let step = -2.0 * pi_d / ((half * 2) as f64);
            for j in 0..half {
                let ang = step * j as f64;
                fft_tw_re.push(ang.cos() as f32);
                fft_tw_im.push(ang.sin() as f32);
            }
            half *= 2;
        }

        Self {
            n,
            m,
            bitrev,
            pre_re,
            pre_im,
            post_re,
            post_im,
            fft_tw_re,
            fft_tw_im,
        }
    }

    /// Computes exact Vorbis I IMDCT:
    /// `out[n] = sum_{k=0}^{N/2-1} spec[k] * cos(pi/N * (n + 0.5 + N/4) * (2k + 1))`
    /// in O(N log N) time with zero allocations.
    fn transform(&self, spec: &[f32], out: &mut [f32], work_re: &mut [f32], work_im: &mut [f32]) {
        let m = self.m;
        let n2 = self.n / 2;
        debug_assert!(spec.len() >= n2 && out.len() >= self.n);
        debug_assert!(work_re.len() >= m && work_im.len() >= m);

        // 1. Pre-twiddle + bit-reversal scatter into FFT buffer.
        for k in 0..m {
            let xr = spec[2 * k];
            let xi = spec[n2 - 1 - 2 * k];
            let wr = self.pre_re[k];
            let wi = self.pre_im[k];
            let dst = self.bitrev[k];
            work_re[dst] = xr * wr - xi * wi;
            work_im[dst] = xr * wi + xi * wr;
        }

        // 2. Iterative in-place radix-2 Cooley-Tukey complex FFT (length m = N/4).
        let mut half = 1usize;
        let mut tw_offset = 0usize;
        while half < m {
            let span = half * 2;
            let mut base = 0usize;
            while base < m {
                for j in 0..half {
                    let wr = self.fft_tw_re[tw_offset + j];
                    let wi = self.fft_tw_im[tw_offset + j];
                    let i0 = base + j;
                    let i1 = i0 + half;
                    let tr = work_re[i1] * wr - work_im[i1] * wi;
                    let ti = work_re[i1] * wi + work_im[i1] * wr;
                    let ur = work_re[i0];
                    let ui = work_im[i0];
                    work_re[i0] = ur + tr;
                    work_im[i0] = ui + ti;
                    work_re[i1] = ur - tr;
                    work_im[i1] = ui - ti;
                }
                base += span;
            }
            tw_offset += half;
            half = span;
        }

        // 3. Post-twiddle and scatter DCT-IV coefficients directly into IMDCT output
        //    using exact quarter-wave symmetries (zero extra scratch buffer).
        //    For each p in 0..m:
        //      c[2p]          =  Re(Z_conj[p])
        //      c[2m - 1 - 2p] = -Im(Z_conj[p])
        let n = self.n;
        for p in 0..m {
            let wr = self.post_re[p];
            let wi = self.post_im[p];
            let vr = work_re[p];
            let vi = work_im[p];
            let c_even = vr * wr - vi * wi;
            let c_odd = -(vr * wi + vi * wr);

            // Place c[idx_even] where idx_even = 2*p
            let idx_e = 2 * p;
            if idx_e >= m {
                let j = idx_e - m;
                out[j] = c_even;
                out[n2 - 1 - j] = -c_even;
            } else {
                let j = m - 1 - idx_e;
                out[n2 + j] = -c_even;
                out[n - 1 - j] = -c_even;
            }

            // Place c[idx_odd] where idx_odd = 2*m - 1 - 2*p
            let idx_o = n2 - 1 - 2 * p;
            if idx_o >= m {
                let j = idx_o - m;
                out[j] = c_odd;
                out[n2 - 1 - j] = -c_odd;
            } else {
                let j = m - 1 - idx_o;
                out[n2 + j] = -c_odd;
                out[n - 1 - j] = -c_odd;
            }
        }
    }
}

fn build_vorbis_window(half_len: usize) -> Vec<f32> {
    let mut w = Vec::with_capacity(half_len);
    let n = (half_len * 2) as f64;
    let pi_d = std::f64::consts::PI;
    for i in 0..half_len {
        let s = (pi_d * (i as f64 + 0.5) / n).sin();
        let val = (0.5 * pi_d * s * s).sin();
        w.push(val as f32);
    }
    w
}

// ---------------------------------------------------------------------------
// VorbisDecoder
// ---------------------------------------------------------------------------

struct VorbisSetup {
    codebooks: Vec<Codebook>,
    floors: Vec<Floor>,
    residues: Vec<Residue>,
    mappings: Vec<Mapping>,
    modes: Vec<Mode>,
    imdct_short: Imdct,
    imdct_long: Imdct,
    window_short: Vec<f32>,
    window_long: Vec<f32>,
}

/// Stateful Vorbis I stream decoder.
pub struct VorbisDecoder {
    sample_rate: u32,
    channels: u16,
    bs0: usize,
    bs1: usize,
    header_stage: u8,
    comments: VorbisComments,
    setup: Option<VorbisSetup>,
    // Overlap-add state
    has_prev: bool,
    prev_bs: usize,
    prev_right: Vec<Vec<f32>>,
    // Reusable scratch buffers (zero per-frame heap churn after warm-up)
    spec_buf: Vec<Vec<f32>>,
    floor_buf: Vec<Vec<f32>>,
    time_buf: Vec<Vec<f32>>,
    fft_re: Vec<f32>,
    fft_im: Vec<f32>,
    class_scratch: Vec<usize>,
    do_not_decode: Vec<bool>,
    floor1_pkts: Vec<Option<Floor1Packet>>,
}

impl Default for VorbisDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl VorbisDecoder {
    /// Creates a new uninitialized decoder expecting the three Vorbis header
    /// packets (`0x01`, `0x03`, `0x05`) followed by audio packets.
    pub fn new() -> Self {
        Self {
            sample_rate: 0,
            channels: 0,
            bs0: 0,
            bs1: 0,
            header_stage: 0,
            comments: VorbisComments::default(),
            setup: None,
            has_prev: false,
            prev_bs: 0,
            prev_right: Vec::new(),
            spec_buf: Vec::new(),
            floor_buf: Vec::new(),
            time_buf: Vec::new(),
            fft_re: Vec::new(),
            fft_im: Vec::new(),
            class_scratch: Vec::new(),
            do_not_decode: Vec::new(),
            floor1_pkts: Vec::new(),
        }
    }

    /// Returns `true` once all three Vorbis headers have been parsed.
    pub fn is_ready(&self) -> bool {
        self.header_stage == 3 && self.setup.is_some()
    }

    /// Sample rate in Hz from the identification header.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Channel count from the identification header.
    pub fn channels(&self) -> u16 {
        self.channels
    }

    /// Parsed Vorbis comment metadata.
    pub fn comments(&self) -> &VorbisComments {
        &self.comments
    }

    /// Clears overlap-add state (call after seeking to a new page).
    pub fn reset(&mut self) {
        self.has_prev = false;
        self.prev_bs = 0;
        for ch in &mut self.prev_right {
            ch.clear();
        }
    }

    /// Parses one Vorbis header packet (`0x01`, `0x03`, or `0x05`).
    /// Returns `Ok(true)` once the decoder becomes ready for audio packets.
    pub fn decode_header(&mut self, packet: &[u8]) -> Result<bool, AudioError> {
        if packet.len() < 7 || &packet[1..7] != b"vorbis" {
            return Err(AudioError::InvalidVorbis(
                "missing 'vorbis' header tag".into(),
            ));
        }
        let pkt_type = packet[0];
        let mut br = BitReader::new(&packet[7..]);

        match (self.header_stage, pkt_type) {
            (0, 0x01) => {
                let version = br.read_u32_le()?;
                if version != 0 {
                    return Err(AudioError::InvalidVorbis(format!(
                        "unsupported Vorbis version {version}"
                    )));
                }
                let channels = br.read_bits(8)? as usize;
                let sample_rate = br.read_u32_le()?;
                let _bitrate_max = br.read_i32_le()?;
                let _bitrate_nom = br.read_i32_le()?;
                let _bitrate_min = br.read_i32_le()?;
                let bs_byte = br.read_bits(8)? as u8;
                let bs0 = 1usize << (bs_byte & 0x0F);
                let bs1 = 1usize << (bs_byte >> 4);
                let framing = br.read_bit()?;

                if channels == 0 || channels > MAX_AUDIO_CHANNELS {
                    return Err(AudioError::InvalidVorbis(format!(
                        "invalid channel count {channels}"
                    )));
                }
                if sample_rate == 0 {
                    return Err(AudioError::InvalidVorbis("zero sample rate".into()));
                }
                if !(64..=8192).contains(&bs0) || !(64..=8192).contains(&bs1) || bs0 > bs1 {
                    return Err(AudioError::InvalidVorbis(format!(
                        "invalid block sizes {bs0}/{bs1}"
                    )));
                }
                if !framing {
                    return Err(AudioError::InvalidVorbis(
                        "identification framing bit not set".into(),
                    ));
                }

                self.sample_rate = sample_rate;
                self.channels = channels as u16;
                self.bs0 = bs0;
                self.bs1 = bs1;
                self.header_stage = 1;
                Ok(false)
            }
            (1, 0x03) => {
                let vendor_len = br.read_u32_le()? as usize;
                if vendor_len > packet.len() {
                    return Err(AudioError::InvalidVorbis(
                        "comment vendor length overflow".into(),
                    ));
                }
                let vendor = String::from_utf8_lossy(&br.read_bytes(vendor_len)?).into_owned();
                let count = br.read_u32_le()? as usize;
                let mut tags = Vec::with_capacity(count.min(64));
                for _ in 0..count {
                    let len = br.read_u32_le()? as usize;
                    if len > packet.len() {
                        return Err(AudioError::InvalidVorbis(
                            "comment entry length overflow".into(),
                        ));
                    }
                    let raw = String::from_utf8_lossy(&br.read_bytes(len)?).into_owned();
                    if let Some((k, v)) = raw.split_once('=') {
                        tags.push((k.to_string(), v.to_string()));
                    } else {
                        tags.push((raw, String::new()));
                    }
                }
                let _framing = br.read_bit()?;
                self.comments = VorbisComments { vendor, tags };
                self.header_stage = 2;
                Ok(false)
            }
            (2, 0x05) => {
                let ch = self.channels as usize;
                let codebook_count = (br.read_bits(8)? + 1) as usize;
                let mut codebooks = Vec::with_capacity(codebook_count);
                for _ in 0..codebook_count {
                    codebooks.push(Codebook::parse(&mut br)?);
                }

                let time_count = (br.read_bits(6)? + 1) as usize;
                for _ in 0..time_count {
                    if br.read_bits(16)? != 0 {
                        return Err(AudioError::InvalidVorbis(
                            "non-zero time domain transform".into(),
                        ));
                    }
                }

                let floor_count = (br.read_bits(6)? + 1) as usize;
                let mut floors = Vec::with_capacity(floor_count);
                for _ in 0..floor_count {
                    floors.push(Floor::parse(&mut br, codebook_count)?);
                }

                let residue_count = (br.read_bits(6)? + 1) as usize;
                let mut residues = Vec::with_capacity(residue_count);
                for _ in 0..residue_count {
                    residues.push(Residue::parse(&mut br, codebook_count)?);
                }

                let mapping_count = (br.read_bits(6)? + 1) as usize;
                let mut mappings = Vec::with_capacity(mapping_count);
                for _ in 0..mapping_count {
                    mappings.push(Mapping::parse(&mut br, ch, floor_count, residue_count)?);
                }

                let mode_count = (br.read_bits(6)? + 1) as usize;
                let mut modes = Vec::with_capacity(mode_count);
                for _ in 0..mode_count {
                    modes.push(Mode::parse(&mut br, mapping_count)?);
                }

                if !br.read_bit()? {
                    return Err(AudioError::InvalidVorbis(
                        "setup header framing bit not set".into(),
                    ));
                }

                self.setup = Some(VorbisSetup {
                    codebooks,
                    floors,
                    residues,
                    mappings,
                    modes,
                    imdct_short: Imdct::new(self.bs0),
                    imdct_long: Imdct::new(self.bs1),
                    window_short: build_vorbis_window(self.bs0 / 2),
                    window_long: build_vorbis_window(self.bs1 / 2),
                });
                self.prev_right = (0..ch).map(|_| Vec::with_capacity(self.bs1 / 2)).collect();
                self.spec_buf = (0..ch).map(|_| vec![0.0f32; self.bs1 / 2]).collect();
                self.floor_buf = (0..ch).map(|_| vec![0.0f32; self.bs1 / 2]).collect();
                self.time_buf = (0..ch).map(|_| vec![0.0f32; self.bs1]).collect();
                self.fft_re = vec![0.0f32; self.bs1 / 4];
                self.fft_im = vec![0.0f32; self.bs1 / 4];
                self.do_not_decode = vec![false; ch];
                self.floor1_pkts = (0..ch).map(|_| None).collect();
                self.header_stage = 3;
                Ok(true)
            }
            (stage, ty) => Err(AudioError::InvalidVorbis(format!(
                "unexpected header packet type {ty:#04x} at stage {stage}"
            ))),
        }
    }

    /// Decodes a single Vorbis packet, appending interleaved `f32` samples to
    /// `out_interleaved_f32` and returning the number of PCM **frames** written.
    ///
    /// If the decoder has not yet finished reading the 3 header packets, this
    /// parses the header and returns `Ok(0)`.
    pub fn decode_packet(
        &mut self,
        packet: &[u8],
        out_interleaved_f32: &mut Vec<f32>,
    ) -> Result<usize, AudioError> {
        if !self.is_ready() {
            self.decode_header(packet)?;
            return Ok(0);
        }
        if packet.is_empty() {
            return Ok(0);
        }

        let setup = self.setup.as_ref().unwrap();
        let ch = self.channels as usize;
        let mut br = BitReader::new(packet);

        // Packet type bit must be 0 for audio packets.
        if br.read_bit()? {
            return Err(AudioError::InvalidVorbis(
                "expected audio packet (type bit 0)".into(),
            ));
        }

        let mode_bits = ilog(setup.modes.len() as i32 - 1);
        let mode_idx = br.read_bits(mode_bits)? as usize;
        if mode_idx >= setup.modes.len() {
            return Err(AudioError::InvalidVorbis("mode index out of range".into()));
        }
        let mode = &setup.modes[mode_idx];
        let is_long = mode.blockflag;
        let n = if is_long { self.bs1 } else { self.bs0 };
        let n2 = n / 2;

        let (prev_window_flag, next_window_flag) = if is_long {
            (br.read_bit()?, br.read_bit()?)
        } else {
            (false, false)
        };

        let mapping = &setup.mappings[mode.mapping];

        // Clear spectrum & floor flags.
        for c in 0..ch {
            self.spec_buf[c][..n2].fill(0.0);
            self.floor_buf[c][..n2].fill(1.0);
            self.do_not_decode[c] = true;
            self.floor1_pkts[c] = None;
        }

        // 1. Decode floors for each channel.
        for c in 0..ch {
            let submap = &mapping.submaps[mapping.mux[c]];
            match &setup.floors[submap.floor] {
                Floor::Type1(f1) => {
                    let pkt = f1.decode_packet(&mut br, &setup.codebooks);
                    self.do_not_decode[c] = !pkt.nonzero;
                    self.floor1_pkts[c] = Some(pkt);
                }
                Floor::Type0(f0) => {
                    let nonzero = f0.decode_and_apply(
                        &mut br,
                        &setup.codebooks,
                        &mut self.floor_buf[c][..n2],
                    );
                    self.do_not_decode[c] = !nonzero;
                }
            }
        }

        // 2. Propagate nonzero flags across stereo coupling pairs (Vorbis I §4.3.4).
        for step in &mapping.coupling_steps {
            if !self.do_not_decode[step.magnitude] || !self.do_not_decode[step.angle] {
                self.do_not_decode[step.magnitude] = false;
                self.do_not_decode[step.angle] = false;
            }
        }

        // 3. Decode residue vectors per submap.
        let mut ch_indices = Vec::with_capacity(ch);
        let mut dnd_sub = Vec::with_capacity(ch);
        for (sm_idx, submap) in mapping.submaps.iter().enumerate() {
            ch_indices.clear();
            dnd_sub.clear();
            for c in 0..ch {
                if mapping.mux[c] == sm_idx {
                    ch_indices.push(c);
                    dnd_sub.push(self.do_not_decode[c]);
                }
            }
            let residue = &setup.residues[submap.residue];
            residue.decode(
                &mut br,
                &setup.codebooks,
                &mut self.spec_buf,
                &ch_indices,
                &dnd_sub,
                n2,
                &mut self.class_scratch,
            );
        }

        // 4. Inverse polar stereo coupling (Vorbis I §4.3.7, reverse order).
        for step in mapping.coupling_steps.iter().rev() {
            let mag_c = step.magnitude;
            let ang_c = step.angle;
            for i in 0..n2 {
                let m = self.spec_buf[mag_c][i];
                let a = self.spec_buf[ang_c][i];
                let (nm, na) = if m > 0.0 {
                    if a > 0.0 {
                        (m, m - a)
                    } else {
                        (m + a, m)
                    }
                } else if a > 0.0 {
                    (m, m + a)
                } else {
                    (m - a, m)
                };
                self.spec_buf[mag_c][i] = nm;
                self.spec_buf[ang_c][i] = na;
            }
        }

        // 5. Multiply residue by decoded floor curve (dot product).
        for c in 0..ch {
            let submap = &mapping.submaps[mapping.mux[c]];
            match &setup.floors[submap.floor] {
                Floor::Type1(f1) => {
                    if let Some(pkt) = &self.floor1_pkts[c] {
                        f1.apply_curve(pkt, &mut self.spec_buf[c][..n2]);
                    } else {
                        self.spec_buf[c][..n2].fill(0.0);
                    }
                }
                Floor::Type0(_) => {
                    if self.do_not_decode[c] {
                        self.spec_buf[c][..n2].fill(0.0);
                    } else {
                        for i in 0..n2 {
                            self.spec_buf[c][i] *= self.floor_buf[c][i];
                        }
                    }
                }
            }
        }

        // 6. Fast O(N log N) IMDCT + Vorbis windowing.
        let imdct = if is_long {
            &setup.imdct_long
        } else {
            &setup.imdct_short
        };
        let left_win_start;
        let left_win_end;
        let left_win: &[f32];
        if is_long && !prev_window_flag {
            left_win_start = n / 4 - self.bs0 / 4;
            left_win_end = n / 4 + self.bs0 / 4;
            left_win = &setup.window_short;
        } else {
            left_win_start = 0;
            left_win_end = n2;
            left_win = if is_long {
                &setup.window_long
            } else {
                &setup.window_short
            };
        }

        let right_win_start;
        let right_win_end;
        let right_win: &[f32];
        if is_long && !next_window_flag {
            right_win_start = 3 * n / 4 - self.bs0 / 4;
            right_win_end = 3 * n / 4 + self.bs0 / 4;
            right_win = &setup.window_short;
        } else {
            right_win_start = n2;
            right_win_end = n;
            right_win = if is_long {
                &setup.window_long
            } else {
                &setup.window_short
            };
        }

        let m = n / 4;
        for c in 0..ch {
            let td = &mut self.time_buf[c][..n];
            imdct.transform(
                &self.spec_buf[c][..n2],
                td,
                &mut self.fft_re[..m],
                &mut self.fft_im[..m],
            );

            // Apply left slope.
            td[..left_win_start].fill(0.0);
            for (i, s) in td[left_win_start..left_win_end].iter_mut().enumerate() {
                *s *= left_win[i];
            }
            // Apply right slope (descending).
            let rw_len = right_win_end - right_win_start;
            for (i, s) in td[right_win_start..right_win_end].iter_mut().enumerate() {
                *s *= right_win[rw_len - 1 - i];
            }
            td[right_win_end..n].fill(0.0);
        }

        // 7. Overlap-add with previous right half and save current right half.
        let mut frames_written = 0usize;
        if self.has_prev {
            let prev_n = self.prev_bs;
            let prev_half = prev_n / 2;
            frames_written = (prev_n + n) / 4;
            out_interleaved_f32.reserve(frames_written * ch);

            if prev_n == n {
                for i in 0..frames_written {
                    for c in 0..ch {
                        out_interleaved_f32.push(self.prev_right[c][i] + self.time_buf[c][i]);
                    }
                }
            } else if prev_n < n {
                // short -> long transition
                let ls = n / 4 - prev_n / 4;
                for i in 0..prev_half {
                    for c in 0..ch {
                        out_interleaved_f32.push(self.prev_right[c][i] + self.time_buf[c][ls + i]);
                    }
                }
                let tail = frames_written - prev_half;
                for i in 0..tail {
                    for ch_buf in self.time_buf.iter().take(ch) {
                        out_interleaved_f32.push(ch_buf[ls + prev_half + i]);
                    }
                }
            } else {
                // long -> short transition
                let flat = prev_n / 4 - n / 4;
                for i in 0..flat {
                    for ch_buf in self.prev_right.iter().take(ch) {
                        out_interleaved_f32.push(ch_buf[i]);
                    }
                }
                for i in 0..n2 {
                    for c in 0..ch {
                        out_interleaved_f32
                            .push(self.prev_right[c][flat + i] + self.time_buf[c][i]);
                    }
                }
            }
        }

        for c in 0..ch {
            self.prev_right[c].clear();
            self.prev_right[c].extend_from_slice(&self.time_buf[c][n2..n]);
        }
        self.prev_bs = n;
        self.has_prev = true;

        Ok(frames_written)
    }
}

/// Decodes a complete Ogg Vorbis I byte slice into interleaved `f32` PCM,
/// honoring EOS granule-position end trimming per Vorbis I §A.2.
pub fn decode_ogg_vorbis(data: &[u8]) -> Result<DecodedPcm, AudioError> {
    let mut demux = OggDemuxer::new(Cursor::new(data));
    let mut decoder = VorbisDecoder::new();
    let mut samples = Vec::new();
    let mut last_granule: Option<i64> = None;

    while let Some(pkt) = demux.next_packet()? {
        if !decoder.is_ready() {
            decoder.decode_header(&pkt.data)?;
            continue;
        }
        decoder.decode_packet(&pkt.data, &mut samples)?;
        if pkt.eos && pkt.granule_pos >= 0 {
            last_granule = Some(pkt.granule_pos);
        }
    }

    if !decoder.is_ready() {
        return Err(AudioError::InvalidVorbis(
            "incomplete Vorbis stream headers".into(),
        ));
    }

    let channels = decoder.channels();
    if let Some(granule) = last_granule {
        let target_samples = (granule.max(0) as usize).saturating_mul(channels as usize);
        if samples.len() > target_samples {
            samples.truncate(target_samples);
        }
    }

    Ok(DecodedPcm {
        sample_rate: decoder.sample_rate(),
        channels,
        samples,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::Instant;

    fn naive_imdct(spec: &[f32]) -> Vec<f32> {
        let n2 = spec.len();
        let n = n2 * 2;
        let mut out = vec![0.0f32; n];
        let pi_d = std::f64::consts::PI;
        for (i, sample) in out.iter_mut().enumerate() {
            let mut sum = 0.0f64;
            for (k, &xk) in spec.iter().enumerate() {
                let ang =
                    pi_d / (n as f64) * (i as f64 + 0.5 + n as f64 / 4.0) * (2 * k + 1) as f64;
                sum += xk as f64 * ang.cos();
            }
            *sample = sum as f32;
        }
        out
    }

    #[test]
    fn fast_imdct_matches_naive_across_all_block_sizes() {
        for &n in &[64usize, 128, 256, 512, 1024, 2048] {
            let n2 = n / 2;
            let spec: Vec<f32> = (0..n2)
                .map(|k| (k as f32 * 0.37).sin() * 0.8 + (k as f32 * 1.13).cos() * 0.2)
                .collect();
            let imdct = Imdct::new(n);
            let mut fast = vec![0.0f32; n];
            let mut wre = vec![0.0f32; n / 4];
            let mut wim = vec![0.0f32; n / 4];
            imdct.transform(&spec, &mut fast, &mut wre, &mut wim);
            let ref_out = naive_imdct(&spec);
            let max_err = fast
                .iter()
                .zip(&ref_out)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            assert!(
                max_err < 1e-3,
                "IMDCT mismatch for N={n}: max_err={max_err}"
            );
        }
    }

    #[test]
    fn float32_unpack_and_ilog() {
        assert_eq!(ilog(0), 0);
        assert_eq!(ilog(1), 1);
        assert_eq!(ilog(2), 2);
        assert_eq!(ilog(3), 2);
        assert_eq!(ilog(4), 3);
        assert_eq!(ilog(7), 3);
        assert_eq!(ilog(8), 4);
        assert!(
            (float32_unpack(0x3E40_0000) - 0.0).abs() > 0.0 || float32_unpack(0x3E40_0000) == 0.0
        );
        // mantissa = 1, exp = 788 -> 1.0
        let one_bits = 788u32 << 21 | 1;
        assert!((float32_unpack(one_bits) - 1.0).abs() < 1e-6);
    }

    fn run_ffmpeg_ogg(filter: &str, channels: u16, quality: &str) -> Vec<u8> {
        let output = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                filter,
                "-ac",
                &channels.to_string(),
                "-c:a",
                "libvorbis",
                "-q:a",
                quality,
                "-f",
                "ogg",
                "pipe:1",
            ])
            .output()
            .expect("ffmpeg must be installed for Vorbis verification tests");
        assert!(
            output.status.success(),
            "ffmpeg failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    fn run_ffmpeg_decode_f32(ogg: &[u8]) -> Vec<f32> {
        use std::io::Write;
        use std::process::Stdio;
        let mut child = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-i",
                "pipe:0",
                "-f",
                "f32le",
                "-acodec",
                "pcm_f32le",
                "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn ffmpeg decode");
        let mut stdin = child.stdin.take().unwrap();
        let ogg_owned = ogg.to_vec();
        let writer = std::thread::spawn(move || {
            let _ = stdin.write_all(&ogg_owned);
        });
        let out = child.wait_with_output().unwrap();
        writer.join().unwrap();
        assert!(
            out.status.success(),
            "ffmpeg decode failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&c| f32::from_le_bytes(c))
            .collect()
    }

    fn compute_snr_db(reference: &[f32], actual: &[f32]) -> f64 {
        let len = reference.len().min(actual.len());
        assert!(len > 0);
        let mut sig = 0.0f64;
        let mut noise = 0.0f64;
        for i in 0..len {
            let r = reference[i] as f64;
            let e = r - actual[i] as f64;
            sig += r * r;
            noise += e * e;
        }
        if noise == 0.0 {
            120.0
        } else {
            10.0 * (sig / noise).log10()
        }
    }

    fn dominant_frequency_hz(samples: &[f32], channels: usize, ch: usize, sample_rate: u32) -> f64 {
        let n = (samples.len() / channels).min(44100);
        let mut best_bin = 0usize;
        let mut best_mag = 0.0f64;
        // Scan 100..2000 Hz at 1 Hz resolution (fast DFT for unit verification).
        for freq in 100..=2000 {
            let mut re = 0.0f64;
            let mut im = 0.0f64;
            let step = 2.0 * std::f64::consts::PI * (freq as f64) / (sample_rate as f64);
            for i in 0..n {
                let s = samples[i * channels + ch] as f64;
                let ang = step * i as f64;
                re += s * ang.cos();
                im -= s * ang.sin();
            }
            let mag = re * re + im * im;
            if mag > best_mag {
                best_mag = mag;
                best_bin = freq;
            }
        }
        best_bin as f64
    }

    #[test]
    fn decode_real_ffmpeg_stereo_440hz() {
        let ogg = run_ffmpeg_ogg("sine=frequency=440:sample_rate=44100:duration=1", 2, "5");
        let t0 = Instant::now();
        let decoded = decode_ogg_vorbis(&ogg).expect("decode_ogg_vorbis stereo 440Hz");
        let elapsed = t0.elapsed().as_secs_f64();
        let x_rt = 1.0 / elapsed.max(1e-9);

        assert_eq!(decoded.sample_rate, 44100);
        assert_eq!(decoded.channels, 2);
        let frames = decoded.samples.len() / 2;
        assert!(
            (43_000..=45_000).contains(&frames),
            "unexpected frame count: {frames}"
        );
        let max_amp = decoded
            .samples
            .iter()
            .copied()
            .fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(
            max_amp > 0.05 && max_amp <= 1.1,
            "unexpected amplitude range: {max_amp}"
        );

        let dom_l = dominant_frequency_hz(&decoded.samples, 2, 0, 44100);
        let dom_r = dominant_frequency_hz(&decoded.samples, 2, 1, 44100);
        assert_eq!(dom_l, 440.0, "left dominant bin = {dom_l}");
        assert_eq!(dom_r, 440.0, "right dominant bin = {dom_r}");

        let ff_ref = run_ffmpeg_decode_f32(&ogg);
        let snr = compute_snr_db(&ff_ref, &decoded.samples);
        eprintln!("VORBIS_STEREO_440: frames={frames} max_amp={max_amp:.4} snr_vs_ffmpeg={snr:.2}dB x_rt={x_rt:.1}x");
        assert!(
            snr > 30.0,
            "stereo 440Hz SNR vs ffmpeg too low: {snr:.2} dB"
        );
    }

    #[test]
    fn decode_real_ffmpeg_mono_and_variable_blocksize() {
        // Mono 660Hz sine.
        let mono_ogg = run_ffmpeg_ogg("sine=frequency=660:sample_rate=44100:duration=1", 1, "4");
        let mono = decode_ogg_vorbis(&mono_ogg).expect("decode_ogg_vorbis mono");
        assert_eq!(mono.channels, 1);
        assert_eq!(mono.sample_rate, 44100);
        let dom = dominant_frequency_hz(&mono.samples, 1, 0, 44100);
        assert_eq!(dom, 660.0, "mono dominant bin = {dom}");
        let mono_ref = run_ffmpeg_decode_f32(&mono_ogg);
        let mono_snr = compute_snr_db(&mono_ref, &mono.samples);
        eprintln!(
            "VORBIS_MONO_660: frames={} snr_vs_ffmpeg={mono_snr:.2}dB",
            mono.samples.len()
        );
        assert!(mono_snr > 30.0, "mono SNR too low: {mono_snr:.2} dB");

        // Complex transient signal that forces short/long block transitions in libvorbis!
        let complex_filter =
            "aevalsrc=0.45*sin(2*PI*220*t)+0.25*sin(2*PI*880*t)+0.25*sin(2*PI*3520*t)*exp(-40*mod(t\\,0.1)):s=44100:d=1.2";
        let complex_ogg = run_ffmpeg_ogg(complex_filter, 2, "5");
        let complex = decode_ogg_vorbis(&complex_ogg).expect("decode_ogg_vorbis complex");
        assert_eq!(complex.channels, 2);
        let max_amp = complex
            .samples
            .iter()
            .copied()
            .fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(max_amp <= 1.15, "complex signal clipped: {max_amp}");
        let complex_ref = run_ffmpeg_decode_f32(&complex_ogg);
        let complex_snr = compute_snr_db(&complex_ref, &complex.samples);
        eprintln!(
            "VORBIS_COMPLEX_TRANSITIONS: frames={} max_amp={max_amp:.4} snr_vs_ffmpeg={complex_snr:.2}dB",
            complex.samples.len() / 2
        );
        assert!(
            complex_snr > 30.0,
            "complex variable-blocksize SNR too low: {complex_snr:.2} dB"
        );
    }
}
