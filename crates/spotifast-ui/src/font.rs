//! Embedded crisp bitmap font: a 5x7 pixel font covering printable ASCII
//! (32..=126) plus Latin-1 fallbacks, baked once into an 8x16-cell RGBA atlas
//! at startup (zero disk I/O).
//!
//! The atlas texture uses [`ATLAS_TEXTURE_ID`] (id 1) and is uploaded through
//! [`crate::app::SpotifastApp::take_pending_texture_uploads`]. Glyph quads are
//! emitted as [`DrawKind::GlyphRect`](crate::draw_list::DrawKind::GlyphRect)
//! commands; the renderer samples the atlas with nearest-neighbor filtering and
//! tints the glyph with the command color.

use std::sync::OnceLock;

use spotifast_codec::image::RgbaImage;

use crate::draw_list::{DrawCmd, DrawList};

/// Texture registry id reserved for the glyph atlas.
pub const ATLAS_TEXTURE_ID: u32 = 1;
/// Width of one glyph cell in the atlas, in texels.
pub const GLYPH_W: u32 = 8;
/// Height of one glyph cell in the atlas, in texels.
pub const GLYPH_H: u32 = 16;
/// Horizontal pen advance per character at scale 1.0.
pub const ADVANCE: f32 = 6.0;
/// Line height at scale 1.0.
pub const LINE_HEIGHT: f32 = 16.0;

const COLS: u32 = 16;
const ROWS: u32 = 12;
const ATLAS_W: u32 = COLS * GLYPH_W; // 128
const ATLAS_H: u32 = ROWS * GLYPH_H; // 192
const ASCII_COUNT: usize = 95; // 32..=126
const LATIN1_COUNT: usize = 96; // 0xA0..=0xFF
const TOTAL_GLYPHS: usize = ASCII_COUNT + LATIN1_COUNT;

/// Printable ASCII glyphs, one entry per code point 32..=126.
///
/// Each row is a 5-bit mask; bit 4 is the leftmost pixel of the 5-wide glyph.
#[rustfmt::skip]
const ASCII_GLYPHS: [[u8; 7]; ASCII_COUNT] = [
    // 32 ' '
    [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000],
    // 33 '!'
    [0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00000, 0b00100],
    // 34 '"'
    [0b01010, 0b01010, 0b01010, 0b00000, 0b00000, 0b00000, 0b00000],
    // 35 '#'
    [0b01010, 0b01010, 0b11111, 0b01010, 0b11111, 0b01010, 0b01010],
    // 36 '$'
    [0b00100, 0b01111, 0b10100, 0b01110, 0b00101, 0b11110, 0b00100],
    // 37 '%'
    [0b11000, 0b11001, 0b00010, 0b00100, 0b01000, 0b10011, 0b00011],
    // 38 '&'
    [0b01100, 0b10010, 0b10100, 0b01000, 0b10101, 0b10010, 0b01101],
    // 39 '\''
    [0b00100, 0b00100, 0b01000, 0b00000, 0b00000, 0b00000, 0b00000],
    // 40 '('
    [0b00010, 0b00100, 0b01000, 0b01000, 0b01000, 0b00100, 0b00010],
    // 41 ')'
    [0b01000, 0b00100, 0b00010, 0b00010, 0b00010, 0b00100, 0b01000],
    // 42 '*'
    [0b00000, 0b00100, 0b10101, 0b01110, 0b10101, 0b00100, 0b00000],
    // 43 '+'
    [0b00000, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00000],
    // 44 ','
    [0b00000, 0b00000, 0b00000, 0b00000, 0b00110, 0b00100, 0b01000],
    // 45 '-'
    [0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000],
    // 46 '.'
    [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00110, 0b00110],
    // 47 '/'
    [0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000],
    // 48 '0'
    [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
    // 49 '1'
    [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
    // 50 '2'
    [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11111],
    // 51 '3'
    [0b11111, 0b00010, 0b00100, 0b00010, 0b00001, 0b10001, 0b01110],
    // 52 '4'
    [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
    // 53 '5'
    [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
    // 54 '6'
    [0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
    // 55 '7'
    [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
    // 56 '8'
    [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
    // 57 '9'
    [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100],
    // 58 ':'
    [0b00000, 0b00110, 0b00110, 0b00000, 0b00110, 0b00110, 0b00000],
    // 59 ';'
    [0b00000, 0b00110, 0b00110, 0b00000, 0b00110, 0b00100, 0b01000],
    // 60 '<'
    [0b00010, 0b00100, 0b01000, 0b10000, 0b01000, 0b00100, 0b00010],
    // 61 '='
    [0b00000, 0b00000, 0b11111, 0b00000, 0b11111, 0b00000, 0b00000],
    // 62 '>'
    [0b01000, 0b00100, 0b00010, 0b00001, 0b00010, 0b00100, 0b01000],
    // 63 '?'
    [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b00000, 0b00100],
    // 64 '@'
    [0b01110, 0b10001, 0b00001, 0b01101, 0b10101, 0b10101, 0b01110],
    // 65 'A'
    [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
    // 66 'B'
    [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
    // 67 'C'
    [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110],
    // 68 'D'
    [0b11100, 0b10010, 0b10001, 0b10001, 0b10001, 0b10010, 0b11100],
    // 69 'E'
    [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
    // 70 'F'
    [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
    // 71 'G'
    [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01111],
    // 72 'H'
    [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
    // 73 'I'
    [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
    // 74 'J'
    [0b00111, 0b00010, 0b00010, 0b00010, 0b00010, 0b10010, 0b01100],
    // 75 'K'
    [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
    // 76 'L'
    [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
    // 77 'M'
    [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
    // 78 'N'
    [0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001],
    // 79 'O'
    [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
    // 80 'P'
    [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
    // 81 'Q'
    [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
    // 82 'R'
    [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
    // 83 'S'
    [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
    // 84 'T'
    [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
    // 85 'U'
    [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
    // 86 'V'
    [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
    // 87 'W'
    [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001],
    // 88 'X'
    [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
    // 89 'Y'
    [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
    // 90 'Z'
    [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],
    // 91 '['
    [0b01110, 0b01000, 0b01000, 0b01000, 0b01000, 0b01000, 0b01110],
    // 92 '\\'
    [0b10000, 0b01000, 0b01000, 0b00100, 0b00010, 0b00010, 0b00001],
    // 93 ']'
    [0b01110, 0b00010, 0b00010, 0b00010, 0b00010, 0b00010, 0b01110],
    // 94 '^'
    [0b00100, 0b01010, 0b10001, 0b00000, 0b00000, 0b00000, 0b00000],
    // 95 '_'
    [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b11111],
    // 96 '`'
    [0b01000, 0b00100, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000],
    // 97 'a'
    [0b00000, 0b00000, 0b01110, 0b00001, 0b01111, 0b10001, 0b01111],
    // 98 'b'
    [0b10000, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b11110],
    // 99 'c'
    [0b00000, 0b00000, 0b01110, 0b10000, 0b10000, 0b10001, 0b01110],
    // 100 'd'
    [0b00001, 0b00001, 0b01111, 0b10001, 0b10001, 0b10001, 0b01111],
    // 101 'e'
    [0b00000, 0b00000, 0b01110, 0b10001, 0b11111, 0b10000, 0b01110],
    // 102 'f'
    [0b00110, 0b01001, 0b01000, 0b11100, 0b01000, 0b01000, 0b01000],
    // 103 'g'
    [0b00000, 0b01111, 0b10001, 0b10001, 0b01111, 0b00001, 0b01110],
    // 104 'h'
    [0b10000, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b10001],
    // 105 'i'
    [0b00100, 0b00000, 0b01100, 0b00100, 0b00100, 0b00100, 0b01110],
    // 106 'j'
    [0b00010, 0b00000, 0b00110, 0b00010, 0b00010, 0b10010, 0b01100],
    // 107 'k'
    [0b10000, 0b10000, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010],
    // 108 'l'
    [0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
    // 109 'm'
    [0b00000, 0b00000, 0b11010, 0b10101, 0b10101, 0b10101, 0b10101],
    // 110 'n'
    [0b00000, 0b00000, 0b11110, 0b10001, 0b10001, 0b10001, 0b10001],
    // 111 'o'
    [0b00000, 0b00000, 0b01110, 0b10001, 0b10001, 0b10001, 0b01110],
    // 112 'p'
    [0b00000, 0b00000, 0b11110, 0b10001, 0b11110, 0b10000, 0b10000],
    // 113 'q'
    [0b00000, 0b00000, 0b01111, 0b10001, 0b01111, 0b00001, 0b00001],
    // 114 'r'
    [0b00000, 0b00000, 0b10110, 0b11001, 0b10000, 0b10000, 0b10000],
    // 115 's'
    [0b00000, 0b00000, 0b01111, 0b10000, 0b01110, 0b00001, 0b11110],
    // 116 't'
    [0b01000, 0b01000, 0b11100, 0b01000, 0b01000, 0b01001, 0b00110],
    // 117 'u'
    [0b00000, 0b00000, 0b10001, 0b10001, 0b10001, 0b10011, 0b01101],
    // 118 'v'
    [0b00000, 0b00000, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
    // 119 'w'
    [0b00000, 0b00000, 0b10001, 0b10001, 0b10101, 0b10101, 0b01010],
    // 120 'x'
    [0b00000, 0b00000, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001],
    // 121 'y'
    [0b00000, 0b00000, 0b10001, 0b10001, 0b01111, 0b00001, 0b01110],
    // 122 'z'
    [0b00000, 0b00000, 0b11111, 0b00010, 0b00100, 0b01000, 0b11111],
    // 123 '{'
    [0b00010, 0b00100, 0b00100, 0b01000, 0b00100, 0b00100, 0b00010],
    // 124 '|'
    [0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
    // 125 '}'
    [0b01000, 0b00100, 0b00100, 0b00010, 0b00100, 0b00100, 0b01000],
    // 126 '~'
    [0b00000, 0b00000, 0b01000, 0b10101, 0b00010, 0b00000, 0b00000],
];

/// Accent decoration composited above or below a base glyph.
#[derive(Clone, Copy)]
enum Accent {
    Acute,
    Grave,
    Circumflex,
    Diaeresis,
    Tilde,
    Ring,
    Cedilla,
}

impl Accent {
    /// `(dx, dy)` pixel offsets and the anchor row inside the 8x16 cell.
    fn pixels(self) -> (&'static [(u8, u8)], usize) {
        match self {
            Accent::Acute => (&[(2, 0), (3, 0), (1, 1), (2, 1)], 2),
            Accent::Grave => (&[(1, 0), (2, 0), (2, 1), (3, 1)], 2),
            Accent::Circumflex => (&[(2, 0), (1, 1), (3, 1)], 2),
            Accent::Diaeresis => (&[(1, 0), (3, 0)], 2),
            Accent::Tilde => (&[(0, 1), (1, 0), (2, 0), (3, 1)], 2),
            Accent::Ring => (&[(2, 0), (1, 1), (3, 1), (2, 2)], 1),
            Accent::Cedilla => (&[(2, 0), (2, 1), (1, 2)], 12),
        }
    }
}

/// Maps a Latin-1 character onto a base ASCII glyph plus optional accent.
fn latin1_base(ch: char) -> (char, Option<Accent>) {
    use Accent::*;
    match ch {
        'À' => ('A', Some(Grave)),
        'Á' => ('A', Some(Acute)),
        'Â' => ('A', Some(Circumflex)),
        'Ã' => ('A', Some(Tilde)),
        'Ä' => ('A', Some(Diaeresis)),
        'Å' => ('A', Some(Ring)),
        'Æ' => ('A', None),
        'Ç' => ('C', Some(Cedilla)),
        'È' => ('E', Some(Grave)),
        'É' => ('E', Some(Acute)),
        'Ê' => ('E', Some(Circumflex)),
        'Ë' => ('E', Some(Diaeresis)),
        'Ì' => ('I', Some(Grave)),
        'Í' => ('I', Some(Acute)),
        'Î' => ('I', Some(Circumflex)),
        'Ï' => ('I', Some(Diaeresis)),
        'Ñ' => ('N', Some(Tilde)),
        'Ò' => ('O', Some(Grave)),
        'Ó' => ('O', Some(Acute)),
        'Ô' => ('O', Some(Circumflex)),
        'Õ' => ('O', Some(Tilde)),
        'Ö' => ('O', Some(Diaeresis)),
        'Ø' => ('O', None),
        'Ù' => ('U', Some(Grave)),
        'Ú' => ('U', Some(Acute)),
        'Û' => ('U', Some(Circumflex)),
        'Ü' => ('U', Some(Diaeresis)),
        'Ý' => ('Y', Some(Acute)),
        'ß' => ('s', None),
        'à' => ('a', Some(Grave)),
        'á' => ('a', Some(Acute)),
        'â' => ('a', Some(Circumflex)),
        'ã' => ('a', Some(Tilde)),
        'ä' => ('a', Some(Diaeresis)),
        'å' => ('a', Some(Ring)),
        'æ' => ('a', None),
        'ç' => ('c', Some(Cedilla)),
        'è' => ('e', Some(Grave)),
        'é' => ('e', Some(Acute)),
        'ê' => ('e', Some(Circumflex)),
        'ë' => ('e', Some(Diaeresis)),
        'ì' => ('i', Some(Grave)),
        'í' => ('i', Some(Acute)),
        'î' => ('i', Some(Circumflex)),
        'ï' => ('i', Some(Diaeresis)),
        'ñ' => ('n', Some(Tilde)),
        'ò' => ('o', Some(Grave)),
        'ó' => ('o', Some(Acute)),
        'ô' => ('o', Some(Circumflex)),
        'õ' => ('o', Some(Tilde)),
        'ö' => ('o', Some(Diaeresis)),
        'ø' => ('o', None),
        'ù' => ('u', Some(Grave)),
        'ú' => ('u', Some(Acute)),
        'û' => ('u', Some(Circumflex)),
        'ü' => ('u', Some(Diaeresis)),
        'ý' => ('y', Some(Acute)),
        'ÿ' => ('y', Some(Diaeresis)),
        '¡' => ('!', None),
        '¿' => ('?', None),
        '«' => ('<', None),
        '»' => ('>', None),
        '×' => ('x', None),
        '÷' => ('/', None),
        '´' => ('\'', None),
        '¨' => ('"', None),
        '¸' => (',', None),
        '¹' => ('1', None),
        '²' => ('2', None),
        '³' => ('3', None),
        'µ' => ('u', None),
        '¶' => ('P', None),
        '§' => ('S', None),
        '©' => ('c', None),
        '®' => ('r', None),
        '¬' => ('-', None),
        '±' => ('+', None),
        'ª' => ('a', None),
        'º' => ('o', None),
        'Ð' => ('D', None),
        'ð' => ('d', None),
        'Þ' => ('P', None),
        'þ' => ('p', None),
        _ => ('?', None),
    }
}

/// ASCII row masks for a base character (space when unsupported).
fn ascii_rows(ch: char) -> [u8; 7] {
    let code = ch as usize;
    if (32..=126).contains(&code) {
        ASCII_GLYPHS[code - 32]
    } else {
        ASCII_GLYPHS[0]
    }
}

/// Rasterizes one character into an 8x16 alpha cell (indexed `[y][x]`).
fn cell_for(ch: char) -> [[u8; 8]; 16] {
    let mut cell = [[0u8; 8]; 16];
    let rows = match ch {
        '°' => [0b01100, 0b10010, 0b10010, 0b01100, 0, 0, 0],
        '·' => [0, 0, 0, 0b00100, 0, 0, 0],
        _ => ascii_rows(if ch.is_ascii() { ch } else { latin1_base(ch).0 }),
    };
    for (r, bits) in rows.iter().enumerate() {
        for c in 0..5 {
            if bits & (1 << (4 - c)) != 0 {
                cell[4 + r][1 + c] = 255;
            }
        }
    }
    if !ch.is_ascii() {
        if let (_, Some(accent)) = latin1_base(ch) {
            let (pixels, anchor) = accent.pixels();
            for &(dx, dy) in pixels {
                cell[anchor + dy as usize][1 + dx as usize] = 255;
            }
        }
    }
    cell
}

/// Slot index for a character, or `None` when the font has no cell for it.
fn char_slot(ch: char) -> Option<usize> {
    let code = ch as usize;
    if (32..=126).contains(&code) {
        Some(code - 32)
    } else if (0xA0..=0xFF).contains(&code) {
        Some(ASCII_COUNT + code - 0xA0)
    } else {
        None
    }
}

/// Character stored in an atlas slot (used for tests and atlas assembly).
fn slot_char(slot: usize) -> char {
    if slot < ASCII_COUNT {
        char::from_u32(32 + slot as u32).unwrap_or('?')
    } else {
        char::from_u32(0xA0 + (slot - ASCII_COUNT) as u32).unwrap_or('?')
    }
}

fn build_atlas() -> RgbaImage {
    let mut img = RgbaImage::new(ATLAS_W, ATLAS_H);
    for slot in 0..TOTAL_GLYPHS {
        let ch = slot_char(slot);
        let cell = cell_for(ch);
        let base_x = (slot as u32 % COLS) * GLYPH_W;
        let base_y = (slot as u32 / COLS) * GLYPH_H;
        for (y, row) in cell.iter().enumerate() {
            for (x, &alpha) in row.iter().enumerate() {
                if alpha == 0 {
                    continue;
                }
                let px = base_x + x as u32;
                let py = base_y + y as u32;
                let i = ((py * ATLAS_W + px) * 4) as usize;
                img.pixels[i] = 255;
                img.pixels[i + 1] = 255;
                img.pixels[i + 2] = 255;
                img.pixels[i + 3] = alpha;
            }
        }
    }
    img
}

/// Returns the shared glyph atlas (built once, zero disk I/O).
pub fn atlas_image() -> &'static RgbaImage {
    static ATLAS: OnceLock<RgbaImage> = OnceLock::new();
    ATLAS.get_or_init(build_atlas)
}

/// Normalized atlas UV rectangle for a character slot.
fn slot_uv(slot: usize) -> (f32, f32, f32, f32) {
    let col = (slot as u32 % COLS) as f32;
    let row = (slot as u32 / COLS) as f32;
    (
        col * GLYPH_W as f32 / ATLAS_W as f32,
        row * GLYPH_H as f32 / ATLAS_H as f32,
        GLYPH_W as f32 / ATLAS_W as f32,
        GLYPH_H as f32 / ATLAS_H as f32,
    )
}

/// Width in pixels of `text` at `scale` (newlines reset the pen but do not
/// reduce the measured width of their line; the result is the widest line).
pub fn measure_text(text: &str, scale: f32) -> f32 {
    if scale <= 0.0 {
        return 0.0;
    }
    let mut widest: f32 = 0.0;
    let mut line: f32 = 0.0;
    for ch in text.chars() {
        if ch == '\n' {
            widest = widest.max(line);
            line = 0.0;
        } else if char_slot(ch).is_some() {
            line += ADVANCE * scale;
        }
    }
    widest.max(line)
}

/// Height of a single line of text at `scale`.
pub fn line_height(scale: f32) -> f32 {
    LINE_HEIGHT * scale
}

/// Appends text glyphs to `dl` starting at `(x, y)` (top-left of the line).
///
/// `max_width` clips the run horizontally (`<= 0.0` means unlimited). The
/// current (last pushed) clip of `dl` is applied to every glyph.
pub fn push_text(
    dl: &mut DrawList,
    x: f32,
    y: f32,
    text: &str,
    scale: f32,
    color: u32,
    max_width: f32,
) {
    if scale <= 0.0 {
        return;
    }
    let advance = ADVANCE * scale;
    let limit = if max_width > 0.0 {
        x + max_width
    } else {
        f32::INFINITY
    };
    let clip = dl.current_clip_idx();
    let mut pen_x = x;
    let mut pen_y = y;
    for ch in text.chars() {
        match ch {
            '\n' => {
                pen_x = x;
                pen_y += LINE_HEIGHT * scale;
            }
            '\r' => {}
            _ => {
                let Some(slot) = char_slot(ch) else {
                    continue;
                };
                if pen_x + advance > limit {
                    return;
                }
                let uv = slot_uv(slot);
                let mut cmd = DrawCmd::glyph(
                    pen_x,
                    pen_y,
                    GLYPH_W as f32 * scale,
                    GLYPH_H as f32 * scale,
                    ATLAS_TEXTURE_ID,
                    uv,
                    color,
                );
                cmd.clip_idx = clip;
                dl.push(cmd);
                pen_x += advance;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::draw_list::DrawKind;

    fn slot_alpha_count(ch: char) -> usize {
        let cell = cell_for(ch);
        cell.iter().flatten().filter(|&&a| a > 0).count()
    }

    #[test]
    fn atlas_has_expected_dimensions_and_covers_ascii() {
        let atlas = atlas_image();
        assert_eq!((atlas.width, atlas.height), (ATLAS_W, ATLAS_H));
        assert_eq!(atlas.pixels.len(), (ATLAS_W * ATLAS_H * 4) as usize);
        for code in 32..=126u32 {
            let ch = char::from_u32(code).unwrap();
            let count = slot_alpha_count(ch);
            if ch == ' ' {
                assert_eq!(count, 0, "space must be blank");
            } else {
                assert!(count > 0, "missing glyph for {ch:?}");
            }
        }
        // Latin-1 fallbacks exist for accented letters and symbols.
        for ch in ['é', 'ñ', 'ü', 'ß', '°', '·', '×'] {
            assert!(slot_alpha_count(ch) > 0, "missing latin-1 fallback {ch:?}");
        }
        // The accent really does add pixels over the base letter.
        assert!(slot_alpha_count('é') > slot_alpha_count('e'));
    }

    #[test]
    fn measure_text_is_linear_in_scale() {
        assert_eq!(measure_text("abc", 1.0), 3.0 * ADVANCE);
        assert_eq!(measure_text("abc", 2.0), 6.0 * ADVANCE);
        assert_eq!(measure_text("", 2.0), 0.0);
        assert_eq!(measure_text("abc", 0.0), 0.0);
        // Unsupported characters are skipped rather than counted.
        assert_eq!(measure_text("a\u{1F600}b", 1.0), 2.0 * ADVANCE);
        // Multi-line text measures the widest line.
        assert_eq!(measure_text("ab\nabcd", 1.0), 4.0 * ADVANCE);
    }

    #[test]
    fn push_text_emits_one_glyph_cmd_per_char() {
        let mut dl = DrawList::new(200, 100);
        push_text(&mut dl, 10.0, 20.0, "Hi!", 1.0, 0xFFFF_FFFF, 0.0);
        assert_eq!(dl.cmds.len(), 3);
        for (i, cmd) in dl.cmds.iter().enumerate() {
            assert_eq!(cmd.kind, DrawKind::GlyphRect.as_u32());
            assert_eq!(cmd.texture_id, ATLAS_TEXTURE_ID);
            assert_eq!(cmd.x, 10.0 + i as f32 * ADVANCE);
            assert_eq!(cmd.y, 20.0);
            assert_eq!(cmd.w, GLYPH_W as f32);
            assert_eq!(cmd.h, GLYPH_H as f32);
            assert_eq!(cmd.color0, 0xFFFF_FFFF);
        }
    }

    #[test]
    fn push_text_respects_max_width_and_clip() {
        let mut dl = DrawList::new(200, 100);
        let clip = dl.push_clip(crate::draw_list::ClipRect::new(0.0, 0.0, 50.0, 50.0));
        // 20px budget fits exactly 3 glyphs of 6px.
        push_text(&mut dl, 0.0, 0.0, "abcdef", 1.0, 0xFFFF_FFFF, 20.0);
        assert_eq!(dl.cmds.len(), 3);
        assert!(dl.cmds.iter().all(|c| c.clip_idx == clip));
    }

    #[test]
    fn push_text_at_scale_two_doubles_quads() {
        let mut dl = DrawList::new(200, 100);
        push_text(&mut dl, 0.0, 0.0, "ab", 2.0, 0xFFFF_FFFF, 0.0);
        assert_eq!(dl.cmds.len(), 2);
        assert_eq!(dl.cmds[1].x, 2.0 * ADVANCE);
        assert_eq!(dl.cmds[0].w, GLYPH_W as f32 * 2.0);
        assert_eq!(dl.cmds[0].h, GLYPH_H as f32 * 2.0);
    }

    #[test]
    fn newline_moves_pen_to_next_line() {
        let mut dl = DrawList::new(200, 100);
        push_text(&mut dl, 5.0, 5.0, "a\nb", 1.0, 0xFFFF_FFFF, 0.0);
        assert_eq!(dl.cmds.len(), 2);
        assert_eq!(dl.cmds[1].x, 5.0);
        assert_eq!(dl.cmds[1].y, 5.0 + LINE_HEIGHT);
    }
}
