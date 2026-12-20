//! Image codecs: JPEG decode, PNG decode/encode and bilinear resizing.
//!
//! All decoders are written from scratch in safe Rust and enforce dimension
//! limits against decompression-bomb style inputs.

mod jpeg;
mod png;

pub use jpeg::decode_jpeg;
pub use png::{decode_png, encode_png};

use crate::CodecError;

/// Maximum supported image dimension per axis (8192 px).
pub const MAX_DIMENSION: u32 = 8192;

/// An 8-bit RGBA image. `pixels.len() == width * height * 4`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaImage {
    /// Image width in pixels.
    pub width: u32,
    /// Image height in pixels.
    pub height: u32,
    /// Row-major RGBA8 pixel data.
    pub pixels: Vec<u8>,
}

impl RgbaImage {
    /// Creates a fully transparent black image.
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            pixels: vec![0; width as usize * height as usize * 4],
        }
    }

    /// Returns the RGBA pixel at `(x, y)`, or `None` when out of bounds.
    pub fn pixel(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let i = (y as usize * self.width as usize + x as usize) * 4;
        Some([
            self.pixels[i],
            self.pixels[i + 1],
            self.pixels[i + 2],
            self.pixels[i + 3],
        ])
    }
}

/// Decodes an image, dispatching on magic bytes (JPEG or PNG).
pub fn decode_auto(data: &[u8]) -> Result<RgbaImage, CodecError> {
    if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        decode_jpeg(data)
    } else if data.starts_with(&png::SIGNATURE) {
        decode_png(data)
    } else {
        Err(CodecError::Image(
            "unrecognized image format (expected JPEG or PNG)".into(),
        ))
    }
}

/// Reads a JPEG or PNG's pixel dimensions from its header without decoding.
///
/// Returns `None` for unrecognized or truncated data. A caller that only needs
/// a small thumbnail uses this to reject a decompression bomb before the full
/// pixel buffer is allocated.
pub fn image_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    if data.starts_with(&png::SIGNATURE) {
        // Walk the chunks instead of assuming IHDR's offset: `decode_png`
        // accepts the same leniency, so a file it can decode is always sized.
        let mut pos = 8usize;
        while pos + 8 <= data.len() {
            let len = u32::from_be_bytes(data.get(pos..pos + 4)?.try_into().ok()?) as usize;
            let kind = data.get(pos + 4..pos + 8)?;
            if kind == b"IHDR" {
                let body = data.get(pos + 8..pos + 8 + len)?;
                let width = u32::from_be_bytes(body.get(..4)?.try_into().ok()?);
                let height = u32::from_be_bytes(body.get(4..8)?.try_into().ok()?);
                return Some((width, height));
            }
            pos = pos.checked_add(12 + len)?;
        }
        return None;
    }
    if data.starts_with(&[0xFF, 0xD8]) {
        let mut pos = 2usize;
        while pos + 2 <= data.len() {
            if data[pos] != 0xFF {
                return None;
            }
            // 0xFF fill bytes may precede a marker.
            let mut marker_pos = pos + 1;
            while data.get(marker_pos) == Some(&0xFF) {
                marker_pos += 1;
            }
            let marker = *data.get(marker_pos)?;
            // Standalone markers carry no length field.
            if marker == 0x01 || (0xD0..=0xD9).contains(&marker) {
                pos = marker_pos + 1;
                continue;
            }
            let len_at = marker_pos + 1;
            let len = usize::from(u16::from_be_bytes([
                *data.get(len_at)?,
                *data.get(len_at + 1)?,
            ]));
            if len < 2 {
                return None;
            }
            // SOF0..SOF15 except DHT (C4), JPG (C8) and DAC (CC) carry the
            // frame size: precision, height, width, ...
            if (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
                let segment = data.get(len_at + 2..len_at + len)?;
                let height = u32::from(u16::from_be_bytes([*segment.get(1)?, *segment.get(2)?]));
                let width = u32::from(u16::from_be_bytes([*segment.get(3)?, *segment.get(4)?]));
                return Some((width, height));
            }
            pos = len_at + len;
        }
    }
    None
}

/// Resizes an image to `new_w` x `new_h` using bilinear interpolation.
pub fn resize_bilinear(img: &RgbaImage, new_w: u32, new_h: u32) -> RgbaImage {
    if new_w == 0 || new_h == 0 {
        return RgbaImage {
            width: new_w,
            height: new_h,
            pixels: Vec::new(),
        };
    }
    if img.width == new_w && img.height == new_h {
        return img.clone();
    }
    if img.width == 0 || img.height == 0 {
        return RgbaImage::new(new_w, new_h);
    }

    let src_w = img.width as usize;
    let src_h = img.height as usize;
    let mut out = RgbaImage::new(new_w, new_h);
    for y in 0..new_h as usize {
        let (y0, y1, wy) = axis_map(y, new_h as usize, src_h);
        for x in 0..new_w as usize {
            let (x0, x1, wx) = axis_map(x, new_w as usize, src_w);
            let idx = |px: usize, py: usize| (py * src_w + px) * 4;
            let p00 = idx(x0, y0);
            let p10 = idx(x1, y0);
            let p01 = idx(x0, y1);
            let p11 = idx(x1, y1);
            let dst = (y * new_w as usize + x) * 4;
            for channel in 0..4 {
                let top = f32::from(img.pixels[p00 + channel]) * (1.0 - wx)
                    + f32::from(img.pixels[p10 + channel]) * wx;
                let bottom = f32::from(img.pixels[p01 + channel]) * (1.0 - wx)
                    + f32::from(img.pixels[p11 + channel]) * wx;
                let value = top * (1.0 - wy) + bottom * wy;
                out.pixels[dst + channel] = value.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

/// Maps one output coordinate onto the source grid: `(lo, hi, fraction)`.
fn axis_map(dst_index: usize, dst_len: usize, src_len: usize) -> (usize, usize, f32) {
    let center = (dst_index as f32 + 0.5) * src_len as f32 / dst_len as f32 - 0.5;
    let center = center.clamp(0.0, (src_len - 1) as f32);
    let lo = center.floor() as usize;
    let hi = (lo + 1).min(src_len - 1);
    (lo, hi, center - lo as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gradient_image(w: u32, h: u32) -> RgbaImage {
        let mut img = RgbaImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let i = (y as usize * w as usize + x as usize) * 4;
                img.pixels[i] = (x * 17 % 256) as u8;
                img.pixels[i + 1] = (y * 31 % 256) as u8;
                img.pixels[i + 2] = ((x + y) * 13 % 256) as u8;
                img.pixels[i + 3] = 255;
            }
        }
        img
    }

    #[test]
    fn resize_identity_returns_clone() {
        let img = gradient_image(9, 7);
        assert_eq!(resize_bilinear(&img, 9, 7), img);
    }

    #[test]
    fn resize_upscale_and_downscale_dimensions() {
        let img = gradient_image(9, 7);
        let up = resize_bilinear(&img, 18, 14);
        assert_eq!((up.width, up.height), (18, 14));
        assert_eq!(up.pixels.len(), 18 * 14 * 4);
        let down = resize_bilinear(&img, 4, 3);
        assert_eq!((down.width, down.height), (4, 3));
        assert_eq!(down.pixels.len(), 4 * 3 * 4);
    }

    #[test]
    fn resize_keeps_constant_color() {
        let img = RgbaImage {
            width: 5,
            height: 5,
            pixels: [10u8, 20, 30, 255].repeat(25),
        };
        let resized = resize_bilinear(&img, 11, 3);
        for px in resized.pixels.as_chunks::<4>().0 {
            assert_eq!(px, &[10, 20, 30, 255]);
        }
    }

    #[test]
    fn resize_zero_and_empty_cases() {
        let img = gradient_image(4, 4);
        let zero = resize_bilinear(&img, 0, 5);
        assert_eq!((zero.width, zero.height, zero.pixels.len()), (0, 5, 0));
        let empty = RgbaImage::new(0, 0);
        let out = resize_bilinear(&empty, 3, 3);
        assert_eq!((out.width, out.height), (3, 3));
        assert!(out.pixels.iter().all(|&b| b == 0));
    }

    #[test]
    fn dimensions_are_read_from_headers_without_decoding() {
        let png = encode_png(&gradient_image(7, 3));
        assert_eq!(image_dimensions(&png), Some((7, 3)));
        // Truncated headers and unknown formats have no dimensions.
        assert_eq!(image_dimensions(&png[..20]), None);
        assert_eq!(image_dimensions(b"not an image"), None);

        let jpeg: &[u8] = include_bytes!("../../tests/fixtures/jpeg_420.jpg");
        let (width, height) = image_dimensions(jpeg).expect("JPEG frame header");
        assert!(width > 0 && height > 0);
        let decoded = decode_auto(jpeg).unwrap();
        assert_eq!((width, height), (decoded.width, decoded.height));
    }

    #[test]
    fn dimensions_tolerate_jpeg_fill_bytes_and_png_ancillary_chunks() {
        let jpeg: &[u8] = include_bytes!("../../tests/fixtures/jpeg_420.jpg");
        let expected = image_dimensions(jpeg).expect("JPEG frame header");
        // 0xFF fill bytes are legal before a marker.
        let mut filled = vec![jpeg[0], jpeg[1], 0xFF];
        filled.extend_from_slice(&jpeg[2..]);
        assert_eq!(image_dimensions(&filled), Some(expected));

        // An ancillary chunk before IHDR must not hide the size.
        let png = encode_png(&gradient_image(5, 2));
        let body = b"key\0value";
        let mut with_text = png[..8].to_vec();
        with_text.extend_from_slice(&(body.len() as u32).to_be_bytes());
        with_text.extend_from_slice(b"tEXt");
        with_text.extend_from_slice(body);
        let crc = spotifast_crypto::crc32::crc32_ieee(&with_text[12..]);
        with_text.extend_from_slice(&crc.to_be_bytes());
        with_text.extend_from_slice(&png[8..]);
        assert_eq!(image_dimensions(&with_text), Some((5, 2)));
    }

    #[test]
    fn pixel_accessor_bounds() {
        let img = gradient_image(3, 2);
        assert!(img.pixel(0, 0).is_some());
        assert!(img.pixel(2, 1).is_some());
        assert_eq!(img.pixel(3, 0), None);
        assert_eq!(img.pixel(0, 2), None);
    }
}
