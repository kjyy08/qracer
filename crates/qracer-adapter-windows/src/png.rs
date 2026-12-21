//! A small PNG encoder for screenshots: 8-bit RGBA, filter 0, zlib with
//! stored (uncompressed) deflate blocks. No dependency and no Windows
//! call, so it is tested on every OS. The files are larger than
//! compressed ones; evidence keeps them as they are.

/// Top-down BGRA pixels.
pub struct Capture {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

impl Capture {
    /// The part at (`x`, `y`) of size `width` x `height`, clipped to the
    /// image.
    pub fn crop(&self, x: i32, y: i32, width: i32, height: i32) -> Option<Capture> {
        let x0 = x.clamp(0, self.width as i32) as u32;
        let y0 = y.clamp(0, self.height as i32) as u32;
        let x1 = x.saturating_add(width).clamp(0, self.width as i32) as u32;
        let y1 = y.saturating_add(height).clamp(0, self.height as i32) as u32;
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        let row = self.width as usize * 4;
        let mut bgra = Vec::with_capacity(((x1 - x0) * (y1 - y0) * 4) as usize);
        for line in y0..y1 {
            let start = line as usize * row + x0 as usize * 4;
            bgra.extend_from_slice(&self.bgra[start..start + (x1 - x0) as usize * 4]);
        }
        Some(Capture {
            width: x1 - x0,
            height: y1 - y0,
            bgra,
        })
    }
}

/// Encodes top-down BGRA rows (as GDI DIB sections hold them) as PNG.
/// `opaque` sets every alpha to 255: GDI leaves alpha undefined.
pub fn encode_bgra(width: u32, height: u32, bgra: &[u8], opaque: bool) -> Vec<u8> {
    let row = width as usize * 4;
    assert_eq!(bgra.len(), row * height as usize, "pixel buffer size");
    let mut raw = Vec::with_capacity((row + 1) * height as usize);
    for line in bgra.chunks_exact(row.max(1)).take(height as usize) {
        raw.push(0); // filter: none
        for pixel in line.chunks_exact(4) {
            raw.extend_from_slice(&[
                pixel[2],
                pixel[1],
                pixel[0],
                if opaque { 255 } else { pixel[3] },
            ]);
        }
    }
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut header = Vec::with_capacity(13);
    header.extend_from_slice(&width.to_be_bytes());
    header.extend_from_slice(&height.to_be_bytes());
    header.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA, no interlace
    chunk(&mut png, b"IHDR", &header);
    chunk(&mut png, b"IDAT", &zlib_stored(&raw));
    chunk(&mut png, b"IEND", &[]);
    png
}

fn chunk(png: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    png.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = png.len();
    png.extend_from_slice(kind);
    png.extend_from_slice(data);
    let crc = crc32(&png[start..]);
    png.extend_from_slice(&crc.to_be_bytes());
}

/// zlib stream of stored deflate blocks (at most 65535 bytes each).
fn zlib_stored(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    let mut blocks = data.chunks(65_535).peekable();
    if blocks.peek().is_none() {
        out.extend_from_slice(&[1, 0, 0, 0xFF, 0xFF]);
    }
    while let Some(block) = blocks.next() {
        out.push(u8::from(blocks.peek().is_none()));
        let len = block.len() as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(block);
    }
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

pub fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for chunk in data.chunks(5552) {
        for &byte in chunk {
            a += u32::from(byte);
            b += a;
        }
        a %= 65_521;
        b %= 65_521;
    }
    (b << 16) | a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksums_match_known_values() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b"IEND"), 0xAE42_6082);
        assert_eq!(adler32(b"Wikipedia"), 0x11E6_0398);
        assert_eq!(adler32(&[]), 1);
    }

    /// Decodes what [`encode_bgra`] writes: stored blocks only.
    fn decode(png: &[u8]) -> (u32, u32, Vec<u8>) {
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        let mut at = 8;
        let (mut width, mut height, mut idat) = (0, 0, Vec::new());
        while at < png.len() {
            let len = u32::from_be_bytes(png[at..at + 4].try_into().unwrap()) as usize;
            let kind = &png[at + 4..at + 8];
            let data = &png[at + 8..at + 8 + len];
            let crc = u32::from_be_bytes(png[at + 8 + len..at + 12 + len].try_into().unwrap());
            assert_eq!(crc, crc32(&png[at + 4..at + 8 + len]), "chunk crc");
            match kind {
                b"IHDR" => {
                    width = u32::from_be_bytes(data[0..4].try_into().unwrap());
                    height = u32::from_be_bytes(data[4..8].try_into().unwrap());
                    assert_eq!(&data[8..], &[8, 6, 0, 0, 0]);
                }
                b"IDAT" => idat.extend_from_slice(data),
                b"IEND" => assert!(data.is_empty()),
                other => panic!("unexpected chunk {other:?}"),
            }
            at += 12 + len;
        }
        assert_eq!(&idat[..2], &[0x78, 0x01]);
        let mut raw = Vec::new();
        let mut pos = 2;
        loop {
            let last = idat[pos] == 1;
            let len = u16::from_le_bytes([idat[pos + 1], idat[pos + 2]]);
            let nlen = u16::from_le_bytes([idat[pos + 3], idat[pos + 4]]);
            assert_eq!(len, !nlen);
            raw.extend_from_slice(&idat[pos + 5..pos + 5 + len as usize]);
            pos += 5 + len as usize;
            if last {
                break;
            }
        }
        let adler = u32::from_be_bytes(idat[pos..pos + 4].try_into().unwrap());
        assert_eq!(adler, adler32(&raw));
        (width, height, raw)
    }

    #[test]
    fn pixels_round_trip_as_rgba_rows() {
        // 2x2: blue, green / red, white, in BGRA.
        let bgra = [
            255, 0, 0, 7, 0, 255, 0, 7, //
            0, 0, 255, 7, 255, 255, 255, 7,
        ];
        let (width, height, raw) = decode(&encode_bgra(2, 2, &bgra, true));
        assert_eq!((width, height), (2, 2));
        assert_eq!(
            raw,
            vec![
                0, 0, 0, 255, 255, 0, 255, 0, 255, //
                0, 255, 0, 0, 255, 255, 255, 255, 255,
            ]
        );
        let (_, _, raw) = decode(&encode_bgra(2, 2, &bgra, false));
        assert_eq!(raw[4], 7, "alpha kept");
    }

    #[test]
    fn crops_are_clipped_to_the_image() {
        // 3x2, each pixel's blue channel is its index.
        let bgra: Vec<u8> = (0..6u8).flat_map(|i| [i, 0, 0, 255]).collect();
        let image = Capture {
            width: 3,
            height: 2,
            bgra,
        };
        let part = image.crop(1, 0, 2, 2).unwrap();
        assert_eq!((part.width, part.height), (2, 2));
        let blues: Vec<u8> = part.bgra.chunks(4).map(|p| p[0]).collect();
        assert_eq!(blues, vec![1, 2, 4, 5]);
        let clipped = image.crop(-5, 1, 100, 100).unwrap();
        assert_eq!((clipped.width, clipped.height), (3, 1));
        assert!(image.crop(3, 0, 1, 1).is_none());
        assert!(image.crop(0, 0, 0, 1).is_none());
        // Offsets near the integer limit clip instead of overflowing.
        let edge = image.crop(1, 1, i32::MAX, i32::MAX).unwrap();
        assert_eq!((edge.width, edge.height), (2, 1));
    }

    #[test]
    fn large_images_span_several_stored_blocks() {
        let (w, h) = (300, 120); // 120 rows of 1201 bytes > 65535
        let bgra: Vec<u8> = (0..w * h * 4).map(|i| (i % 251) as u8).collect();
        let (width, height, raw) = decode(&encode_bgra(w, h, &bgra, false));
        assert_eq!((width, height), (w, h));
        assert_eq!(raw.len(), (w as usize * 4 + 1) * h as usize);
        assert_eq!(raw[1], bgra[2]);
    }
}
