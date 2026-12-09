//! Lossless patches for regions that stopped changing: exact RGB, a
//! left-neighbour delta filter (flat UI and text compress very well after
//! it) and zstd. The viewer shows these pixels instead of the video until
//! the region changes again, so text ends up sharp even though the video is
//! 4:2:0.

use crate::proto::Rect;

const FORMAT_DELTA_ZSTD: u8 = 1;
const LEVEL: i32 = 3;

/// Compress `rect` of a BGRx image with `stride` bytes per row.
pub fn encode(src: &[u8], stride: usize, rect: Rect) -> Vec<u8> {
    let width = rect.w as usize;
    let mut raw = Vec::with_capacity(width * rect.h as usize * 3);
    for row in rect.y as usize..rect.bottom() as usize {
        let line = &src[row * stride + rect.x as usize * 4..];
        let (mut pr, mut pg, mut pb) = (0u8, 0u8, 0u8);
        for column in 0..width {
            let pixel = &line[column * 4..column * 4 + 3];
            let (b, g, r) = (pixel[0], pixel[1], pixel[2]);
            raw.push(r.wrapping_sub(pr));
            raw.push(g.wrapping_sub(pg));
            raw.push(b.wrapping_sub(pb));
            (pr, pg, pb) = (r, g, b);
        }
    }
    let mut out = vec![FORMAT_DELTA_ZSTD];
    match zstd::bulk::compress(&raw, LEVEL) {
        Ok(compressed) => out.extend_from_slice(&compressed),
        Err(_) => out.clear(),
    }
    out
}

/// Decompress a patch into 0x00RRGGBB pixels, row by row.
pub fn decode(data: &[u8], rect: Rect) -> Result<Vec<u32>, String> {
    let Some((&format, body)) = data.split_first() else {
        return Err("empty patch".into());
    };
    if format != FORMAT_DELTA_ZSTD {
        return Err(format!("unknown patch format {format}"));
    }
    let width = rect.w as usize;
    let expected = width * rect.h as usize * 3;
    if expected > 64 * 1024 * 1024 {
        return Err("patch too large".into());
    }
    let raw = zstd::bulk::decompress(body, expected).map_err(|error| error.to_string())?;
    if raw.len() != expected {
        return Err("patch has the wrong size".into());
    }
    let mut pixels = Vec::with_capacity(width * rect.h as usize);
    for line in raw.chunks_exact(width * 3) {
        let (mut r, mut g, mut b) = (0u8, 0u8, 0u8);
        for pixel in line.chunks_exact(3) {
            r = r.wrapping_add(pixel[0]);
            g = g.wrapping_add(pixel[1]);
            b = b.wrapping_add(pixel[2]);
            pixels.push(((r as u32) << 16) | ((g as u32) << 8) | b as u32);
        }
    }
    Ok(pixels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_round_trip() {
        let (width, height) = (37u32, 11u32);
        let stride = 64 * 4;
        let mut image = vec![0u8; stride * 16];
        for (index, byte) in image.iter_mut().enumerate() {
            *byte = (index * 7 % 251) as u8;
        }
        let rect = Rect::new(5, 3, width, height);
        let patch = encode(&image, stride, rect);
        let pixels = decode(&patch, rect).unwrap();
        for row in 0..height as usize {
            for column in 0..width as usize {
                let at = (row + 3) * stride + (column + 5) * 4;
                let expected = ((image[at + 2] as u32) << 16)
                    | ((image[at + 1] as u32) << 8)
                    | image[at] as u32;
                assert_eq!(pixels[row * width as usize + column], expected);
            }
        }
    }

    #[test]
    fn flat_content_compresses_hard() {
        let stride = 512 * 4;
        let image = vec![0x30u8; stride * 256];
        let patch = encode(&image, stride, Rect::new(0, 0, 512, 256));
        assert!(patch.len() < 2_000, "{}", patch.len());
    }

    #[test]
    fn corrupt_patches_are_refused() {
        let rect = Rect::new(0, 0, 4, 4);
        assert!(decode(&[], rect).is_err());
        assert!(decode(&[9, 1, 2], rect).is_err());
        assert!(decode(&[1, 1, 2, 3], rect).is_err());
        let patch = encode(&[0u8; 64], 16, rect);
        assert!(decode(&patch, Rect::new(0, 0, 8, 8)).is_err());
    }
}
