//! VA-API H.264 encode and decode, loaded at run time (`libva.so.2`,
//! `libva-drm.so.2`) so the binary runs on machines without a GPU driver.
//!
//! Placeholder until the VA-API implementation lands: every open fails and
//! the software codec is used.

use super::{Encoded, Planes, VideoDecoder, VideoEncoder};
use crate::convert::Yuv420;

pub struct Encoder;

impl Encoder {
    pub fn open(_width: u32, _height: u32, _bitrate: u32, _fps: u32) -> Result<Encoder, String> {
        Err("not built yet".into())
    }
}

impl VideoEncoder for Encoder {
    fn name(&self) -> String {
        "vaapi-h264".into()
    }
    fn encode(&mut self, _picture: &Yuv420, _force_key: bool) -> Result<Encoded, String> {
        Err("not built yet".into())
    }
    fn set_rate(&mut self, _bitrate: u32, _fps: u32) {}
}

pub struct Decoder;

impl Decoder {
    pub fn open(_width: u32, _height: u32) -> Result<Decoder, String> {
        Err("not built yet".into())
    }
}

impl VideoDecoder for Decoder {
    fn name(&self) -> String {
        "vaapi-h264".into()
    }
    fn decode(&mut self, _data: &[u8]) -> Result<Option<Planes<'_>>, String> {
        Err("not built yet".into())
    }
}

pub fn probe() -> Result<String, String> {
    Err("not built yet".into())
}
