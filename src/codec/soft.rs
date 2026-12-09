//! Software H.264 with OpenH264, compiled into the binary from source (no
//! system library, same behaviour on every distribution).
//!
//! Why OpenH264: it is small, BSD licensed, has a real-time screen content
//! mode (which detects scrolling and static background cheaply), and needs
//! no runtime dependency. x264 compresses better but would mean shipping or
//! loading GPL libx264 or all of libavcodec; for a desktop stream that is
//! refined losslessly once it stops moving, OpenH264's quality is enough
//! and its CPU cost is lower.

use super::{Encoded, Planes, VideoDecoder, VideoEncoder};
use crate::convert::Yuv420;
use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, Complexity, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, RateControlMode,
    UsageType,
};
use openh264::formats::YUVSource;

/// Encoder knobs (the defaults are what the stream uses; the benchmark
/// test compares them).
#[derive(Clone, Copy, Debug)]
pub struct Tuning {
    pub screen: bool,
    pub threads: u16,
    pub scene_change: bool,
    pub background: bool,
    pub adaptive_quant: bool,
}

impl Default for Tuning {
    fn default() -> Tuning {
        Tuning {
            // Measured at 1080p on othala (bench_encoder): the screen
            // content mode costs about 31 ms per frame against 10 ms for the
            // real-time camera mode, for frames about 2.5 times smaller.
            // The stream refines still areas losslessly anyway, so the
            // cheaper mode wins.
            screen: false,
            threads: 4,
            scene_change: true,
            background: true,
            adaptive_quant: true,
        }
    }
}

pub struct Encoder {
    inner: openh264::encoder::Encoder,
    bitrate: u32,
    fps: u32,
}

// The encoder is used from one thread at a time.
unsafe impl Send for Encoder {}

struct Source<'a>(&'a Yuv420);

impl YUVSource for Source<'_> {
    fn dimensions(&self) -> (usize, usize) {
        (self.0.width as usize, self.0.height as usize)
    }
    fn strides(&self) -> (usize, usize, usize) {
        (self.0.y_stride(), self.0.uv_stride(), self.0.uv_stride())
    }
    fn y(&self) -> &[u8] {
        &self.0.y
    }
    fn u(&self) -> &[u8] {
        &self.0.u
    }
    fn v(&self) -> &[u8] {
        &self.0.v
    }
}

impl Encoder {
    pub fn new(width: u32, height: u32, bitrate: u32, fps: u32) -> Result<Encoder, String> {
        Encoder::with_tuning(width, height, bitrate, fps, Tuning::default())
    }

    pub fn with_tuning(
        width: u32,
        height: u32,
        bitrate: u32,
        fps: u32,
        tuning: Tuning,
    ) -> Result<Encoder, String> {
        if width > 3840 || height > 2160 {
            return Err(format!(
                "OpenH264 supports up to 3840x2160, not {width}x{height}"
            ));
        }
        let threads = std::thread::available_parallelism()
            .map(|count| count.get().min(tuning.threads as usize) as u16)
            .unwrap_or(1);
        let config = EncoderConfig::new()
            .usage_type(if tuning.screen {
                UsageType::ScreenContentRealTime
            } else {
                UsageType::CameraVideoRealTime
            })
            .rate_control_mode(RateControlMode::Bitrate)
            .bitrate(BitRate::from_bps(bitrate))
            .max_frame_rate(FrameRate::from_hz(fps as f32))
            .skip_frames(false)
            .complexity(Complexity::Low)
            .intra_frame_period(IntraFramePeriod::from_num_frames(0))
            .num_threads(threads)
            .scene_change_detect(tuning.scene_change)
            .background_detection(tuning.background)
            .adaptive_quantization(tuning.adaptive_quant);
        let inner = openh264::encoder::Encoder::with_api_config(OpenH264API::from_source(), config)
            .map_err(|error| format!("OpenH264 encoder: {error}"))?;
        Ok(Encoder {
            inner,
            bitrate,
            fps,
        })
    }

    fn apply_rate(&mut self) {
        // Changing the rate in place keeps the stream going without a new
        // key frame (re-creating the encoder would cost one).
        unsafe {
            let raw = self.inner.raw_api();
            let mut info = openh264_sys2::SBitrateInfo {
                iLayer: openh264_sys2::SPATIAL_LAYER_ALL,
                iBitrate: self.bitrate as i32,
            };
            raw.set_option(
                openh264_sys2::ENCODER_OPTION_BITRATE,
                (&mut info as *mut openh264_sys2::SBitrateInfo).cast(),
            );
            let mut max = openh264_sys2::SBitrateInfo {
                iLayer: openh264_sys2::SPATIAL_LAYER_ALL,
                iBitrate: (self.bitrate as f64 * 1.5) as i32,
            };
            raw.set_option(
                openh264_sys2::ENCODER_OPTION_MAX_BITRATE,
                (&mut max as *mut openh264_sys2::SBitrateInfo).cast(),
            );
            let mut fps = self.fps as f32;
            raw.set_option(
                openh264_sys2::ENCODER_OPTION_FRAME_RATE,
                (&mut fps as *mut f32).cast(),
            );
        }
    }
}

impl VideoEncoder for Encoder {
    fn name(&self) -> String {
        "openh264".into()
    }

    fn encode(&mut self, picture: &Yuv420, force_key: bool) -> Result<Encoded, String> {
        if force_key {
            self.inner.force_intra_frame();
        }
        let stream = self
            .inner
            .encode(&Source(picture))
            .map_err(|error| format!("OpenH264 encode: {error}"))?;
        let key = matches!(stream.frame_type(), FrameType::IDR | FrameType::I);
        Ok(Encoded {
            data: stream.to_vec(),
            key,
        })
    }

    fn set_rate(&mut self, bitrate: u32, fps: u32) {
        if bitrate == self.bitrate && fps == self.fps {
            return;
        }
        self.bitrate = bitrate;
        self.fps = fps.max(1);
        self.apply_rate();
    }
}

pub struct Decoder {
    inner: openh264::decoder::Decoder,
}

unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new() -> Result<Decoder, String> {
        let inner = openh264::decoder::Decoder::new()
            .map_err(|error| format!("OpenH264 decoder: {error}"))?;
        Ok(Decoder { inner })
    }
}

impl VideoDecoder for Decoder {
    fn name(&self) -> String {
        "openh264".into()
    }

    fn decode(&mut self, data: &[u8]) -> Result<Option<Planes<'_>>, String> {
        let decoded = self
            .inner
            .decode(data)
            .map_err(|error| format!("OpenH264 decode: {error}"))?;
        Ok(decoded.map(|picture| {
            let (width, height) = picture.dimensions();
            let (y_stride, uv_stride, _) = picture.strides();
            // SAFETY: the planes live in the decoder's own buffers until the
            // next decode call, which needs `&mut self`; `Planes` borrows
            // `self`, so they cannot be used after that.
            let extend =
                |plane: &[u8]| unsafe { std::slice::from_raw_parts(plane.as_ptr(), plane.len()) };
            Planes {
                width: width as u32,
                height: height as u32,
                y: extend(picture.y()),
                u: extend(picture.u()),
                v: extend(picture.v()),
                y_stride,
                uv_stride,
            }
        }))
    }
}

#[cfg(test)]
mod bench {
    use super::*;
    use crate::codec::VideoEncoder;

    /// `cargo test --release bench_encoder -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_encoder() {
        let (w, h) = (1920u32, 1080u32);
        let mut bgrx = vec![0u8; (w * h * 4) as usize];
        // Text-like texture.
        for (i, px) in bgrx.chunks_mut(4).enumerate() {
            let x = i as u32 % w;
            let y = i as u32 / w;
            let v = if (x / 7 + y / 13) % 5 == 0 && y % 13 < 9 {
                220
            } else {
                30
            };
            px[0] = v;
            px[1] = v;
            px[2] = v;
        }
        let variants = [
            ("default", Tuning::default()),
            (
                "1 thread",
                Tuning {
                    threads: 1,
                    ..Tuning::default()
                },
            ),
            (
                "no aq/bg/scene",
                Tuning {
                    adaptive_quant: false,
                    background: false,
                    scene_change: false,
                    ..Tuning::default()
                },
            ),
            (
                "camera",
                Tuning {
                    screen: false,
                    ..Tuning::default()
                },
            ),
            (
                "camera no aq/bg/scene",
                Tuning {
                    screen: false,
                    adaptive_quant: false,
                    background: false,
                    scene_change: false,
                    ..Tuning::default()
                },
            ),
        ];
        for (name, tuning) in variants {
            let mut enc = Encoder::with_tuning(w, h, 2_000_000, 30, tuning).unwrap();
            let mut pic = Yuv420::new(w, h);
            let full = crate::proto::Rect::new(0, 0, w, h);
            crate::convert::bgrx_to_i420(&bgrx, (w * 4) as usize, w, h, full, &mut pic);
            enc.encode(&pic, true).unwrap();
            let mut frame = bgrx.clone();
            let mut total = std::time::Duration::ZERO;
            let mut bytes = 0;
            let n = 60;
            for f in 0..n {
                // A 600x400 "window" moving 12 px per frame.
                frame.copy_from_slice(&bgrx);
                let ox = 100 + f * 12;
                for y in 150..550u32 {
                    for x in ox..ox + 600 {
                        let o = ((y * w + x) * 4) as usize;
                        frame[o] = 200;
                        frame[o + 1] = (x % 256) as u8;
                        frame[o + 2] = (y % 256) as u8;
                    }
                }
                crate::convert::bgrx_to_i420(&frame, (w * 4) as usize, w, h, full, &mut pic);
                let start = std::time::Instant::now();
                let out = enc.encode(&pic, false).unwrap();
                total += start.elapsed();
                bytes += out.data.len();
            }
            println!(
                "{name:<24} {:.1} ms/frame, {} bytes/frame",
                total.as_secs_f64() * 1000.0 / n as f64,
                bytes / n as usize
            );
        }
    }
}
