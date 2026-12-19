//! Minimal pure-Rust TrueType outline parser and anti-aliased rasterizer.
//!
//! Supports the subset of the `sfnt` container needed by embedded UI fonts:
//! `head`, `hhea`, `maxp`, `hmtx`, `cmap` (formats 4 and 12), `loca` (short and
//! long) and `glyf` (simple glyphs plus compound glyphs with offsets, scales
//! and 2x2 transforms).
//!
//! Outlines are flattened into closed polylines - quadratic Beziers are
//! subdivided until flat and consecutive off-curve points are joined through
//! their implicit on-curve midpoints, exactly as TrueType requires - then
//! filled with a non-zero winding scanline rasterizer that computes exact
//! horizontal span coverage and supersamples vertically 8x, producing a
//! smooth 8-bit alpha bitmap.

#![forbid(unsafe_code)]

/// One point of a TrueType outline in font units (y points up).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    /// Horizontal position in font units.
    pub x: f32,
    /// Vertical position in font units.
    pub y: f32,
    /// True for on-curve points, false for quadratic control points.
    pub on_curve: bool,
}

/// A closed TrueType contour mixing on- and off-curve points.
pub type Contour = Vec<Point>;

/// One anti-aliased glyph bitmap: 8-bit coverage, origin-relative placement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RasterGlyph {
    /// Bitmap width in pixels.
    pub width: u32,
    /// Bitmap height in pixels.
    pub height: u32,
    /// Horizontal distance from the pen origin to the bitmap's left edge.
    pub left: i32,
    /// Vertical distance from the baseline up to the bitmap's top edge.
    pub top: i32,
    /// Row-major 8-bit coverage (`width * height` bytes).
    pub coverage: Vec<u8>,
}

// Table tags as big-endian integers.
const TAG_HEAD: u32 = u32::from_be_bytes(*b"head");
const TAG_HHEA: u32 = u32::from_be_bytes(*b"hhea");
const TAG_MAXP: u32 = u32::from_be_bytes(*b"maxp");
const TAG_HMTX: u32 = u32::from_be_bytes(*b"hmtx");
const TAG_CMAP: u32 = u32::from_be_bytes(*b"cmap");
const TAG_LOCA: u32 = u32::from_be_bytes(*b"loca");
const TAG_GLYF: u32 = u32::from_be_bytes(*b"glyf");

/// Bounds-checked big-endian cursor over a byte slice.
struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn bytes(&mut self, count: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(count)?;
        let slice = self.data.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }

    fn skip(&mut self, count: usize) -> Option<()> {
        self.bytes(count).map(|_| ())
    }

    fn u8(&mut self) -> Option<u8> {
        let byte = *self.data.get(self.pos)?;
        self.pos += 1;
        Some(byte)
    }

    fn i8(&mut self) -> Option<i8> {
        Some(self.u8()? as i8)
    }

    fn u16(&mut self) -> Option<u16> {
        let bytes = self.bytes(2)?;
        Some(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn i16(&mut self) -> Option<i16> {
        Some(self.u16()? as i16)
    }

    /// Reads a signed 2.14 fixed-point number (F2Dot14).
    fn f2dot14(&mut self) -> Option<f32> {
        Some(self.i16()? as f32 / 16384.0)
    }
}

fn read_u16(data: &[u8], offset: usize) -> Option<u16> {
    let bytes = data.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_be_bytes([bytes[0], bytes[1]]))
}

fn read_i16(data: &[u8], offset: usize) -> Option<i16> {
    Some(read_u16(data, offset)? as i16)
}

fn read_u32(data: &[u8], offset: usize) -> Option<u32> {
    let bytes = data.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// One `cmap` format 4 segment.
struct Segment4 {
    start: u16,
    end: u16,
    delta: i16,
    range_offset: u16,
    /// Byte offset of this segment's `idRangeOffset` inside the subtable.
    range_offset_pos: usize,
}

/// Parsed character-to-glyph mapping (one selected `cmap` subtable).
enum Cmap<'a> {
    Format4 {
        data: &'a [u8],
        segments: Vec<Segment4>,
    },
    Format12 {
        groups: Vec<(u32, u32, u32)>,
    },
    None,
}

impl Cmap<'_> {
    fn glyph_index(&self, ch: char) -> u16 {
        let code = ch as u32;
        match self {
            Cmap::Format4 { data, segments } => {
                if code > u32::from(u16::MAX) {
                    return 0;
                }
                let code = code as u16;
                for segment in segments {
                    if code < segment.start || code > segment.end {
                        continue;
                    }
                    if segment.range_offset == 0 {
                        return code.wrapping_add(segment.delta as u16);
                    }
                    let pos = segment.range_offset_pos
                        + usize::from(segment.range_offset)
                        + usize::from(code - segment.start) * 2;
                    let gid = read_u16(data, pos).unwrap_or(0);
                    return if gid == 0 {
                        0
                    } else {
                        gid.wrapping_add(segment.delta as u16)
                    };
                }
                0
            }
            Cmap::Format12 { groups } => {
                for &(start, end, first_gid) in groups {
                    if (start..=end).contains(&code) {
                        return (first_gid + (code - start)).min(u32::from(u16::MAX)) as u16;
                    }
                }
                0
            }
            Cmap::None => 0,
        }
    }
}

/// A parsed TrueType font borrowing its `sfnt` bytes.
pub struct TrueTypeFont<'a> {
    data: &'a [u8],
    units_per_em: u16,
    ascent: i16,
    descent: i16,
    line_gap: i16,
    num_glyphs: u16,
    num_h_metrics: u16,
    index_to_loc_format: i16,
    hmtx: usize,
    loca: usize,
    glyf: usize,
    glyf_len: usize,
    cmap: Cmap<'a>,
}

impl<'a> TrueTypeFont<'a> {
    /// Parses the table directory and core metrics; `None` for non-TrueType
    /// or truncated data.
    pub fn parse(data: &'a [u8]) -> Option<Self> {
        let version = read_u32(data, 0)?;
        if version != 0x0001_0000 && version != u32::from_be_bytes(*b"true") {
            return None;
        }
        let num_tables = read_u16(data, 4)? as usize;
        let mut head = None;
        let mut hhea = None;
        let mut maxp = None;
        let mut hmtx = None;
        let mut cmap = None;
        let mut loca = None;
        let mut glyf = None;
        let mut glyf_len = 0usize;
        for index in 0..num_tables {
            let record = 12 + index * 16;
            let tag = read_u32(data, record)?;
            let offset = read_u32(data, record + 8)? as usize;
            let length = read_u32(data, record + 12)? as usize;
            if offset.checked_add(length)? > data.len() {
                return None;
            }
            match tag {
                TAG_HEAD => head = Some(offset),
                TAG_HHEA => hhea = Some(offset),
                TAG_MAXP => maxp = Some(offset),
                TAG_HMTX => hmtx = Some(offset),
                TAG_CMAP => cmap = Some(offset),
                TAG_LOCA => loca = Some(offset),
                TAG_GLYF => {
                    glyf = Some(offset);
                    glyf_len = length;
                }
                _ => {}
            }
        }
        let head = head?;
        let hhea = hhea?;
        let maxp = maxp?;
        let units_per_em = read_u16(data, head + 18)?;
        if units_per_em == 0 {
            return None;
        }
        Some(Self {
            data,
            units_per_em,
            ascent: read_i16(data, hhea + 4)?,
            descent: read_i16(data, hhea + 6)?,
            line_gap: read_i16(data, hhea + 8)?,
            num_glyphs: read_u16(data, maxp + 4)?,
            num_h_metrics: read_u16(data, hhea + 34)?,
            index_to_loc_format: read_i16(data, head + 50)?,
            hmtx: hmtx?,
            loca: loca?,
            glyf: glyf?,
            glyf_len,
            cmap: cmap
                .and_then(|offset| parse_cmap(data, offset))
                .unwrap_or(Cmap::None),
        })
    }

    /// Font design units per em (typically 1000 or 2048).
    pub fn units_per_em(&self) -> u16 {
        self.units_per_em
    }

    /// Typographic ascender in font units (positive, above the baseline).
    pub fn ascent(&self) -> i16 {
        self.ascent
    }

    /// Typographic descender in font units (negative, below the baseline).
    pub fn descent(&self) -> i16 {
        self.descent
    }

    /// Recommended line gap in font units.
    pub fn line_gap(&self) -> i16 {
        self.line_gap
    }

    /// Natural line height in font units (`ascent - descent + line_gap`).
    pub fn line_units(&self) -> i32 {
        i32::from(self.ascent) - i32::from(self.descent) + i32::from(self.line_gap)
    }

    /// Number of glyphs in the font.
    pub fn num_glyphs(&self) -> u16 {
        self.num_glyphs
    }

    /// Glyph id for a character (0 = `.notdef` when unmapped).
    pub fn glyph_index(&self, ch: char) -> u16 {
        self.cmap.glyph_index(ch)
    }

    /// Horizontal advance of a glyph in font units.
    pub fn advance_width(&self, gid: u16) -> u16 {
        if self.num_h_metrics == 0 {
            return 0;
        }
        // Glyphs past `numberOfHMetrics` reuse the last advance.
        let index = gid.min(self.num_h_metrics - 1);
        read_u16(self.data, self.hmtx + usize::from(index) * 4).unwrap_or(0)
    }

    /// Byte range of a glyph inside `glyf`, or `None` when out of bounds.
    fn glyph_range(&self, gid: u16) -> Option<(usize, usize)> {
        if gid >= self.num_glyphs {
            return None;
        }
        let index = usize::from(gid);
        let (start, end) = if self.index_to_loc_format == 0 {
            (
                usize::from(read_u16(self.data, self.loca + index * 2)?) * 2,
                usize::from(read_u16(self.data, self.loca + index * 2 + 2)?) * 2,
            )
        } else {
            (
                read_u32(self.data, self.loca + index * 4)? as usize,
                read_u32(self.data, self.loca + index * 4 + 4)? as usize,
            )
        };
        if start > end || end > self.glyf_len {
            return None;
        }
        Some((self.glyf + start, self.glyf + end))
    }

    /// Resolves a glyph outline in font units (y up). Empty for blank glyphs.
    pub fn outline(&self, gid: u16) -> Vec<Contour> {
        self.outline_glyph(gid, 0).unwrap_or_default()
    }

    fn outline_glyph(&self, gid: u16, depth: u8) -> Option<Vec<Contour>> {
        if depth > 8 {
            return None;
        }
        let (start, end) = self.glyph_range(gid)?;
        if end <= start {
            return Some(Vec::new());
        }
        let data = self.data.get(start..end)?;
        let mut reader = Reader::new(data);
        let number_of_contours = reader.i16()?;
        reader.skip(8)?; // xMin, yMin, xMax, yMax
        if number_of_contours >= 0 {
            self.parse_simple(&mut reader, number_of_contours as usize)
        } else {
            self.parse_compound(&mut reader, depth)
        }
    }

    fn parse_simple(
        &self,
        reader: &mut Reader<'_>,
        number_of_contours: usize,
    ) -> Option<Vec<Contour>> {
        if number_of_contours == 0 {
            return Some(Vec::new());
        }
        let mut end_points = Vec::with_capacity(number_of_contours);
        for _ in 0..number_of_contours {
            end_points.push(reader.u16()?);
        }
        let instruction_len = reader.u16()? as usize;
        reader.skip(instruction_len)?;
        let num_points = usize::from(*end_points.last()?) + 1;

        let mut flags = Vec::with_capacity(num_points);
        while flags.len() < num_points {
            let flag = reader.u8()?;
            flags.push(flag);
            if flag & 0x08 != 0 {
                let repeat = usize::from(reader.u8()?);
                for _ in 0..repeat {
                    flags.push(flag);
                    if flags.len() > num_points {
                        return None;
                    }
                }
            }
        }
        flags.truncate(num_points);

        let mut xs = Vec::with_capacity(num_points);
        let mut x = 0i32;
        for &flag in &flags {
            if flag & 0x02 != 0 {
                let delta = i32::from(reader.u8()?);
                x += if flag & 0x10 != 0 { delta } else { -delta };
            } else if flag & 0x10 == 0 {
                x += i32::from(reader.i16()?);
            }
            xs.push(x);
        }
        let mut ys = Vec::with_capacity(num_points);
        let mut y = 0i32;
        for &flag in &flags {
            if flag & 0x04 != 0 {
                let delta = i32::from(reader.u8()?);
                y += if flag & 0x20 != 0 { delta } else { -delta };
            } else if flag & 0x20 == 0 {
                y += i32::from(reader.i16()?);
            }
            ys.push(y);
        }

        let mut contours = Vec::with_capacity(number_of_contours);
        let mut start = 0usize;
        for &end in &end_points {
            let end = usize::from(end);
            if end < start || end >= num_points {
                return None;
            }
            contours.push(
                (start..=end)
                    .map(|i| Point {
                        x: xs[i] as f32,
                        y: ys[i] as f32,
                        on_curve: flags[i] & 1 != 0,
                    })
                    .collect(),
            );
            start = end + 1;
        }
        Some(contours)
    }

    fn parse_compound(&self, reader: &mut Reader<'_>, depth: u8) -> Option<Vec<Contour>> {
        const ARG_1_AND_2_ARE_WORDS: u16 = 0x0001;
        const ARGS_ARE_XY_VALUES: u16 = 0x0002;
        const WE_HAVE_A_SCALE: u16 = 0x0008;
        const MORE_COMPONENTS: u16 = 0x0020;
        const WE_HAVE_AN_X_AND_Y_SCALE: u16 = 0x0040;
        const WE_HAVE_A_TWO_BY_TWO: u16 = 0x0080;

        let mut contours: Vec<Contour> = Vec::new();
        loop {
            let flags = reader.u16()?;
            let gid = reader.u16()?;
            let words = flags & ARG_1_AND_2_ARE_WORDS != 0;
            let xy_values = flags & ARGS_ARE_XY_VALUES != 0;
            let (arg1, arg2) = match (words, xy_values) {
                (true, true) => (i32::from(reader.i16()?), i32::from(reader.i16()?)),
                (true, false) => (i32::from(reader.u16()?), i32::from(reader.u16()?)),
                (false, true) => (i32::from(reader.i8()?), i32::from(reader.i8()?)),
                (false, false) => (i32::from(reader.u8()?), i32::from(reader.u8()?)),
            };

            let (mut a, mut b, mut c, mut d) = (1.0f32, 0.0f32, 0.0f32, 1.0f32);
            if flags & WE_HAVE_A_SCALE != 0 {
                let scale = reader.f2dot14()?;
                a = scale;
                d = scale;
            } else if flags & WE_HAVE_AN_X_AND_Y_SCALE != 0 {
                a = reader.f2dot14()?;
                d = reader.f2dot14()?;
            } else if flags & WE_HAVE_A_TWO_BY_TWO != 0 {
                a = reader.f2dot14()?;
                b = reader.f2dot14()?;
                c = reader.f2dot14()?;
                d = reader.f2dot14()?;
            }

            let mut child = self.outline_glyph(gid, depth + 1)?;
            for contour in &mut child {
                for point in contour {
                    let (x, y) = (point.x, point.y);
                    point.x = a * x + c * y;
                    point.y = b * x + d * y;
                }
            }

            let (dx, dy) = if xy_values {
                (arg1 as f32, arg2 as f32)
            } else {
                // Point matching: align one child point onto a parent point.
                let parent_points = flatten_points(&contours);
                let child_points = flatten_points(&child);
                match (
                    parent_points.get(arg1.max(0) as usize),
                    child_points.get(arg2.max(0) as usize),
                ) {
                    (Some(&p), Some(&q)) => (p.0 - q.0, p.1 - q.1),
                    _ => (0.0, 0.0),
                }
            };
            for contour in &mut child {
                for point in contour {
                    point.x += dx;
                    point.y += dy;
                }
            }
            contours.extend(child);

            if flags & MORE_COMPONENTS == 0 {
                return Some(contours);
            }
        }
    }

    /// Flattens and anti-alias rasterizes one glyph at `em_px` em height.
    pub fn rasterize(&self, gid: u16, em_px: f32) -> Option<RasterGlyph> {
        let contours = self.outline(gid);
        rasterize_contours(&contours, em_px, self.units_per_em)
    }
}

/// Selects and parses the best `cmap` subtable (Unicode first).
fn parse_cmap<'a>(data: &'a [u8], offset: usize) -> Option<Cmap<'a>> {
    let _version = read_u16(data, offset)?;
    let count = read_u16(data, offset + 2)? as usize;
    let mut best: Option<(u8, usize)> = None;
    for index in 0..count {
        let record = offset + 4 + index * 8;
        let platform = read_u16(data, record)?;
        let encoding = read_u16(data, record + 2)?;
        let subtable = offset + read_u32(data, record + 4)? as usize;
        let format = read_u16(data, subtable)?;
        let score = match (platform, encoding, format) {
            (3, 10, 12) => 5,
            (0, _, 12) => 4,
            (3, 1, 4) => 3,
            (0, _, 4) => 2,
            (_, _, 4) => 1,
            _ => continue,
        };
        if best.is_none_or(|(current, _)| score > current) {
            best = Some((score, subtable));
        }
    }
    let (_, subtable) = best?;
    let format = read_u16(data, subtable)?;
    match format {
        4 => parse_cmap4(data, subtable),
        12 => parse_cmap12(data, subtable),
        _ => None,
    }
}

fn parse_cmap4<'a>(data: &'a [u8], offset: usize) -> Option<Cmap<'a>> {
    let seg_count_x2 = read_u16(data, offset + 6)? as usize;
    let seg_count = seg_count_x2 / 2;
    if seg_count == 0 {
        return None;
    }
    let end_codes = offset + 14;
    let start_codes = end_codes + seg_count_x2 + 2;
    let deltas = start_codes + seg_count_x2;
    let range_offsets = deltas + seg_count_x2;
    // The glyph id array (if any) must be inside the subtable.
    let length = read_u16(data, offset + 2)? as usize;
    let subtable = data.get(offset..offset.checked_add(length)?)?;
    let mut segments = Vec::with_capacity(seg_count);
    for index in 0..seg_count {
        let range_offset_pos = range_offsets + index * 2 - offset;
        segments.push(Segment4 {
            start: read_u16(data, start_codes + index * 2)?,
            end: read_u16(data, end_codes + index * 2)?,
            delta: read_i16(data, deltas + index * 2)?,
            range_offset: read_u16(data, range_offsets + index * 2)?,
            range_offset_pos,
        });
    }
    Some(Cmap::Format4 {
        data: subtable,
        segments,
    })
}

fn parse_cmap12(data: &[u8], offset: usize) -> Option<Cmap<'_>> {
    let count = read_u32(data, offset + 12)? as usize;
    let mut groups = Vec::with_capacity(count.min(4096));
    for index in 0..count {
        let record = offset + 16 + index * 12;
        groups.push((
            read_u32(data, record)?,
            read_u32(data, record + 4)?,
            read_u32(data, record + 8)?,
        ));
    }
    Some(Cmap::Format12 { groups })
}

/// Flattens every contour, returning all points in order.
fn flatten_points(contours: &[Contour]) -> Vec<(f32, f32)> {
    let mut points = Vec::new();
    for contour in contours {
        for point in contour {
            points.push((point.x, point.y));
        }
    }
    points
}

/// Flattens one contour into a closed polyline (no repeated closing point).
///
/// Handles the TrueType rule that two consecutive off-curve points imply an
/// on-curve point at their midpoint, and closes back to the contour start.
pub fn flatten_contour(points: &[Point], out: &mut Vec<(f32, f32)>) {
    let count = points.len();
    if count == 0 {
        return;
    }
    let first_on = points.iter().position(|point| point.on_curve);
    let (start, start_index) = match first_on {
        Some(index) => ((points[index].x, points[index].y), index + 1),
        None => {
            let last = points[count - 1];
            let first = points[0];
            (
                (
                    f32::midpoint(last.x, first.x),
                    f32::midpoint(last.y, first.y),
                ),
                0,
            )
        }
    };
    out.push(start);
    let mut cursor = start;
    let mut control: Option<(f32, f32)> = None;
    for step in 0..count {
        let point = points[(start_index + step) % count];
        let target = (point.x, point.y);
        if point.on_curve {
            match control.take() {
                Some(ctrl) => flatten_quadratic(cursor, ctrl, target, out, 0),
                None => out.push(target),
            }
            cursor = target;
        } else {
            if let Some(ctrl) = control {
                let mid = (
                    f32::midpoint(ctrl.0, target.0),
                    f32::midpoint(ctrl.1, target.1),
                );
                flatten_quadratic(cursor, ctrl, mid, out, 0);
                cursor = mid;
            }
            control = Some(target);
        }
    }
    if let Some(ctrl) = control {
        flatten_quadratic(cursor, ctrl, start, out, 0);
    }
}

/// Subdivides a quadratic Bezier until its control point is within ~0.2 px of
/// the chord, appending every on-curve endpoint to `out`.
fn flatten_quadratic(
    p0: (f32, f32),
    p1: (f32, f32),
    p2: (f32, f32),
    out: &mut Vec<(f32, f32)>,
    depth: u32,
) {
    let dx = p2.0 - p0.0;
    let dy = p2.1 - p0.1;
    let cross = (p1.0 - p0.0) * dy - (p1.1 - p0.1) * dx;
    if depth >= 10 || cross * cross <= 0.04 * (dx * dx + dy * dy) {
        out.push(p2);
        return;
    }
    let q0 = (f32::midpoint(p0.0, p1.0), f32::midpoint(p0.1, p1.1));
    let q1 = (f32::midpoint(p1.0, p2.0), f32::midpoint(p1.1, p2.1));
    let mid = (f32::midpoint(q0.0, q1.0), f32::midpoint(q0.1, q1.1));
    flatten_quadratic(p0, q0, mid, out, depth + 1);
    flatten_quadratic(mid, q1, p2, out, depth + 1);
}

/// Number of vertical samples per pixel row in the rasterizer.
const SUBSAMPLES: u32 = 8;

/// Largest bitmap dimension the rasterizer will allocate.
const MAX_DIMENSION: u32 = 1024;

/// Rasterizes glyph contours (font units, y up) into an 8-bit coverage bitmap.
pub fn rasterize_contours(
    contours: &[Contour],
    em_px: f32,
    units_per_em: u16,
) -> Option<RasterGlyph> {
    if contours.is_empty() || units_per_em == 0 || !em_px.is_finite() || em_px <= 0.0 {
        return None;
    }
    let scale = em_px / f32::from(units_per_em);
    let mut polylines: Vec<Vec<(f32, f32)>> = Vec::new();
    let (mut min_x, mut min_y) = (f32::MAX, f32::MAX);
    let (mut max_x, mut max_y) = (f32::MIN, f32::MIN);
    for contour in contours {
        // Flip y so the rasterizer works in a top-left origin, y-down space.
        let flipped: Vec<Point> = contour
            .iter()
            .map(|point| Point {
                x: point.x * scale,
                y: -point.y * scale,
                on_curve: point.on_curve,
            })
            .collect();
        let mut line = Vec::new();
        flatten_contour(&flipped, &mut line);
        if line.len() < 3 {
            continue;
        }
        for &(x, y) in &line {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
        polylines.push(line);
    }
    if polylines.is_empty() || !min_x.is_finite() || !min_y.is_finite() {
        return None;
    }

    // One pixel of padding keeps anti-aliased edges inside the bitmap.
    let left = min_x.floor() as i32 - 1;
    let top = min_y.floor() as i32 - 1;
    let right = max_x.ceil() as i32 + 1;
    let bottom = max_y.ceil() as i32 + 1;
    let width = u32::try_from(right - left).ok()?;
    let height = u32::try_from(bottom - top).ok()?;
    if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
        return None;
    }

    let mut edges: Vec<(f32, f32, f32, f32)> = Vec::new();
    for line in &polylines {
        for index in 0..line.len() {
            let a = line[index];
            let b = line[(index + 1) % line.len()];
            let (ax, ay) = (a.0 - left as f32, a.1 - top as f32);
            let (bx, by) = (b.0 - left as f32, b.1 - top as f32);
            if ay != by {
                edges.push((ax, ay, bx, by));
            }
        }
    }
    if edges.is_empty() {
        return None;
    }

    let coverage = rasterize_edges(&edges, width as usize, height as usize);
    Some(RasterGlyph {
        width,
        height,
        left,
        top: -top,
        coverage,
    })
}

/// Non-zero winding scanline fill: exact horizontal span coverage with
/// [`SUBSAMPLES`] vertical samples per pixel row.
fn rasterize_edges(edges: &[(f32, f32, f32, f32)], width: usize, height: usize) -> Vec<u8> {
    let mut accumulation = vec![0f32; width * height];
    let mut crossings: Vec<(f32, i32)> = Vec::new();
    let weight = 1.0 / SUBSAMPLES as f32;
    for row in 0..height {
        let row_slice = &mut accumulation[row * width..(row + 1) * width];
        for sample in 0..SUBSAMPLES {
            let y = row as f32 + (sample as f32 + 0.5) * weight;
            crossings.clear();
            for &(x0, y0, x1, y1) in edges {
                if (y0 <= y && y1 > y) || (y1 <= y && y0 > y) {
                    let t = (y - y0) / (y1 - y0);
                    crossings.push((x0 + t * (x1 - x0), if y1 > y0 { 1 } else { -1 }));
                }
            }
            if crossings.is_empty() {
                continue;
            }
            crossings.sort_by(|a, b| a.0.total_cmp(&b.0));
            let mut winding = 0i32;
            let mut span_start = 0f32;
            for &(x, direction) in &crossings {
                let was_inside = winding != 0;
                winding += direction;
                let is_inside = winding != 0;
                if !was_inside && is_inside {
                    span_start = x;
                } else if was_inside && !is_inside {
                    add_span(row_slice, span_start, x, weight);
                }
            }
        }
    }
    accumulation
        .iter()
        .map(|&value| (value.clamp(0.0, 1.0) * 255.0).round() as u8)
        .collect()
}

/// Adds horizontal coverage of `[x0, x1)` to one row with fractional ends.
fn add_span(row: &mut [f32], x0: f32, x1: f32, weight: f32) {
    let x0 = x0.max(0.0);
    let x1 = x1.min(row.len() as f32);
    if x1 <= x0 {
        return;
    }
    let first = x0.floor() as usize;
    let last = x1.floor() as usize;
    if first == last {
        if let Some(cell) = row.get_mut(first) {
            *cell += (x1 - x0) * weight;
        }
        return;
    }
    row[first] += (first as f32 + 1.0 - x0) * weight;
    for cell in &mut row[first + 1..last] {
        *cell += weight;
    }
    if last < row.len() {
        row[last] += (x1 - last as f32) * weight;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REGULAR: &[u8] = include_bytes!("../assets/fonts/Figtree-Regular.ttf");

    fn font() -> TrueTypeFont<'static> {
        TrueTypeFont::parse(REGULAR).expect("Figtree parses")
    }

    #[test]
    fn parses_core_tables_and_metrics() {
        let font = font();
        assert_eq!(font.units_per_em(), 1000);
        assert!(font.num_glyphs() > 200);
        assert!(font.ascent() > 0);
        assert!(font.descent() < 0);
        assert_eq!(
            font.line_units(),
            i32::from(font.ascent()) - i32::from(font.descent()) + i32::from(font.line_gap())
        );
        assert_eq!(font.glyph_index('A'), 1);
    }

    #[test]
    fn cmap_maps_ascii_latin1_and_punctuation() {
        let font = font();
        for ch in [
            'A', 'z', '0', '?', 'é', 'ñ', 'ü', 'ß', '×', '·', '–', '—', '’', '•', '…',
        ] {
            assert_ne!(font.glyph_index(ch), 0, "missing cmap entry for {ch:?}");
        }
    }

    #[test]
    fn advances_are_proportional() {
        let font = font();
        let wide = font.advance_width(font.glyph_index('W'));
        let narrow = font.advance_width(font.glyph_index('i'));
        assert!(wide > narrow, "W {wide} should be wider than i {narrow}");
        assert!(font.advance_width(font.glyph_index(' ')) > 0);
    }

    #[test]
    fn simple_and_compound_outlines_resolve() {
        let font = font();
        assert!(!font.outline(font.glyph_index('A')).is_empty());
        // 'é' is a compound glyph (base 'e' + acute accent component).
        assert!(!font.outline(font.glyph_index('é')).is_empty());
        // The space glyph has no outline.
        assert!(font.outline(font.glyph_index(' ')).is_empty());
        // Out-of-range glyph ids are handled gracefully.
        assert!(font.outline(u16::MAX).is_empty());
    }

    #[test]
    fn rasterized_glyph_has_antialiased_edges() {
        let font = font();
        let glyph = font.rasterize(font.glyph_index('O'), 36.0).unwrap();
        assert!(glyph.width > 8 && glyph.height > 8);
        assert!(glyph.top > 0, "O sits above the baseline");
        assert_eq!(glyph.coverage.len(), (glyph.width * glyph.height) as usize);
        assert!(
            glyph.coverage.contains(&255),
            "glyph must have solid interior"
        );
        assert!(
            glyph.coverage.iter().any(|&a| a > 0 && a < 255),
            "glyph must have anti-aliased edge coverage"
        );
    }

    #[test]
    fn truncated_data_is_rejected_without_panic() {
        assert!(TrueTypeFont::parse(&[]).is_none());
        assert!(TrueTypeFont::parse(&REGULAR[..64]).is_none());
        assert!(TrueTypeFont::parse(b"not a font at all").is_none());
    }

    #[test]
    fn implicit_midpoint_between_off_curve_points_is_on_curve() {
        // A contour made only of off-curve points: the flattened start is the
        // midpoint between the last and first point.
        let points = [
            Point {
                x: 0.0,
                y: 0.0,
                on_curve: false,
            },
            Point {
                x: 10.0,
                y: 10.0,
                on_curve: false,
            },
        ];
        let mut out = Vec::new();
        flatten_contour(&points, &mut out);
        // The synthesized start point (5, 5) must be the first emitted point.
        assert_eq!(out[0], (5.0, 5.0));
        // Every emitted point lies on the curve: the midpoints (5,5) and
        // (5,5) again for the two-point loop.
        assert!(out.len() >= 2);
    }

    #[test]
    fn quadratic_flattening_tracks_the_curve() {
        let mut out = Vec::new();
        flatten_quadratic((0.0, 0.0), (50.0, 100.0), (100.0, 0.0), &mut out, 0);
        assert!(out.len() > 4, "curved segment should subdivide");
        assert_eq!(*out.last().unwrap(), (100.0, 0.0));
        // Peak of the curve is around y = 50, never above the control point.
        assert!(out
            .iter()
            .all(|&(x, y)| (0.0..=100.0).contains(&x) && y <= 100.0));
        assert!(out.iter().any(|&(_, y)| y > 40.0));
    }

    #[test]
    fn rasterizer_handles_degenerate_input() {
        assert!(rasterize_contours(&[], 36.0, 1000).is_none());
        let line: Contour = vec![
            Point {
                x: 0.0,
                y: 0.0,
                on_curve: true,
            },
            Point {
                x: 10.0,
                y: 10.0,
                on_curve: true,
            },
        ];
        // A zero-area outline rasterizes to an empty (all zero) bitmap or
        // nothing at all - never a panic.
        if let Some(glyph) = rasterize_contours(&[line], 36.0, 1000) {
            assert!(glyph.coverage.iter().all(|&a| a == 0));
        }
    }
}
