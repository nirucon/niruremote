//! Pixel conversion between the X server's BGRx and the encoder's 4:2:0
//! planes (BT.601, limited range, which every H.264 decoder assumes when
//! the stream does not say otherwise). Only damaged rectangles are
//! converted, so a small change costs a small conversion.

use crate::proto::Rect;

/// A planar I420 picture. Width and height are even.
#[derive(Clone, Debug)]
pub struct Yuv420 {
    pub width: u32,
    pub height: u32,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

impl Yuv420 {
    pub fn new(width: u32, height: u32) -> Yuv420 {
        let width = (width + 1) & !1;
        let height = (height + 1) & !1;
        let luma = (width * height) as usize;
        Yuv420 {
            width,
            height,
            y: vec![16; luma],
            u: vec![128; luma / 4],
            v: vec![128; luma / 4],
        }
    }

    pub fn y_stride(&self) -> usize {
        self.width as usize
    }

    pub fn uv_stride(&self) -> usize {
        self.width as usize / 2
    }
}

/// Round a rectangle out to even coordinates inside `width` x `height`.
pub fn even_rect(rect: Rect, width: u32, height: u32) -> Rect {
    let x = rect.x & !1;
    let y = rect.y & !1;
    let right = ((rect.right() + 1) & !1).min(width & !1);
    let bottom = ((rect.bottom() + 1) & !1).min(height & !1);
    if right <= x || bottom <= y {
        return Rect::default();
    }
    Rect::new(x, y, right - x, bottom - y)
}

#[inline(always)]
fn luma(r: i32, g: i32, b: i32) -> u8 {
    (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16) as u8
}

/// Convert `rect` of a BGRx image (`stride` bytes per row, origin at the
/// image's top left) into `out`. Pixels outside the source (padding to an
/// even size) repeat the last column/row.
pub fn bgrx_to_i420(
    src: &[u8],
    stride: usize,
    src_w: u32,
    src_h: u32,
    rect: Rect,
    out: &mut Yuv420,
) {
    let rect = even_rect(rect, out.width, out.height);
    if rect.is_empty() || src_w == 0 || src_h == 0 {
        return;
    }
    let y_stride = out.y_stride();
    let uv_stride = out.uv_stride();
    let last_x = src_w as usize - 1;
    let last_y = src_h as usize - 1;
    let mut y = rect.y as usize;
    while y < rect.bottom() as usize {
        let row0 = y.min(last_y) * stride;
        let row1 = (y + 1).min(last_y) * stride;
        let mut x = rect.x as usize;
        while x < rect.right() as usize {
            let x0 = x.min(last_x) * 4;
            let x1 = (x + 1).min(last_x) * 4;
            let mut sum_r = 0i32;
            let mut sum_g = 0i32;
            let mut sum_b = 0i32;
            for (dy, row) in [(0usize, row0), (1, row1)] {
                for (dx, column) in [(0usize, x0), (1, x1)] {
                    let pixel = row + column;
                    let b = src[pixel] as i32;
                    let g = src[pixel + 1] as i32;
                    let r = src[pixel + 2] as i32;
                    out.y[(y + dy) * y_stride + x + dx] = luma(r, g, b);
                    sum_r += r;
                    sum_g += g;
                    sum_b += b;
                }
            }
            let (r, g, b) = (sum_r >> 2, sum_g >> 2, sum_b >> 2);
            let index = (y / 2) * uv_stride + x / 2;
            out.u[index] = (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128) as u8;
            out.v[index] = (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128) as u8;
            x += 2;
        }
        y += 2;
    }
}

#[inline(always)]
fn clamp(value: i32) -> u32 {
    value.clamp(0, 255) as u32
}

/// Convert `rect` of planar 4:2:0 (any strides) into 0x00RRGGBB pixels of
/// `dst` (`dst_stride` pixels per row).
#[allow(clippy::too_many_arguments)]
pub fn i420_to_xrgb(
    y_plane: &[u8],
    u_plane: &[u8],
    v_plane: &[u8],
    y_stride: usize,
    uv_stride: usize,
    rect: Rect,
    dst: &mut [u32],
    dst_stride: usize,
) {
    for row in rect.y as usize..rect.bottom() as usize {
        let y_row = &y_plane[row * y_stride..];
        let u_row = &u_plane[(row / 2) * uv_stride..];
        let v_row = &v_plane[(row / 2) * uv_stride..];
        let out = &mut dst[row * dst_stride..];
        for column in rect.x as usize..rect.right() as usize {
            let c = 298 * (y_row[column] as i32 - 16);
            let d = u_row[column / 2] as i32 - 128;
            let e = v_row[column / 2] as i32 - 128;
            let r = clamp((c + 409 * e + 128) >> 8);
            let g = clamp((c - 100 * d - 208 * e + 128) >> 8);
            let b = clamp((c + 516 * d + 128) >> 8);
            out[column] = (r << 16) | (g << 8) | b;
        }
    }
}

/// Convert planar 4:2:0 into an NV12 buffer (Y plane then interleaved UV)
/// with the given pitches; used to fill hardware surfaces.
pub fn i420_to_nv12(
    src: &Yuv420,
    y_out: &mut [u8],
    y_pitch: usize,
    uv_out: &mut [u8],
    uv_pitch: usize,
) {
    let width = src.width as usize;
    let height = src.height as usize;
    for row in 0..height {
        y_out[row * y_pitch..row * y_pitch + width]
            .copy_from_slice(&src.y[row * width..row * width + width]);
    }
    let half = width / 2;
    for row in 0..height / 2 {
        let out = &mut uv_out[row * uv_pitch..row * uv_pitch + width];
        let u = &src.u[row * half..row * half + half];
        let v = &src.v[row * half..row * half + half];
        for column in 0..half {
            out[column * 2] = u[column];
            out[column * 2 + 1] = v[column];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(width: u32, height: u32, bgrx: [u8; 4]) -> Vec<u8> {
        let mut buffer = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..width * height {
            buffer.extend_from_slice(&bgrx);
        }
        buffer
    }

    #[test]
    fn even_rect_rounds_outwards_and_clips() {
        assert_eq!(
            even_rect(Rect::new(3, 5, 2, 2), 100, 100),
            Rect::new(2, 4, 4, 4)
        );
        assert_eq!(
            even_rect(Rect::new(97, 97, 10, 10), 100, 100),
            Rect::new(96, 96, 4, 4)
        );
        assert!(even_rect(Rect::new(200, 0, 2, 2), 100, 100).is_empty());
    }

    #[test]
    fn colours_survive_a_round_trip() {
        for colour in [
            [0u8, 0, 0, 0],
            [255, 255, 255, 0],
            [0, 0, 255, 0],
            [0, 255, 0, 0],
            [255, 0, 0, 0],
            [40, 120, 200, 0],
        ] {
            let source = solid(16, 16, colour);
            let mut yuv = Yuv420::new(16, 16);
            bgrx_to_i420(&source, 64, 16, 16, Rect::new(0, 0, 16, 16), &mut yuv);
            let mut out = vec![0u32; 256];
            i420_to_xrgb(
                &yuv.y,
                &yuv.u,
                &yuv.v,
                16,
                8,
                Rect::new(0, 0, 16, 16),
                &mut out,
                16,
            );
            let pixel = out[17];
            let (r, g, b) = (
                (pixel >> 16) as i32,
                ((pixel >> 8) & 255) as i32,
                (pixel & 255) as i32,
            );
            assert!(
                (r - colour[2] as i32).abs() <= 4,
                "{colour:?} -> {pixel:06x}"
            );
            assert!(
                (g - colour[1] as i32).abs() <= 4,
                "{colour:?} -> {pixel:06x}"
            );
            assert!(
                (b - colour[0] as i32).abs() <= 4,
                "{colour:?} -> {pixel:06x}"
            );
        }
    }

    #[test]
    fn only_the_rect_is_converted_and_odd_sizes_are_padded() {
        let source = solid(15, 9, [255, 255, 255, 0]);
        let mut yuv = Yuv420::new(15, 9);
        assert_eq!((yuv.width, yuv.height), (16, 10));
        bgrx_to_i420(&source, 60, 15, 9, Rect::new(14, 8, 1, 1), &mut yuv);
        assert_eq!(yuv.y[0], 16, "outside the rect stays untouched");
        assert_eq!(yuv.y[9 * 16 + 15], 235, "padding repeats the edge");
    }

    #[test]
    fn nv12_interleaves() {
        let mut yuv = Yuv420::new(4, 2);
        yuv.u = vec![1, 2];
        yuv.v = vec![3, 4];
        let mut y = vec![0u8; 8 * 2];
        let mut uv = vec![0u8; 8];
        i420_to_nv12(&yuv, &mut y, 8, &mut uv, 8);
        assert_eq!(&uv[..4], &[1, 3, 2, 4]);
    }
}
