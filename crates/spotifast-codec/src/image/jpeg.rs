//! JPEG (ITU-T T.81) decoder.
//!
//! Supports baseline (SOF0), extended sequential (SOF1) and progressive
//! (SOF2) frames with 8-bit precision, grayscale / 4:4:4 / 4:2:2 / 4:2:0
//! sampling, restart intervals (DRI) and 0xFF00 byte stuffing.

use super::{RgbaImage, MAX_DIMENSION};
use crate::CodecError;

/// Zigzag scan order: `ZIGZAG[k]` maps the k-th coefficient to its natural
/// (row-major) position.
const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

/// Upper bound on coefficient storage for a single image.
const MAX_COEFFICIENT_BYTES: usize = 256 * 1024 * 1024;

fn image_error(message: impl Into<String>) -> CodecError {
    CodecError::Image(message.into())
}

/// MSB-first bit reader over entropy-coded JPEG data with 0xFF00 stuffing.
struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u64,
    bits: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8], pos: usize) -> Self {
        Self {
            data,
            pos,
            buf: 0,
            bits: 0,
        }
    }

    /// Returns the next entropy byte, unstuffing 0xFF00. Returns `None` when a
    /// marker is reached (without consuming it) or the data is exhausted.
    fn next_byte(&mut self) -> Option<u8> {
        let byte = *self.data.get(self.pos)?;
        if byte == 0xFF {
            let following = *self.data.get(self.pos + 1)?;
            if following == 0x00 {
                self.pos += 2;
                return Some(0xFF);
            }
            return None;
        }
        self.pos += 1;
        Some(byte)
    }

    fn fill(&mut self) {
        while self.bits <= 56 {
            match self.next_byte() {
                Some(byte) => {
                    self.buf = (self.buf << 8) | u64::from(byte);
                    self.bits += 8;
                }
                None => break,
            }
        }
    }

    fn peek_bits(&mut self, n: u32) -> u32 {
        if n == 0 {
            return 0;
        }
        if self.bits < n {
            self.fill();
        }
        let mask = (1u64 << n) - 1;
        if self.bits < n {
            // Past the end of entropy data: pad with zero bits.
            return ((self.buf << (n - self.bits)) & mask) as u32;
        }
        ((self.buf >> (self.bits - n)) & mask) as u32
    }

    fn drop_bits(&mut self, n: u32) {
        self.bits = self.bits.saturating_sub(n);
    }

    fn read_bits(&mut self, n: u32) -> u32 {
        let value = self.peek_bits(n);
        self.drop_bits(n);
        value
    }

    fn align(&mut self) {
        self.bits = 0;
        self.buf = 0;
    }

    fn read_restart(&mut self) -> Result<(), CodecError> {
        self.align();
        if self.data.get(self.pos) != Some(&0xFF) {
            return Err(image_error("expected restart marker in JPEG data"));
        }
        let mut p = self.pos + 1;
        while self.data.get(p) == Some(&0xFF) {
            p += 1;
        }
        match self.data.get(p) {
            Some(&marker) if (0xD0..=0xD7).contains(&marker) => {
                self.pos = p + 1;
                Ok(())
            }
            _ => Err(image_error("invalid JPEG restart marker")),
        }
    }
}

/// Canonical JPEG Huffman table with a flat fast-lookup table.
#[derive(Clone)]
struct HuffmanTable {
    /// `(code_length << 8) | symbol`; 0 marks an invalid prefix.
    table: Vec<u16>,
    max_len: u8,
}

impl HuffmanTable {
    fn build(counts: &[u8; 16], symbols: &[u8]) -> Result<Self, CodecError> {
        let mut code = 0u32;
        let mut entries: Vec<(u16, u8, u8)> = Vec::with_capacity(symbols.len());
        let mut index = 0usize;
        for (len_index, &count) in counts.iter().enumerate() {
            let len = len_index as u32 + 1;
            for _ in 0..count {
                let symbol = *symbols.get(index).ok_or_else(|| {
                    image_error("JPEG Huffman table has fewer symbols than counts")
                })?;
                if code >= (1 << len) {
                    return Err(image_error("over-subscribed JPEG Huffman table"));
                }
                entries.push((code as u16, len as u8, symbol));
                index += 1;
                code += 1;
            }
            code <<= 1;
        }
        if index != symbols.len() {
            return Err(image_error("JPEG Huffman table has extra symbols"));
        }
        let max_len = entries.iter().map(|&(_, len, _)| len).max().unwrap_or(0);
        let mut table = vec![0u16; 1usize << max_len];
        for (code, len, symbol) in entries {
            let shift = u32::from(max_len - len);
            let start = usize::from(code) << shift;
            let end = start + (1usize << shift);
            table[start..end].fill((u16::from(len) << 8) | u16::from(symbol));
        }
        Ok(Self { table, max_len })
    }

    fn decode(&self, reader: &mut BitReader<'_>) -> Result<u8, CodecError> {
        if self.max_len == 0 {
            return Err(image_error("empty JPEG Huffman table"));
        }
        let prefix = reader.peek_bits(u32::from(self.max_len)) as usize;
        let entry = self.table.get(prefix).copied().unwrap_or(0);
        if entry == 0 {
            return Err(image_error("invalid JPEG Huffman code"));
        }
        reader.drop_bits(u32::from(entry >> 8));
        Ok((entry & 0xff) as u8)
    }
}

struct Component {
    id: u8,
    h: usize,
    v: usize,
    quant: usize,
    blocks_x: usize,
    blocks_y: usize,
    coefs: Vec<i16>,
}

struct Decoder<'a> {
    data: &'a [u8],
    pos: usize,
    width: usize,
    height: usize,
    components: Vec<Component>,
    max_h: usize,
    max_v: usize,
    quant: [[u16; 64]; 4],
    dc_tables: [Option<HuffmanTable>; 4],
    ac_tables: [Option<HuffmanTable>; 4],
    restart_interval: usize,
    progressive: bool,
    adobe_transform: Option<u8>,
}

impl<'a> Decoder<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            width: 0,
            height: 0,
            components: Vec::new(),
            max_h: 1,
            max_v: 1,
            quant: [[0; 64]; 4],
            dc_tables: [None, None, None, None],
            ac_tables: [None, None, None, None],
            restart_interval: 0,
            progressive: false,
            adobe_transform: None,
        }
    }

    fn decode(mut self) -> Result<RgbaImage, CodecError> {
        if self.read_marker()? != 0xD8 {
            return Err(image_error("missing JPEG SOI marker"));
        }
        loop {
            let marker = self.read_marker()?;
            match marker {
                0xD9 => break,
                0xC0..=0xC2 => self.parse_frame(marker == 0xC2)?,
                0xC4 => self.parse_huffman()?,
                0xDB => self.parse_quantization()?,
                0xDD => {
                    let segment = self.segment()?;
                    if segment.len() < 2 {
                        return Err(image_error("truncated JPEG DRI segment"));
                    }
                    self.restart_interval =
                        usize::from(u16::from_be_bytes([segment[0], segment[1]]));
                }
                0xDA => self.parse_scan()?,
                0xEE => {
                    let segment = self.segment()?;
                    if segment.len() >= 12 && &segment[..5] == b"Adobe" {
                        self.adobe_transform = Some(segment[11]);
                    }
                }
                0xE0..=0xEF | 0xFE | 0xCC | 0xDC => {
                    self.segment()?;
                }
                0x01 | 0xD0..=0xD8 => {}
                _ => {
                    return Err(image_error(format!(
                        "unsupported JPEG marker 0x{marker:02X}"
                    )))
                }
            }
        }
        if self.components.is_empty() {
            return Err(image_error("JPEG has no frame header"));
        }
        self.reconstruct()
    }

    fn read_marker(&mut self) -> Result<u8, CodecError> {
        while self.pos < self.data.len() && self.data[self.pos] != 0xFF {
            self.pos += 1;
        }
        if self.pos >= self.data.len() {
            return Err(image_error("unexpected end of JPEG stream"));
        }
        while self.pos < self.data.len() && self.data[self.pos] == 0xFF {
            self.pos += 1;
        }
        let marker = *self
            .data
            .get(self.pos)
            .ok_or_else(|| image_error("unexpected end of JPEG stream"))?;
        self.pos += 1;
        Ok(marker)
    }

    fn segment(&mut self) -> Result<&'a [u8], CodecError> {
        if self.data.len() - self.pos < 2 {
            return Err(image_error("truncated JPEG segment"));
        }
        let len = usize::from(u16::from_be_bytes([
            self.data[self.pos],
            self.data[self.pos + 1],
        ]));
        if len < 2 || self.data.len() - self.pos < len {
            return Err(image_error("invalid JPEG segment length"));
        }
        let body = &self.data[self.pos + 2..self.pos + len];
        self.pos += len;
        Ok(body)
    }

    fn parse_quantization(&mut self) -> Result<(), CodecError> {
        let segment = self.segment()?;
        let mut i = 0;
        while i < segment.len() {
            let precision = segment[i] >> 4;
            let table_id = usize::from(segment[i] & 15);
            i += 1;
            if precision > 1 || table_id > 3 {
                return Err(image_error("invalid JPEG quantization table header"));
            }
            for slot in self.quant[table_id].iter_mut() {
                if precision == 0 {
                    let value = *segment
                        .get(i)
                        .ok_or_else(|| image_error("truncated JPEG quantization table"))?;
                    *slot = u16::from(value);
                    i += 1;
                } else {
                    let bytes = segment
                        .get(i..i + 2)
                        .ok_or_else(|| image_error("truncated JPEG quantization table"))?;
                    *slot = u16::from_be_bytes([bytes[0], bytes[1]]);
                    i += 2;
                }
            }
        }
        Ok(())
    }

    fn parse_huffman(&mut self) -> Result<(), CodecError> {
        let segment = self.segment()?;
        let mut i = 0;
        while i < segment.len() {
            let class = segment[i] >> 4;
            let table_id = usize::from(segment[i] & 15);
            i += 1;
            if class > 1 || table_id > 3 {
                return Err(image_error("invalid JPEG Huffman table header"));
            }
            let counts: [u8; 16] = segment
                .get(i..i + 16)
                .ok_or_else(|| image_error("truncated JPEG Huffman table"))?
                .try_into()
                .map_err(|_| image_error("truncated JPEG Huffman table"))?;
            i += 16;
            let total: usize = counts.iter().map(|&c| usize::from(c)).sum();
            let symbols = segment
                .get(i..i + total)
                .ok_or_else(|| image_error("truncated JPEG Huffman symbols"))?;
            i += total;
            let table = HuffmanTable::build(&counts, symbols)?;
            if class == 0 {
                self.dc_tables[table_id] = Some(table);
            } else {
                self.ac_tables[table_id] = Some(table);
            }
        }
        Ok(())
    }

    fn parse_frame(&mut self, progressive: bool) -> Result<(), CodecError> {
        let segment = self.segment()?;
        if !self.components.is_empty() {
            return Err(image_error("duplicate JPEG frame header"));
        }
        if segment.len() < 6 {
            return Err(image_error("truncated JPEG frame header"));
        }
        if segment[0] != 8 {
            return Err(image_error(format!(
                "unsupported JPEG sample precision {}",
                segment[0]
            )));
        }
        let height = usize::from(u16::from_be_bytes([segment[1], segment[2]]));
        let width = usize::from(u16::from_be_bytes([segment[3], segment[4]]));
        let count = usize::from(segment[5]);
        if width == 0 || height == 0 {
            return Err(image_error("JPEG has zero dimensions"));
        }
        if width > MAX_DIMENSION as usize || height > MAX_DIMENSION as usize {
            return Err(CodecError::LimitExceeded(format!(
                "JPEG dimensions {width}x{height} exceed {MAX_DIMENSION}x{MAX_DIMENSION}"
            )));
        }
        if count != 1 && count != 3 {
            return Err(image_error(format!(
                "unsupported JPEG component count {count}"
            )));
        }
        if segment.len() < 6 + count * 3 {
            return Err(image_error("truncated JPEG frame header"));
        }
        let mut components = Vec::with_capacity(count);
        let mut max_h = 1usize;
        let mut max_v = 1usize;
        for i in 0..count {
            let id = segment[6 + i * 3];
            let sampling = segment[7 + i * 3];
            let h = usize::from(sampling >> 4);
            let v = usize::from(sampling & 15);
            if !(1..=4).contains(&h) || !(1..=4).contains(&v) {
                return Err(image_error("invalid JPEG sampling factors"));
            }
            let quant = usize::from(segment[8 + i * 3]);
            if quant > 3 {
                return Err(image_error("invalid JPEG quantization table id"));
            }
            max_h = max_h.max(h);
            max_v = max_v.max(v);
            components.push(Component {
                id,
                h,
                v,
                quant,
                blocks_x: 0,
                blocks_y: 0,
                coefs: Vec::new(),
            });
        }
        let mut total_bytes = 0usize;
        for component in &mut components {
            let component_width = (width * component.h).div_ceil(max_h);
            let component_height = (height * component.v).div_ceil(max_v);
            component.blocks_x = component_width.div_ceil(8);
            component.blocks_y = component_height.div_ceil(8);
            total_bytes += component.blocks_x * component.blocks_y * 64 * 2;
        }
        if total_bytes > MAX_COEFFICIENT_BYTES {
            return Err(CodecError::LimitExceeded(format!(
                "JPEG coefficient storage would exceed {MAX_COEFFICIENT_BYTES} bytes"
            )));
        }
        for component in &mut components {
            component.coefs = vec![0i16; component.blocks_x * component.blocks_y * 64];
        }
        self.width = width;
        self.height = height;
        self.components = components;
        self.max_h = max_h;
        self.max_v = max_v;
        self.progressive = progressive;
        Ok(())
    }

    fn parse_scan(&mut self) -> Result<(), CodecError> {
        let segment = self.segment()?;
        if self.components.is_empty() {
            return Err(image_error("JPEG scan before frame header"));
        }
        if segment.is_empty() {
            return Err(image_error("truncated JPEG scan header"));
        }
        let count = usize::from(segment[0]);
        if count == 0 || count > 4 {
            return Err(image_error("invalid JPEG scan component count"));
        }
        if segment.len() < 1 + count * 2 + 3 {
            return Err(image_error("truncated JPEG scan header"));
        }
        let mut scan = Vec::with_capacity(count);
        let mut dc_select = Vec::with_capacity(count);
        let mut ac_select = Vec::with_capacity(count);
        for i in 0..count {
            let id = segment[1 + i * 2];
            let tables = segment[2 + i * 2];
            let index = self
                .components
                .iter()
                .position(|c| c.id == id)
                .ok_or_else(|| {
                    image_error(format!("JPEG scan references unknown component {id}"))
                })?;
            if scan.contains(&index) {
                return Err(image_error("duplicate component in JPEG scan"));
            }
            scan.push(index);
            dc_select.push(usize::from(tables >> 4));
            ac_select.push(usize::from(tables & 15));
        }
        let ss = usize::from(segment[1 + count * 2]);
        let se = usize::from(segment[2 + count * 2]);
        let ah = usize::from(segment[3 + count * 2] >> 4);
        let al = usize::from(segment[3 + count * 2] & 15);
        if se > 63 || ss > se || ah > 13 || al > 13 {
            return Err(image_error("invalid JPEG scan parameters"));
        }
        if !self.progressive && (ss != 0 || se != 63 || ah != 0 || al != 0) {
            return Err(image_error("invalid spectral selection in sequential JPEG"));
        }
        if self.progressive && ss != 0 && count != 1 {
            return Err(image_error(
                "progressive AC scans must contain exactly one component",
            ));
        }
        self.decode_scan(&scan, &dc_select, &ac_select, ss, se, ah, al)
    }

    #[allow(clippy::too_many_arguments)]
    fn decode_scan(
        &mut self,
        scan: &[usize],
        dc_select: &[usize],
        ac_select: &[usize],
        ss: usize,
        se: usize,
        ah: usize,
        al: usize,
    ) -> Result<(), CodecError> {
        let mut reader = BitReader::new(self.data, self.pos);
        let mut dc_prediction = [0i32; 4];
        let mut eob_run = 0u32;
        let interleaved = scan.len() > 1;
        let (mcu_count, mcus_x) = if interleaved {
            let mcus_x = self.width.div_ceil(8 * self.max_h);
            let mcus_y = self.height.div_ceil(8 * self.max_v);
            (mcus_x * mcus_y, mcus_x)
        } else {
            let component = &self.components[scan[0]];
            (component.blocks_x * component.blocks_y, component.blocks_x)
        };
        let mut scratch = [0i16; 64];

        for mcu in 0..mcu_count {
            if self.restart_interval > 0 && mcu > 0 && mcu % self.restart_interval == 0 {
                reader.read_restart()?;
                dc_prediction = [0; 4];
                eob_run = 0;
            }
            if interleaved {
                let mcu_y = mcu / mcus_x;
                let mcu_x = mcu % mcus_x;
                for (scan_index, &component_index) in scan.iter().enumerate() {
                    let h = self.components[component_index].h;
                    let v = self.components[component_index].v;
                    let blocks_x = self.components[component_index].blocks_x;
                    let blocks_y = self.components[component_index].blocks_y;
                    for by in 0..v {
                        for bx in 0..h {
                            let block_x = mcu_x * h + bx;
                            let block_y = mcu_y * v + by;
                            let dc_table = self.dc_tables[dc_select[scan_index]].as_ref();
                            let ac_table = self.ac_tables[ac_select[scan_index]].as_ref();
                            let prediction = &mut dc_prediction[component_index.min(3)];
                            if block_x < blocks_x && block_y < blocks_y {
                                let offset = (block_y * blocks_x + block_x) * 64;
                                let block = &mut self.components[component_index].coefs
                                    [offset..offset + 64];
                                decode_block(
                                    &mut reader,
                                    block,
                                    dc_table,
                                    ac_table,
                                    prediction,
                                    ss,
                                    se,
                                    ah,
                                    al,
                                    &mut eob_run,
                                    self.progressive,
                                )?;
                            } else {
                                decode_block(
                                    &mut reader,
                                    &mut scratch,
                                    dc_table,
                                    ac_table,
                                    prediction,
                                    ss,
                                    se,
                                    ah,
                                    al,
                                    &mut eob_run,
                                    self.progressive,
                                )?;
                            }
                        }
                    }
                }
            } else {
                let component_index = scan[0];
                let block_x = mcu % mcus_x;
                let block_y = mcu / mcus_x;
                let dc_table = self.dc_tables[dc_select[0]].as_ref();
                let ac_table = self.ac_tables[ac_select[0]].as_ref();
                let prediction = &mut dc_prediction[component_index.min(3)];
                let offset = (block_y * self.components[component_index].blocks_x + block_x) * 64;
                let block = &mut self.components[component_index].coefs[offset..offset + 64];
                decode_block(
                    &mut reader,
                    block,
                    dc_table,
                    ac_table,
                    prediction,
                    ss,
                    se,
                    ah,
                    al,
                    &mut eob_run,
                    self.progressive,
                )?;
            }
        }
        self.pos = reader.pos;
        Ok(())
    }

    fn reconstruct(&self) -> Result<RgbaImage, CodecError> {
        let matrix = cosine_matrix();
        let mut planes: Vec<(Vec<u8>, usize, usize)> = Vec::with_capacity(self.components.len());
        for component in &self.components {
            let plane_width = component.blocks_x * 8;
            let plane_height = component.blocks_y * 8;
            let mut plane = vec![0u8; plane_width * plane_height];
            let quant = &self.quant[component.quant];
            for by in 0..component.blocks_y {
                for bx in 0..component.blocks_x {
                    let offset = (by * component.blocks_x + bx) * 64;
                    let block = &component.coefs[offset..offset + 64];
                    let mut dequantized = [0f32; 64];
                    for k in 0..64 {
                        let natural = ZIGZAG[k];
                        dequantized[natural] = f32::from(block[natural]) * f32::from(quant[k]);
                    }
                    let mut samples = [0u8; 64];
                    idct_8x8(&dequantized, &matrix, &mut samples);
                    for y in 0..8 {
                        for x in 0..8 {
                            plane[(by * 8 + y) * plane_width + bx * 8 + x] = samples[y * 8 + x];
                        }
                    }
                }
            }
            planes.push((plane, plane_width, plane_height));
        }

        let ids: Vec<u8> = self.components.iter().map(|c| c.id).collect();
        let rgb = self.adobe_transform == Some(0) || (ids.len() == 3 && ids.as_slice() == b"RGB");
        let mut image = RgbaImage::new(self.width as u32, self.height as u32);
        for y in 0..self.height {
            for x in 0..self.width {
                let rgba = if planes.len() == 1 {
                    let value = sample_plane(&planes[0], x, y, self.width, self.height);
                    [value, value, value, 255]
                } else {
                    let luma = sample_plane(&planes[0], x, y, self.width, self.height);
                    let cb = sample_plane(&planes[1], x, y, self.width, self.height);
                    let cr = sample_plane(&planes[2], x, y, self.width, self.height);
                    if rgb {
                        [luma, cb, cr, 255]
                    } else {
                        ycbcr_to_rgba(luma, cb, cr)
                    }
                };
                let offset = (y * self.width + x) * 4;
                image.pixels[offset..offset + 4].copy_from_slice(&rgba);
            }
        }
        Ok(image)
    }
}

/// Decodes a JPEG image into RGBA8.
pub fn decode_jpeg(data: &[u8]) -> Result<RgbaImage, CodecError> {
    Decoder::new(data).decode()
}

#[allow(clippy::too_many_arguments)]
fn decode_block(
    reader: &mut BitReader<'_>,
    block: &mut [i16],
    dc_table: Option<&HuffmanTable>,
    ac_table: Option<&HuffmanTable>,
    dc_prediction: &mut i32,
    ss: usize,
    se: usize,
    ah: usize,
    al: usize,
    eob_run: &mut u32,
    progressive: bool,
) -> Result<(), CodecError> {
    if ah == 0 {
        if ss == 0 {
            let table = dc_table.ok_or_else(|| image_error("JPEG missing DC Huffman table"))?;
            let category = u32::from(table.decode(reader)?);
            if category > 11 {
                return Err(image_error("invalid JPEG DC category"));
            }
            let difference = extend(reader.read_bits(category), category);
            *dc_prediction += difference;
            block[0] = (*dc_prediction << al) as i16;
        }
        if se > 0 {
            let table = ac_table.ok_or_else(|| image_error("JPEG missing AC Huffman table"))?;
            decode_ac_first(reader, block, table, ss, se, al, eob_run, progressive)?;
        }
    } else if ss == 0 {
        if reader.read_bits(1) != 0 {
            block[0] |= 1i16 << al;
        }
    } else {
        let table = ac_table.ok_or_else(|| image_error("JPEG missing AC Huffman table"))?;
        decode_ac_refine(reader, block, table, ss, se, al, eob_run)?;
    }
    Ok(())
}

fn extend(value: u32, bits: u32) -> i32 {
    if bits == 0 {
        return 0;
    }
    let threshold = 1i32 << (bits - 1);
    let value = value as i32;
    if value < threshold {
        value - ((1 << bits) - 1)
    } else {
        value
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_ac_first(
    reader: &mut BitReader<'_>,
    block: &mut [i16],
    table: &HuffmanTable,
    ss: usize,
    se: usize,
    al: usize,
    eob_run: &mut u32,
    progressive: bool,
) -> Result<(), CodecError> {
    if progressive && *eob_run > 0 {
        *eob_run -= 1;
        return Ok(());
    }
    // In sequential scans ss == 0, but the AC loop always starts after the
    // DC coefficient.
    let mut k = ss.max(1);
    while k <= se {
        let rs = table.decode(reader)?;
        let run = usize::from(rs >> 4);
        let size = u32::from(rs & 15);
        if size == 0 {
            if run < 15 {
                if progressive {
                    *eob_run = (1u32 << run) - 1;
                    if run > 0 {
                        *eob_run += reader.read_bits(run as u32);
                    }
                }
                break;
            }
            k += 16;
        } else {
            k += run;
            if k > se {
                return Err(image_error("JPEG AC coefficient outside spectral band"));
            }
            let value = extend(reader.read_bits(size), size);
            block[ZIGZAG[k]] = (value << al) as i16;
            k += 1;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn decode_ac_refine(
    reader: &mut BitReader<'_>,
    block: &mut [i16],
    table: &HuffmanTable,
    ss: usize,
    se: usize,
    al: usize,
    eob_run: &mut u32,
) -> Result<(), CodecError> {
    let p1 = 1i16 << al;
    let m1 = -1i16 << al;
    let mut k = ss;

    if *eob_run > 0 {
        *eob_run -= 1;
    } else {
        while k <= se {
            let rs = table.decode(reader)?;
            let mut run = usize::from(rs >> 4);
            let size = rs & 15;
            if size == 0 {
                if run < 15 {
                    *eob_run = (1u32 << run) - 1;
                    if run > 0 {
                        *eob_run += reader.read_bits(run as u32);
                    }
                    break;
                }
                let mut to_skip = 16;
                while k <= se && to_skip > 0 {
                    let index = ZIGZAG[k];
                    if block[index] != 0 {
                        refine_coefficient(reader, &mut block[index], p1, m1);
                    } else {
                        to_skip -= 1;
                    }
                    k += 1;
                }
                continue;
            }
            if size != 1 {
                return Err(image_error("invalid JPEG AC refinement symbol"));
            }
            let new_value = if reader.read_bits(1) != 0 { p1 } else { m1 };
            while k <= se {
                let index = ZIGZAG[k];
                if block[index] != 0 {
                    refine_coefficient(reader, &mut block[index], p1, m1);
                } else {
                    if run == 0 {
                        break;
                    }
                    run -= 1;
                }
                k += 1;
            }
            if k <= se {
                block[ZIGZAG[k]] = new_value;
                k += 1;
            }
        }
    }

    while k <= se {
        let index = ZIGZAG[k];
        if block[index] != 0 {
            refine_coefficient(reader, &mut block[index], p1, m1);
        }
        k += 1;
    }
    Ok(())
}

fn refine_coefficient(reader: &mut BitReader<'_>, coefficient: &mut i16, p1: i16, m1: i16) {
    if reader.read_bits(1) != 0 && (*coefficient & p1) == 0 {
        *coefficient += if *coefficient > 0 { p1 } else { m1 };
    }
}

fn sample_plane(
    plane: &(Vec<u8>, usize, usize),
    x: usize,
    y: usize,
    width: usize,
    height: usize,
) -> u8 {
    let (data, plane_width, plane_height) = plane;
    let (pw, ph) = (*plane_width, *plane_height);
    if pw == width && ph == height {
        return data[y * pw + x];
    }
    let sx = ((x as f32 + 0.5) * pw as f32 / width as f32 - 0.5).clamp(0.0, (pw - 1) as f32);
    let sy = ((y as f32 + 0.5) * ph as f32 / height as f32 - 0.5).clamp(0.0, (ph - 1) as f32);
    let x0 = sx.floor() as usize;
    let y0 = sy.floor() as usize;
    let x1 = (x0 + 1).min(pw - 1);
    let y1 = (y0 + 1).min(ph - 1);
    let wx = sx - x0 as f32;
    let wy = sy - y0 as f32;
    let p00 = f32::from(data[y0 * pw + x0]);
    let p10 = f32::from(data[y0 * pw + x1]);
    let p01 = f32::from(data[y1 * pw + x0]);
    let p11 = f32::from(data[y1 * pw + x1]);
    let top = p00 * (1.0 - wx) + p10 * wx;
    let bottom = p01 * (1.0 - wx) + p11 * wx;
    (top * (1.0 - wy) + bottom * wy).round() as u8
}

fn ycbcr_to_rgba(y: u8, cb: u8, cr: u8) -> [u8; 4] {
    let y = f32::from(y);
    let cb = f32::from(cb) - 128.0;
    let cr = f32::from(cr) - 128.0;
    let r = y + 1.402 * cr;
    let g = y - 0.344_136 * cb - 0.714_136 * cr;
    let b = y + 1.772 * cb;
    [clamp_u8(r), clamp_u8(g), clamp_u8(b), 255]
}

fn clamp_u8(value: f32) -> u8 {
    value.round().clamp(0.0, 255.0) as u8
}

fn cosine_matrix() -> [[f32; 8]; 8] {
    let mut matrix = [[0f32; 8]; 8];
    for (x, row) in matrix.iter_mut().enumerate() {
        for (u, value) in row.iter_mut().enumerate() {
            let scale = if u == 0 {
                std::f32::consts::FRAC_1_SQRT_2
            } else {
                1.0
            };
            let angle = ((2 * x + 1) as f32 * u as f32 * std::f32::consts::PI) / 16.0;
            *value = 0.5 * scale * angle.cos();
        }
    }
    matrix
}

fn idct_8x8(coefficients: &[f32; 64], matrix: &[[f32; 8]; 8], out: &mut [u8; 64]) {
    let mut temp = [0f32; 64];
    for v in 0..8 {
        for x in 0..8 {
            let mut sum = 0f32;
            for u in 0..8 {
                sum += matrix[x][u] * coefficients[v * 8 + u];
            }
            temp[v * 8 + x] = sum;
        }
    }
    for x in 0..8 {
        for y in 0..8 {
            let mut sum = 0f32;
            for v in 0..8 {
                sum += matrix[y][v] * temp[v * 8 + x];
            }
            out[y * 8 + x] = (sum + 128.0).round().clamp(0.0, 255.0) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mean_abs_diff(a: &RgbaImage, b: &RgbaImage) -> f64 {
        assert_eq!((a.width, a.height), (b.width, b.height));
        let total: u64 = a
            .pixels
            .iter()
            .zip(&b.pixels)
            .map(|(&x, &y)| u64::from(x.abs_diff(y)))
            .sum();
        total as f64 / a.pixels.len() as f64
    }

    fn assert_opaque(img: &RgbaImage) {
        assert!(img.pixels.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
    }

    #[test]
    fn decodes_real_420_jpeg() {
        let data: &[u8] = include_bytes!("../../tests/fixtures/jpeg_420.jpg");
        let img = decode_jpeg(data).unwrap();
        assert_eq!((img.width, img.height), (64, 48));
        assert_opaque(&img);
        // A testsrc pattern is colorful: not every pixel may be identical.
        let first = [img.pixels[0], img.pixels[1], img.pixels[2], img.pixels[3]];
        assert!(img.pixels.as_chunks::<4>().0.iter().any(|p| *p != first));
    }

    #[test]
    fn decodes_real_444_and_422_jpegs() {
        let img_420 = decode_jpeg(include_bytes!("../../tests/fixtures/jpeg_420.jpg")).unwrap();
        for fixture in ["jpeg_444.jpg", "jpeg_422.jpg"] {
            let data: &[u8] = match fixture {
                "jpeg_444.jpg" => include_bytes!("../../tests/fixtures/jpeg_444.jpg"),
                _ => include_bytes!("../../tests/fixtures/jpeg_422.jpg"),
            };
            let img = decode_jpeg(data).unwrap();
            assert_eq!((img.width, img.height), (64, 48), "{fixture}");
            assert_opaque(&img);
            // Same source content, different chroma subsampling: close enough.
            let diff = mean_abs_diff(&img, &img_420);
            assert!(diff < 30.0, "{fixture}: mean abs diff {diff}");
        }
    }

    #[test]
    fn decodes_real_grayscale_jpeg() {
        let img = decode_jpeg(include_bytes!("../../tests/fixtures/jpeg_gray.jpg")).unwrap();
        assert_eq!((img.width, img.height), (64, 48));
        assert_opaque(&img);
        assert!(img
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| p[0] == p[1] && p[1] == p[2]));
    }

    #[test]
    fn decodes_solid_red() {
        let img = decode_jpeg(include_bytes!("../../tests/fixtures/jpeg_red_420.jpg")).unwrap();
        let [r, g, b, a] = img.pixel(16, 16).unwrap();
        assert!(r > 200, "r = {r}");
        assert!(g < 80, "g = {g}");
        assert!(b < 80, "b = {b}");
        assert_eq!(a, 255);
    }

    #[test]
    fn decodes_progressive_matching_baseline() {
        let progressive =
            decode_jpeg(include_bytes!("../../tests/fixtures/jpeg_progressive.jpg")).unwrap();
        let baseline = decode_jpeg(include_bytes!(
            "../../tests/fixtures/jpeg_progressive_baseline.jpg"
        ))
        .unwrap();
        assert_eq!((progressive.width, progressive.height), (64, 48));
        assert!(mean_abs_diff(&progressive, &baseline) < 2.0);
    }

    #[test]
    fn rejects_truncated_and_invalid() {
        let data: &[u8] = include_bytes!("../../tests/fixtures/jpeg_420.jpg");
        assert!(decode_jpeg(&data[..data.len() / 2]).is_err());
        assert!(decode_jpeg(&[]).is_err());
        assert!(decode_jpeg(&[0xFF, 0xD8, 0xFF]).is_err());
        // Not a JPEG at all.
        assert!(decode_jpeg(b"hello world").is_err());
    }

    #[test]
    fn rejects_oversized_dimensions() {
        let mut jpeg = vec![0xFF, 0xD8];
        // SOF0, length 11, precision 8, height 100, width 9000, 1 component.
        jpeg.extend_from_slice(&[
            0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x00, 0x64, 0x23, 0x28, 0x01, 0x01, 0x11, 0x00,
        ]);
        jpeg.extend_from_slice(&[0xFF, 0xD9]);
        assert!(matches!(
            decode_jpeg(&jpeg),
            Err(CodecError::LimitExceeded(_))
        ));
    }

    #[test]
    fn decodes_restart_markers() {
        // Same cjpeg encode with and without RST markers: pixels must match.
        let img = decode_jpeg(include_bytes!("../../tests/fixtures/jpeg_restart.jpg")).unwrap();
        let reference = decode_jpeg(include_bytes!(
            "../../tests/fixtures/jpeg_restart_baseline.jpg"
        ))
        .unwrap();
        assert_eq!((img.width, img.height), (64, 48));
        let diff = mean_abs_diff(&img, &reference);
        assert!(diff < 1.0, "mean abs diff {diff}");
    }

    #[test]
    fn decode_auto_dispatches() {
        let jpeg: &[u8] = include_bytes!("../../tests/fixtures/jpeg_420.jpg");
        let png: &[u8] = include_bytes!("../../tests/fixtures/png_rgba.png");
        assert!(super::super::decode_auto(jpeg).is_ok());
        assert!(super::super::decode_auto(png).is_ok());
        assert!(super::super::decode_auto(b"nope").is_err());
    }
}
