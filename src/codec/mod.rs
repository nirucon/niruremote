//! Video codecs behind two small traits, so the streamer and the viewer do
//! not care whether a GPU or the CPU does the work.
//!
//! Encoders take a 4:2:0 picture and give back one H.264 access unit in
//! Annex B form (start codes, SPS/PPS before every key frame). Decoders
//! take such access units and expose the decoded planes.
//!
//! Selection (`NIRUREMOTE_ENCODER` / `NIRUREMOTE_DECODER` = `auto`,
//! `vaapi` or `software`): VA-API when the driver offers H.264 for the
//! job, else OpenH264 compiled into the binary.

pub mod h264parse;
pub mod soft;
pub mod vaapi;

use crate::convert::Yuv420;

pub struct Encoded {
    pub data: Vec<u8>,
    pub key: bool,
}

pub trait VideoEncoder: Send {
    /// Short name for stats: `vaapi-h264`, `openh264`.
    fn name(&self) -> String;
    fn encode(&mut self, picture: &Yuv420, force_key: bool) -> Result<Encoded, String>;
    /// New target bitrate (bits per second) and frame rate.
    fn set_rate(&mut self, bitrate: u32, fps: u32);
}

/// A decoded picture: borrowed 4:2:0 planes valid until the next decode.
pub struct Planes<'a> {
    pub width: u32,
    pub height: u32,
    pub y: &'a [u8],
    pub u: &'a [u8],
    pub v: &'a [u8],
    pub y_stride: usize,
    pub uv_stride: usize,
}

pub trait VideoDecoder: Send {
    fn name(&self) -> String;
    /// Decode one access unit; `Ok(None)` when it produced no picture.
    fn decode(&mut self, data: &[u8]) -> Result<Option<Planes<'_>>, String>;
}

fn choice(variable: &str) -> String {
    std::env::var(variable)
        .unwrap_or_else(|_| "auto".into())
        .to_ascii_lowercase()
}

pub fn new_encoder(
    width: u32,
    height: u32,
    bitrate: u32,
    fps: u32,
) -> Result<Box<dyn VideoEncoder>, String> {
    let wanted = choice("NIRUREMOTE_ENCODER");
    if wanted != "software" {
        match vaapi::Encoder::open(width, height, bitrate, fps) {
            Ok(encoder) => return Ok(Box::new(encoder)),
            Err(error) if wanted == "vaapi" => return Err(format!("VA-API encoder: {error}")),
            Err(_) => {}
        }
    }
    Ok(Box::new(soft::Encoder::new(width, height, bitrate, fps)?))
}

pub fn new_decoder(width: u32, height: u32) -> Result<Box<dyn VideoDecoder>, String> {
    let wanted = choice("NIRUREMOTE_DECODER");
    if wanted != "software" {
        match vaapi::Decoder::open(width, height) {
            Ok(decoder) => return Ok(Box::new(decoder)),
            Err(error) if wanted == "vaapi" => return Err(format!("VA-API decoder: {error}")),
            Err(_) => {}
        }
    }
    Ok(Box::new(soft::Decoder::new()?))
}

/// What this machine can do, for `doctor` and the probe.
pub fn describe() -> Vec<(String, String)> {
    let mut out = Vec::new();
    match vaapi::probe() {
        Ok(text) => out.push(("vaapi".into(), text)),
        Err(error) => out.push(("vaapi".into(), format!("unavailable: {error}"))),
    }
    out.push(("software".into(), "OpenH264 (built in)".into()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convert::bgrx_to_i420;
    use crate::proto::Rect;

    /// Encode a moving pattern in software and decode it again.
    #[test]
    fn software_round_trip() {
        let (width, height) = (320u32, 240u32);
        let mut encoder = soft::Encoder::new(width, height, 1_000_000, 30).unwrap();
        let mut decoder = soft::Decoder::new().unwrap();
        let mut picture = Yuv420::new(width, height);
        let mut image = vec![0u8; (width * height * 4) as usize];
        let mut decoded_frames = 0;
        for frame in 0..10u32 {
            for (index, pixel) in image.chunks_exact_mut(4).enumerate() {
                let x = index as u32 % width;
                let shade = if (x + frame * 8) % 64 < 32 { 230 } else { 20 };
                pixel.copy_from_slice(&[shade, shade, shade, 0]);
            }
            bgrx_to_i420(
                &image,
                width as usize * 4,
                width,
                height,
                Rect::new(0, 0, width, height),
                &mut picture,
            );
            let encoded = encoder.encode(&picture, frame == 0).unwrap();
            assert_eq!(encoded.key, frame == 0, "frame {frame}");
            assert!(!encoded.data.is_empty());
            if let Some(planes) = decoder.decode(&encoded.data).unwrap() {
                assert_eq!((planes.width, planes.height), (width, height));
                let expected = picture.y[100];
                let got = planes.y[100];
                assert!(
                    (expected as i32 - got as i32).abs() < 40,
                    "{expected} vs {got}"
                );
                decoded_frames += 1;
            }
            if frame == 5 {
                encoder.set_rate(300_000, 10);
            }
        }
        assert_eq!(decoded_frames, 10);
    }
}
