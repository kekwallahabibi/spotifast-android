//! PNG (ISO/IEC 15948) decoder and encoder.
//!
//! Decoding supports every standard color type (grayscale, RGB, indexed,
//! gray+alpha, RGBA), bit depths 1/2/4/8/16, the `tRNS` transparency chunk and
//! all five scanline filters. Encoding emits a valid RGBA8 PNG backed by the
//! crate's own zlib writer.

use super::{RgbaImage, MAX_DIMENSION};
use crate::deflate::{deflate_zlib_store, inflate_zlib};
use crate::CodecError;
use spotifast_crypto::crc32::crc32_ieee;

/// The 8-byte PNG file signature.
pub(crate) const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

#[derive(Debug, Clone, Copy)]
struct Header {
    width: u32,
    height: u32,
    bit_depth: u8,
    color_type: u8,
}

fn channels_for(color_type: u8) -> Option<usize> {
    match color_type {
        0 | 3 => Some(1),
        2 => Some(3),
        4 => Some(2),
        6 => Some(4),
        _ => None,
    }
}

fn parse_ihdr(body: &[u8]) -> Result<Header, CodecError> {
    if body.len() != 13 {
        return Err(CodecError::Image("PNG IHDR must be 13 bytes".into()));
    }
    let width = u32::from_be_bytes(
        body[0..4]
            .try_into()
            .map_err(|_| CodecError::Image("bad PNG width".into()))?,
    );
    let height = u32::from_be_bytes(
        body[4..8]
            .try_into()
            .map_err(|_| CodecError::Image("bad PNG height".into()))?,
    );
    let bit_depth = body[8];
    let color_type = body[9];
    let compression = body[10];
    let filter = body[11];
    let interlace = body[12];
    if width == 0 || height == 0 {
        return Err(CodecError::Image("PNG has zero dimensions".into()));
    }
    if width > MAX_DIMENSION || height > MAX_DIMENSION {
        return Err(CodecError::LimitExceeded(format!(
            "PNG dimensions {width}x{height} exceed {MAX_DIMENSION}x{MAX_DIMENSION}"
        )));
    }
    channels_for(color_type)
        .ok_or_else(|| CodecError::Image(format!("unsupported PNG color type {color_type}")))?;
    let depth_ok = match color_type {
        0 => matches!(bit_depth, 1 | 2 | 4 | 8 | 16),
        3 => matches!(bit_depth, 1 | 2 | 4 | 8),
        _ => matches!(bit_depth, 8 | 16),
    };
    if !depth_ok {
        return Err(CodecError::Image(format!(
            "invalid PNG bit depth {bit_depth} for color type {color_type}"
        )));
    }
    if compression != 0 {
        return Err(CodecError::Image(
            "unsupported PNG compression method".into(),
        ));
    }
    if filter != 0 {
        return Err(CodecError::Image("unsupported PNG filter method".into()));
    }
    if interlace != 0 {
        return Err(CodecError::Image(
            "interlaced (Adam7) PNG is not supported".into(),
        ));
    }
    Ok(Header {
        width,
        height,
        bit_depth,
        color_type,
    })
}

/// Decodes a PNG file into RGBA8.
pub fn decode_png(data: &[u8]) -> Result<RgbaImage, CodecError> {
    if !data.starts_with(&SIGNATURE) {
        return Err(CodecError::Image("not a PNG file".into()));
    }
    let mut pos = SIGNATURE.len();
    let mut header: Option<Header> = None;
    let mut palette: Vec<[u8; 3]> = Vec::new();
    let mut transparency: Option<Vec<u8>> = None;
    let mut idat: Vec<u8> = Vec::new();
    let mut seen_iend = false;

    while pos + 8 <= data.len() {
        let length = u32::from_be_bytes(
            data[pos..pos + 4]
                .try_into()
                .map_err(|_| CodecError::Image("bad PNG chunk length".into()))?,
        ) as usize;
        if pos + 12 + length > data.len() {
            return Err(CodecError::Image("truncated PNG chunk".into()));
        }
        let kind: [u8; 4] = data[pos + 4..pos + 8]
            .try_into()
            .map_err(|_| CodecError::Image("bad PNG chunk type".into()))?;
        let body = &data[pos + 8..pos + 8 + length];
        let expected_crc = u32::from_be_bytes(
            data[pos + 8 + length..pos + 12 + length]
                .try_into()
                .map_err(|_| CodecError::Image("bad PNG CRC".into()))?,
        );
        let actual_crc = crc32_ieee(&data[pos + 4..pos + 8 + length]);
        if actual_crc != expected_crc {
            return Err(CodecError::Image(format!(
                "PNG CRC mismatch in {} chunk",
                String::from_utf8_lossy(&kind)
            )));
        }
        if kind == *b"IHDR" {
            if header.is_some() {
                return Err(CodecError::Image("duplicate PNG IHDR".into()));
            }
            header = Some(parse_ihdr(body)?);
        } else if kind == *b"PLTE" {
            if length == 0 || !length.is_multiple_of(3) || length > 768 {
                return Err(CodecError::Image("invalid PNG palette".into()));
            }
            palette = body.as_chunks::<3>().0.to_vec();
        } else if kind == *b"tRNS" {
            transparency = Some(body.to_vec());
        } else if kind == *b"IDAT" {
            idat.extend_from_slice(body);
        } else if kind == *b"IEND" {
            seen_iend = true;
            break;
        } else if kind[0] & 0x20 == 0 {
            return Err(CodecError::Image(format!(
                "unknown critical PNG chunk {}",
                String::from_utf8_lossy(&kind)
            )));
        }
        pos += 12 + length;
    }

    let header = header.ok_or_else(|| CodecError::Image("PNG missing IHDR".into()))?;
    if !seen_iend {
        return Err(CodecError::Image("PNG missing IEND".into()));
    }
    if idat.is_empty() {
        return Err(CodecError::Image("PNG missing IDAT".into()));
    }
    if header.color_type == 3 && palette.is_empty() {
        return Err(CodecError::Image("indexed PNG missing PLTE".into()));
    }

    let channels = channels_for(header.color_type)
        .ok_or_else(|| CodecError::Image("unsupported PNG color type".into()))?;
    let bit_depth = header.bit_depth as usize;
    let width = header.width as usize;
    let height = header.height as usize;
    let bits_per_pixel = channels * bit_depth;
    let row_bytes = (width * bits_per_pixel).div_ceil(8);
    let bpp = bits_per_pixel.div_ceil(8).max(1);

    let raw = inflate_zlib(&idat)?;
    let expected = height
        .checked_mul(row_bytes + 1)
        .ok_or_else(|| CodecError::LimitExceeded("PNG image data too large".into()))?;
    if raw.len() < expected {
        return Err(CodecError::Image(format!(
            "PNG image data truncated: expected {expected} bytes, got {}",
            raw.len()
        )));
    }

    let mut filtered = vec![0u8; height * row_bytes];
    for y in 0..height {
        let filter_type = raw[y * (row_bytes + 1)];
        let src = &raw[y * (row_bytes + 1) + 1..][..row_bytes];
        let (previous_rows, current_row) = filtered.split_at_mut(y * row_bytes);
        let previous: &[u8] = if y > 0 {
            &previous_rows[(y - 1) * row_bytes..y * row_bytes]
        } else {
            &[]
        };
        let dst = &mut current_row[..row_bytes];
        unfilter_row(filter_type, src, previous, dst, bpp)?;
    }

    let mut image = RgbaImage::new(header.width, header.height);
    for y in 0..height {
        let row = &filtered[y * row_bytes..][..row_bytes];
        for x in 0..width {
            let rgba = match header.color_type {
                0 => {
                    let value = sample(row, x, bit_depth);
                    let gray = scale_to_u8(value, bit_depth);
                    let alpha = match &transparency {
                        Some(t) if t.len() >= 2 && u16::from_be_bytes([t[0], t[1]]) == value => 0,
                        _ => 255,
                    };
                    [gray, gray, gray, alpha]
                }
                2 => {
                    let r = sample(row, x * 3, bit_depth);
                    let g = sample(row, x * 3 + 1, bit_depth);
                    let b = sample(row, x * 3 + 2, bit_depth);
                    let alpha = match &transparency {
                        Some(t)
                            if t.len() >= 6
                                && u16::from_be_bytes([t[0], t[1]]) == r
                                && u16::from_be_bytes([t[2], t[3]]) == g
                                && u16::from_be_bytes([t[4], t[5]]) == b =>
                        {
                            0
                        }
                        _ => 255,
                    };
                    [
                        scale_to_u8(r, bit_depth),
                        scale_to_u8(g, bit_depth),
                        scale_to_u8(b, bit_depth),
                        alpha,
                    ]
                }
                3 => {
                    let index = sample(row, x, bit_depth) as usize;
                    let rgb = palette.get(index).ok_or_else(|| {
                        CodecError::Image("PNG palette index out of range".into())
                    })?;
                    let alpha = transparency
                        .as_ref()
                        .and_then(|t| t.get(index).copied())
                        .unwrap_or(255);
                    [rgb[0], rgb[1], rgb[2], alpha]
                }
                4 => {
                    let g = sample(row, x * 2, bit_depth);
                    let a = sample(row, x * 2 + 1, bit_depth);
                    let g = scale_to_u8(g, bit_depth);
                    [g, g, g, scale_to_u8(a, bit_depth)]
                }
                6 => {
                    let r = scale_to_u8(sample(row, x * 4, bit_depth), bit_depth);
                    let g = scale_to_u8(sample(row, x * 4 + 1, bit_depth), bit_depth);
                    let b = scale_to_u8(sample(row, x * 4 + 2, bit_depth), bit_depth);
                    let a = scale_to_u8(sample(row, x * 4 + 3, bit_depth), bit_depth);
                    [r, g, b, a]
                }
                _ => unreachable!("color type validated in IHDR"),
            };
            let offset = (y * width + x) * 4;
            image.pixels[offset..offset + 4].copy_from_slice(&rgba);
        }
    }
    Ok(image)
}

fn unfilter_row(
    filter_type: u8,
    src: &[u8],
    previous: &[u8],
    dst: &mut [u8],
    bpp: usize,
) -> Result<(), CodecError> {
    match filter_type {
        0 => dst.copy_from_slice(src),
        1 => {
            for i in 0..src.len() {
                let left = if i >= bpp { dst[i - bpp] } else { 0 };
                dst[i] = src[i].wrapping_add(left);
            }
        }
        2 => {
            for i in 0..src.len() {
                let up = previous.get(i).copied().unwrap_or(0);
                dst[i] = src[i].wrapping_add(up);
            }
        }
        3 => {
            for i in 0..src.len() {
                let left = if i >= bpp { dst[i - bpp] } else { 0 };
                let up = previous.get(i).copied().unwrap_or(0);
                let average = ((u16::from(left) + u16::from(up)) / 2) as u8;
                dst[i] = src[i].wrapping_add(average);
            }
        }
        4 => {
            for i in 0..src.len() {
                let left = if i >= bpp { dst[i - bpp] } else { 0 };
                let up = previous.get(i).copied().unwrap_or(0);
                let up_left = if i >= bpp {
                    previous.get(i - bpp).copied().unwrap_or(0)
                } else {
                    0
                };
                dst[i] = src[i].wrapping_add(paeth_predictor(left, up, up_left));
            }
        }
        _ => {
            return Err(CodecError::Image(format!(
                "invalid PNG filter type {filter_type}"
            )))
        }
    }
    Ok(())
}

fn paeth_predictor(a: u8, b: u8, c: u8) -> u8 {
    let p = i32::from(a) + i32::from(b) - i32::from(c);
    let pa = (p - i32::from(a)).abs();
    let pb = (p - i32::from(b)).abs();
    let pc = (p - i32::from(c)).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

fn sample(row: &[u8], index: usize, bit_depth: usize) -> u16 {
    match bit_depth {
        8 => u16::from(row[index]),
        16 => u16::from_be_bytes([row[index * 2], row[index * 2 + 1]]),
        depth => {
            let bit = index * depth;
            let byte = row[bit / 8];
            let shift = 8 - depth - bit % 8;
            u16::from((byte >> shift) & ((1u8 << depth) - 1))
        }
    }
}

fn scale_to_u8(value: u16, bit_depth: usize) -> u8 {
    match bit_depth {
        16 => (value >> 8) as u8,
        8 => value as u8,
        depth => {
            let max = (1u32 << depth) - 1;
            ((u32::from(value) * 255 + max / 2) / max) as u8
        }
    }
}

/// Encodes an RGBA8 image as a PNG file.
pub fn encode_png(img: &RgbaImage) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&SIGNATURE);

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&img.width.to_be_bytes());
    ihdr.extend_from_slice(&img.height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA, no interlace
    write_chunk(&mut out, b"IHDR", &ihdr);

    let row = img.width as usize * 4;
    let mut raw = Vec::with_capacity(img.height as usize * (row + 1));
    for y in 0..img.height as usize {
        raw.push(0); // filter: None
        let start = y * row;
        let end = (start + row).min(img.pixels.len());
        raw.extend_from_slice(&img.pixels[start..end]);
        raw.resize(raw.len() + row - (end - start), 0);
    }
    write_chunk(&mut out, b"IDAT", &deflate_zlib_store(&raw));
    write_chunk(&mut out, b"IEND", &[]);
    out
}

fn write_chunk(out: &mut Vec<u8>, kind: &[u8; 4], body: &[u8]) {
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    let crc_start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    let crc = crc32_ieee(&out[crc_start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        write_chunk(&mut out, kind, body);
        out
    }

    /// Builds a PNG with one filter type per row and caller-provided raw rows.
    #[allow(clippy::too_many_arguments)]
    fn build_png(
        width: u32,
        height: u32,
        color_type: u8,
        bit_depth: u8,
        rows: &[Vec<u8>],
        filters: &[u8],
        palette: Option<&[[u8; 3]]>,
        trns: Option<&[u8]>,
    ) -> Vec<u8> {
        let channels = channels_for(color_type).unwrap();
        let row_bytes = (width as usize * channels * bit_depth as usize).div_ceil(8);
        let bpp = (channels * bit_depth as usize).div_ceil(8).max(1);
        let mut raw = Vec::new();
        let mut prev = vec![0u8; row_bytes];
        for y in 0..height as usize {
            let filter = filters[y % filters.len()];
            raw.push(filter);
            let row = &rows[y];
            for i in 0..row_bytes {
                let left = if i >= bpp { row[i - bpp] } else { 0 };
                let up = prev[i];
                let up_left = if i >= bpp { prev[i - bpp] } else { 0 };
                let predicted = match filter {
                    0 => 0,
                    1 => left,
                    2 => up,
                    3 => ((u16::from(left) + u16::from(up)) / 2) as u8,
                    4 => paeth_predictor(left, up, up_left),
                    _ => panic!("bad filter"),
                };
                raw.push(row[i].wrapping_sub(predicted));
            }
            prev = row.clone();
        }

        let mut out = Vec::new();
        out.extend_from_slice(&SIGNATURE);
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[bit_depth, color_type, 0, 0, 0]);
        out.extend_from_slice(&chunk(b"IHDR", &ihdr));
        if let Some(pal) = palette {
            let flat: Vec<u8> = pal.iter().flatten().copied().collect();
            out.extend_from_slice(&chunk(b"PLTE", &flat));
        }
        if let Some(t) = trns {
            out.extend_from_slice(&chunk(b"tRNS", t));
        }
        out.extend_from_slice(&chunk(b"IDAT", &deflate_zlib_store(&raw)));
        out.extend_from_slice(&chunk(b"IEND", &[]));
        out
    }

    fn expected_rgb(rows: &[Vec<u8>], width: usize, height: usize) -> RgbaImage {
        let mut img = RgbaImage::new(width as u32, height as u32);
        for (y, row) in rows.iter().enumerate().take(height) {
            for x in 0..width {
                let i = x * 3;
                let o = (y * width + x) * 4;
                img.pixels[o..o + 4].copy_from_slice(&[row[i], row[i + 1], row[i + 2], 255]);
            }
        }
        img
    }

    #[test]
    fn encode_decode_roundtrip() {
        let mut img = RgbaImage::new(13, 7);
        for (i, byte) in img.pixels.iter_mut().enumerate() {
            *byte = (i * 29 % 256) as u8;
        }
        let png = encode_png(&img);
        assert!(png.starts_with(&SIGNATURE));
        assert_eq!(decode_png(&png).unwrap(), img);
    }

    #[test]
    fn decodes_every_filter_type() {
        let width = 11;
        let height = 5;
        let rows: Vec<Vec<u8>> = (0..height)
            .map(|y| {
                (0..width * 3)
                    .map(|i| ((y * 37 + i * 11 + 3) % 256) as u8)
                    .collect()
            })
            .collect();
        for filter in 0..=4u8 {
            let png = build_png(
                width as u32,
                height as u32,
                2,
                8,
                &rows,
                &[filter],
                None,
                None,
            );
            let decoded = decode_png(&png).unwrap();
            assert_eq!(
                decoded,
                expected_rgb(&rows, width, height),
                "filter {filter}"
            );
        }
    }

    #[test]
    fn decodes_mixed_filters() {
        let width = 9;
        let height = 10;
        let rows: Vec<Vec<u8>> = (0..height)
            .map(|y| {
                (0..width * 3)
                    .map(|i| ((y * 91 + i * 7) % 256) as u8)
                    .collect()
            })
            .collect();
        let png = build_png(
            width as u32,
            height as u32,
            2,
            8,
            &rows,
            &[0, 1, 2, 3, 4],
            None,
            None,
        );
        assert_eq!(
            decode_png(&png).unwrap(),
            expected_rgb(&rows, width, height)
        );
    }

    #[test]
    fn decodes_indexed_with_trns() {
        let palette = [[255u8, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 0]];
        // 8-bit indices, 4 pixels wide, 2 rows.
        let rows = vec![vec![0u8, 1, 2, 3], vec![3u8, 2, 1, 0]];
        let trns = [10u8, 255, 128, 0];
        let png = build_png(4, 2, 3, 8, &rows, &[0], Some(&palette), Some(&trns));
        let img = decode_png(&png).unwrap();
        assert_eq!(img.pixel(0, 0), Some([255, 0, 0, 10]));
        assert_eq!(img.pixel(1, 0), Some([0, 255, 0, 255]));
        assert_eq!(img.pixel(2, 0), Some([0, 0, 255, 128]));
        assert_eq!(img.pixel(3, 0), Some([255, 255, 0, 0]));
        assert_eq!(img.pixel(0, 1), Some([255, 255, 0, 0]));
    }

    #[test]
    fn decodes_indexed_sub_byte_depth() {
        // 2-bit indices: 4 pixels per byte, palette of 4 colors.
        let palette = [[0u8, 0, 0], [85, 85, 85], [170, 170, 170], [255, 255, 255]];
        // indices 0,1,2,3 packed as 0b00_01_10_11 = 0x1B
        let rows = vec![vec![0x1bu8]];
        let png = build_png(4, 1, 3, 2, &rows, &[0], Some(&palette), None);
        let img = decode_png(&png).unwrap();
        assert_eq!(img.pixel(0, 0), Some([0, 0, 0, 255]));
        assert_eq!(img.pixel(1, 0), Some([85, 85, 85, 255]));
        assert_eq!(img.pixel(2, 0), Some([170, 170, 170, 255]));
        assert_eq!(img.pixel(3, 0), Some([255, 255, 255, 255]));
    }

    #[test]
    fn decodes_grayscale_depths() {
        // 8-bit grayscale with a tRNS key.
        let rows = vec![vec![0u8, 64, 128, 255]];
        let png = build_png(4, 1, 0, 8, &rows, &[0], None, Some(&[0, 128]));
        let img = decode_png(&png).unwrap();
        assert_eq!(img.pixel(0, 0), Some([0, 0, 0, 255]));
        assert_eq!(img.pixel(1, 0), Some([64, 64, 64, 255]));
        assert_eq!(img.pixel(2, 0), Some([128, 128, 128, 0]));
        assert_eq!(img.pixel(3, 0), Some([255, 255, 255, 255]));

        // 4-bit grayscale: 0x0F, 0x80 -> samples 0, 15, 8, 0 -> scaled.
        let rows = vec![vec![0x0fu8, 0x80]];
        let png = build_png(4, 1, 0, 4, &rows, &[0], None, None);
        let img = decode_png(&png).unwrap();
        assert_eq!(img.pixel(0, 0), Some([0, 0, 0, 255]));
        assert_eq!(img.pixel(1, 0), Some([255, 255, 255, 255]));
        assert_eq!(img.pixel(2, 0), Some([136, 136, 136, 255]));
        assert_eq!(img.pixel(3, 0), Some([0, 0, 0, 255]));
    }

    #[test]
    fn decodes_gray_alpha_and_16_bit() {
        // gray+alpha 8-bit
        let rows = vec![vec![10u8, 255, 200, 0]];
        let png = build_png(2, 1, 4, 8, &rows, &[0], None, None);
        let img = decode_png(&png).unwrap();
        assert_eq!(img.pixel(0, 0), Some([10, 10, 10, 255]));
        assert_eq!(img.pixel(1, 0), Some([200, 200, 200, 0]));

        // RGBA 16-bit: high bytes are kept.
        let rows = vec![vec![
            0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66,
            0x77, 0x88,
        ]];
        let png = build_png(2, 1, 6, 16, &rows, &[0], None, None);
        let img = decode_png(&png).unwrap();
        assert_eq!(img.pixel(0, 0), Some([0x12, 0x56, 0x9a, 0xde]));
        assert_eq!(img.pixel(1, 0), Some([0x11, 0x33, 0x55, 0x77]));
    }

    #[test]
    fn decodes_rgb_16bit_samples() {
        let rows = vec![vec![0u8, 0, 0xff, 0xff, 0xff, 0xff]];
        let png = build_png(1, 1, 2, 16, &rows, &[0], None, None);
        let img = decode_png(&png).unwrap();
        assert_eq!(img.pixel(0, 0), Some([0, 255, 255, 255]));
    }

    #[test]
    fn rejects_corrupt_pngs() {
        let img = RgbaImage {
            width: 2,
            height: 2,
            pixels: [1u8, 2, 3, 4].repeat(4),
        };
        let png = encode_png(&img);

        // Bad signature.
        let mut bad = png.clone();
        bad[0] = 0;
        assert!(decode_png(&bad).is_err());

        // Corrupt a byte inside IDAT -> CRC mismatch.
        let mut bad = png.clone();
        let idat_pos = bad
            .windows(4)
            .position(|w| w == b"IDAT")
            .expect("IDAT present");
        bad[idat_pos + 8] ^= 0xff;
        assert!(decode_png(&bad).is_err());

        // Truncated file.
        assert!(decode_png(&png[..png.len() - 20]).is_err());

        // Invalid filter type.
        let rows = vec![vec![0u8, 0, 0]];
        let mut bad_filter = build_png(1, 1, 2, 8, &rows, &[0], None, None);
        let idat_pos = bad_filter.windows(4).position(|w| w == b"IDAT").unwrap();
        // The IDAT payload is a stored zlib block: 2 header bytes, then the
        // stored-block header (1 + 2 + 2 bytes), then the filter byte.
        bad_filter[idat_pos + 4 + 2 + 5] = 9;
        // Recompute the chunk CRC so only the filter is wrong.
        let len =
            u32::from_be_bytes(bad_filter[idat_pos - 4..idat_pos].try_into().unwrap()) as usize;
        let crc_pos = idat_pos + 4 + len;
        let crc = crc32_ieee(&bad_filter[idat_pos..crc_pos]);
        bad_filter[crc_pos..crc_pos + 4].copy_from_slice(&crc.to_be_bytes());
        assert!(decode_png(&bad_filter).is_err());
    }

    #[test]
    fn rejects_oversized_dimensions() {
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&(MAX_DIMENSION + 1).to_be_bytes());
        ihdr.extend_from_slice(&1u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        let mut png = Vec::new();
        png.extend_from_slice(&SIGNATURE);
        png.extend_from_slice(&chunk(b"IHDR", &ihdr));
        png.extend_from_slice(&chunk(b"IDAT", &deflate_zlib_store(&[0u8; 4])));
        png.extend_from_slice(&chunk(b"IEND", &[]));
        assert!(matches!(
            decode_png(&png),
            Err(CodecError::LimitExceeded(_))
        ));
    }

    #[test]
    fn decodes_real_rgb_png_fixture() {
        let png: &[u8] = include_bytes!("../../tests/fixtures/png_rgb.png");
        let reference: &[u8] = include_bytes!("../../tests/fixtures/png_rgb.rgba");
        let img = decode_png(png).unwrap();
        assert_eq!(img.width, 64);
        assert_eq!(img.height, 48);
        assert_eq!(img.pixels, reference);
    }

    #[test]
    fn decodes_real_rgba_png_fixture() {
        let png: &[u8] = include_bytes!("../../tests/fixtures/png_rgba.png");
        let reference: &[u8] = include_bytes!("../../tests/fixtures/png_rgba.rgba");
        let img = decode_png(png).unwrap();
        assert_eq!((img.width, img.height), (64, 48));
        assert_eq!(img.pixels, reference);
    }

    #[test]
    fn decodes_real_gray_and_indexed_png_fixtures() {
        let gray: &[u8] = include_bytes!("../../tests/fixtures/png_gray.png");
        let gray_ref: &[u8] = include_bytes!("../../tests/fixtures/png_gray.rgba");
        let img = decode_png(gray).unwrap();
        assert_eq!(img.pixels, gray_ref);

        let indexed: &[u8] = include_bytes!("../../tests/fixtures/png_indexed.png");
        let indexed_ref: &[u8] = include_bytes!("../../tests/fixtures/png_indexed.rgba");
        let img = decode_png(indexed).unwrap();
        assert_eq!(img.pixels, indexed_ref);
    }

    #[test]
    fn decodes_real_16bit_png_fixture() {
        let png: &[u8] = include_bytes!("../../tests/fixtures/png_rgb16.png");
        let img = decode_png(png).unwrap();
        assert_eq!((img.width, img.height), (64, 48));
        // 16-bit RGB -> high byte of each channel.
        let reference: &[u8] = include_bytes!("../../tests/fixtures/png_rgb16.rgba");
        assert_eq!(img.pixels, reference);
    }
}
