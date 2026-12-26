//! Draws to the handheld's framebuffer.

use font8x8::{BASIC_FONTS, LATIN_FONTS, UnicodeFonts};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};

/// Width and height of a character at scale 1.
pub const GLYPH: usize = 8;

/// An image of 0xRRGGBB pixels.
pub struct Canvas {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u32>,
}

impl Canvas {
    pub fn new(width: usize, height: usize, color: u32) -> Self {
        Self {
            width,
            height,
            pixels: vec![color; width * height],
        }
    }

    /// Fill a rectangle, ignoring any part outside the image.
    pub fn rect(&mut self, x: usize, y: usize, width: usize, height: usize, color: u32) {
        let right = (x + width).min(self.width);
        if x >= right {
            return;
        }
        for row in y..(y + height).min(self.height) {
            self.pixels[row * self.width + x..row * self.width + right].fill(color);
        }
    }

    pub fn text(&mut self, x: usize, y: usize, scale: usize, color: u32, text: &str) {
        for (index, character) in text.chars().enumerate() {
            let glyph = BASIC_FONTS
                .get(character)
                .or_else(|| LATIN_FONTS.get(character))
                .or_else(|| BASIC_FONTS.get('?'))
                .unwrap_or_default();
            for (row, bits) in glyph.iter().enumerate() {
                for column in (0..GLYPH).filter(|column| bits >> column & 1 == 1) {
                    let left = x + (index * GLYPH + column) * scale;
                    self.rect(left, y + row * scale, scale, scale, color);
                }
            }
        }
    }
}

/// Split text into lines of at most `columns` characters, preferring to break at spaces.
pub fn wrap(text: &str, columns: usize) -> Vec<String> {
    let columns = columns.max(1);
    let mut lines = Vec::new();
    for line in text.lines() {
        let mut rest: Vec<char> = line.chars().collect();
        while rest.len() > columns {
            let space = rest[..=columns].iter().rposition(|c| *c == ' ');
            let end = space.filter(|end| *end > 0).unwrap_or(columns);
            lines.push(rest[..end].iter().collect());
            rest.drain(..end + usize::from(rest[end] == ' '));
        }
        lines.push(rest.into_iter().collect());
    }
    lines
}

pub struct Screen {
    framebuffer: Option<File>,
    pub width: usize,
    pub height: usize,
    /// Bytes per row in the framebuffer.
    stride: usize,
    bytes: usize,
    /// The framebuffer holds several screens, and another program may have left any of
    /// them showing, so each is drawn.
    pages: usize,
}

fn parse_pair(text: &str, separator: char) -> Option<(usize, usize)> {
    let (a, b) = text.trim().split_once(separator)?;
    let digits = |s: &str| {
        let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
        s[..end].parse().ok().filter(|n| *n > 0)
    };
    Some((digits(a)?, digits(b)?))
}

impl Screen {
    pub fn open() -> Self {
        let read = |name: &str| fs::read_to_string(format!("/sys/class/graphics/fb0/{name}")).ok();
        let bits: usize = read("bits_per_pixel")
            .and_then(|text| text.trim().parse().ok())
            .unwrap_or(32);
        let bytes = if bits == 16 { 2 } else { 4 };
        let virtual_size = read("virtual_size").and_then(|text| parse_pair(&text, ','));
        // For example "U:640x480p-60".
        let mode = read("modes").and_then(|text| {
            let mode = text.lines().next()?.split_once(':')?.1.to_string();
            parse_pair(&mode, 'x')
        });
        let (virtual_width, virtual_height) = virtual_size.unwrap_or((640, 480));
        let (width, height) = mode
            .filter(|(w, h)| *w <= virtual_width && *h <= virtual_height)
            .unwrap_or((virtual_width, virtual_height.min(480)));
        let stride = read("stride")
            .and_then(|text| text.trim().parse().ok())
            .filter(|stride| *stride >= width * bytes)
            .unwrap_or(virtual_width * bytes);
        Self {
            framebuffer: OpenOptions::new().write(true).open("/dev/fb0").ok(),
            width,
            height,
            stride,
            bytes,
            pages: (virtual_height / height).max(1),
        }
    }

    pub fn show(&mut self, canvas: &Canvas) {
        let Some(framebuffer) = self.framebuffer.as_mut() else {
            return;
        };
        let data = encode(canvas, self.stride, self.bytes);
        let result: io::Result<()> = (|| {
            for page in 0..self.pages {
                framebuffer.seek(SeekFrom::Start((page * data.len()) as u64))?;
                framebuffer.write_all(&data)?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            eprintln!("Could not draw to the screen: {error}");
        }
    }
}

/// Convert to framebuffer bytes, rotated because the handheld's panel is upside down.
fn encode(canvas: &Canvas, stride: usize, bytes: usize) -> Vec<u8> {
    let mut data = vec![0; stride * canvas.height];
    for (y, row) in canvas.pixels.chunks(canvas.width).rev().enumerate() {
        for (x, color) in row.iter().rev().enumerate() {
            let offset = y * stride + x * bytes;
            if bytes == 2 {
                let packed = (color >> 8 & 0xF800) | (color >> 5 & 0x07E0) | (color >> 3 & 0x001F);
                data[offset..offset + 2].copy_from_slice(&(packed as u16).to_le_bytes());
            } else {
                data[offset..offset + 4].copy_from_slice(&(color | 0xFF00_0000).to_le_bytes());
            }
        }
    }
    data
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_the_image_for_the_handheld() {
        let mut canvas = Canvas::new(4, 2, 0);
        canvas.rect(0, 0, 1, 1, 0xFF8000);
        let data = encode(&canvas, 20, 4);
        assert_eq!(data.len(), 40);
        assert_eq!(data[20 + 12..20 + 16], [0x00, 0x80, 0xFF, 0xFF]);
        assert_eq!(data[..4], [0, 0, 0, 0xFF]);
        let data = encode(&canvas, 8, 2);
        assert_eq!(data[14..16], 0xFC00u16.to_le_bytes());
    }

    #[test]
    fn drawing_outside_the_image_is_ignored() {
        let mut canvas = Canvas::new(20, 10, 0);
        canvas.text(0, 5, 2, 1, "Pok\u{e9}mon \u{30dd}\u{1f600}");
        canvas.rect(50, 50, 5, 5, 1);
        assert!(canvas.pixels.contains(&1));
    }

    #[test]
    fn wraps_at_spaces_and_splits_long_words() {
        assert_eq!(wrap("one two three", 7), ["one two", "three"]);
        assert_eq!(wrap("abcdefgh", 3), ["abc", "def", "gh"]);
        assert_eq!(wrap("a\nb", 5), ["a", "b"]);
        assert_eq!(parse_pair("640x480p-60", 'x'), Some((640, 480)));
        assert_eq!(parse_pair("640,0", ','), None);
    }
}
