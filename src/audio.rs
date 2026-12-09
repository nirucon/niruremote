//! Sound from the host: PipeWire's default sink monitor -> Opus -> the
//! viewer -> PipeWire playback.
//!
//! Capture and playback use `pw-cat` (part of every PipeWire install), and
//! Opus is loaded at run time (`libopus.so.0`); when either is missing the
//! session simply has no sound. Digital silence is not sent at all. While
//! audio is on, PipeWire wakes the capture every 20 ms, so it is off by
//! default for `screen` sessions and on for `desktop` sessions.

use crate::link::LinkSender;
use crate::proto::{Channel, Frame, Out, kind};
use crate::util::{configure_child, find_in_path};
use std::ffi::c_void;
use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

pub const RATE: i32 = 48_000;
pub const CHANNELS: i32 = 2;
/// 20 ms per packet.
pub const FRAME: usize = 960;
const OPUS_APPLICATION_AUDIO: i32 = 2049;
const OPUS_SET_BITRATE: i32 = 4002;
const OPUS_SET_COMPLEXITY: i32 = 4010;

type EncoderCreate = unsafe extern "C" fn(i32, i32, i32, *mut i32) -> *mut c_void;
type Encode = unsafe extern "C" fn(*mut c_void, *const i16, i32, *mut u8, i32) -> i32;
type EncoderCtl = unsafe extern "C" fn(*mut c_void, i32, ...) -> i32;
type Destroy = unsafe extern "C" fn(*mut c_void);
type DecoderCreate = unsafe extern "C" fn(i32, i32, *mut i32) -> *mut c_void;
type Decode = unsafe extern "C" fn(*mut c_void, *const u8, i32, *mut i16, i32, i32) -> i32;

struct Opus {
    encoder_create: EncoderCreate,
    encode: Encode,
    encoder_ctl: EncoderCtl,
    encoder_destroy: Destroy,
    decoder_create: DecoderCreate,
    decode: Decode,
    decoder_destroy: Destroy,
    _library: libloading::Library,
}

fn opus() -> Option<&'static Opus> {
    static OPUS: OnceLock<Option<Opus>> = OnceLock::new();
    OPUS.get_or_init(|| unsafe {
        let library = libloading::Library::new("libopus.so.0").ok()?;
        Some(Opus {
            encoder_create: *library.get(b"opus_encoder_create\0").ok()?,
            encode: *library.get(b"opus_encode\0").ok()?,
            encoder_ctl: *library.get(b"opus_encoder_ctl\0").ok()?,
            encoder_destroy: *library.get(b"opus_encoder_destroy\0").ok()?,
            decoder_create: *library.get(b"opus_decoder_create\0").ok()?,
            decode: *library.get(b"opus_decode\0").ok()?,
            decoder_destroy: *library.get(b"opus_decoder_destroy\0").ok()?,
            _library: library,
        })
    })
    .as_ref()
}

pub fn available() -> bool {
    find_in_path("pw-cat").is_some() && opus().is_some()
}

pub struct OpusEncoder {
    state: *mut c_void,
}

unsafe impl Send for OpusEncoder {}

impl OpusEncoder {
    pub fn new(bitrate: i32) -> Result<OpusEncoder, String> {
        let opus = opus().ok_or("libopus.so.0 is not installed")?;
        let mut error = 0;
        let state =
            unsafe { (opus.encoder_create)(RATE, CHANNELS, OPUS_APPLICATION_AUDIO, &mut error) };
        if state.is_null() || error != 0 {
            return Err(format!("opus_encoder_create failed ({error})"));
        }
        unsafe {
            (opus.encoder_ctl)(state, OPUS_SET_BITRATE, bitrate);
            (opus.encoder_ctl)(state, OPUS_SET_COMPLEXITY, 5i32);
        }
        Ok(OpusEncoder { state })
    }

    /// Encode one 20 ms frame of interleaved stereo samples.
    pub fn encode(&mut self, pcm: &[i16]) -> Result<Vec<u8>, String> {
        let opus = opus().ok_or("libopus.so.0 is not installed")?;
        let mut out = vec![0u8; 1500];
        let count = unsafe {
            (opus.encode)(
                self.state,
                pcm.as_ptr(),
                (pcm.len() / CHANNELS as usize) as i32,
                out.as_mut_ptr(),
                out.len() as i32,
            )
        };
        if count < 0 {
            return Err(format!("opus_encode failed ({count})"));
        }
        out.truncate(count as usize);
        Ok(out)
    }
}

impl Drop for OpusEncoder {
    fn drop(&mut self) {
        if let Some(opus) = opus() {
            unsafe { (opus.encoder_destroy)(self.state) };
        }
    }
}

pub struct OpusDecoder {
    state: *mut c_void,
}

unsafe impl Send for OpusDecoder {}

impl OpusDecoder {
    pub fn new() -> Result<OpusDecoder, String> {
        let opus = opus().ok_or("libopus.so.0 is not installed")?;
        let mut error = 0;
        let state = unsafe { (opus.decoder_create)(RATE, CHANNELS, &mut error) };
        if state.is_null() || error != 0 {
            return Err(format!("opus_decoder_create failed ({error})"));
        }
        Ok(OpusDecoder { state })
    }

    pub fn decode(&mut self, packet: &[u8]) -> Result<Vec<i16>, String> {
        let opus = opus().ok_or("libopus.so.0 is not installed")?;
        let mut pcm = vec![0i16; 5760 * CHANNELS as usize];
        let samples = unsafe {
            (opus.decode)(
                self.state,
                packet.as_ptr(),
                packet.len() as i32,
                pcm.as_mut_ptr(),
                5760,
                0,
            )
        };
        if samples < 0 {
            return Err(format!("opus_decode failed ({samples})"));
        }
        pcm.truncate(samples as usize * CHANNELS as usize);
        Ok(pcm)
    }
}

impl Drop for OpusDecoder {
    fn drop(&mut self) {
        if let Some(opus) = opus() {
            unsafe { (opus.decoder_destroy)(self.state) };
        }
    }
}

fn pw_cat(mode: &str) -> Result<Command, String> {
    let binary = find_in_path("pw-cat").ok_or("pw-cat (PipeWire) is not installed")?;
    let mut command = Command::new(binary);
    command.args([
        mode,
        "--raw",
        "--rate",
        "48000",
        "--channels",
        "2",
        "--format",
        "s16",
    ]);
    if std::env::var_os("XDG_RUNTIME_DIR").is_none() {
        command.env(
            "XDG_RUNTIME_DIR",
            format!("/run/user/{}", crate::util::uid()),
        );
    }
    Ok(command)
}

pub fn is_silent(pcm: &[i16]) -> bool {
    pcm.iter().all(|sample| sample.unsigned_abs() <= 2)
}

/// Host side: capture the default sink's monitor and send Opus packets.
pub struct Source {
    child: Child,
    stop: Arc<AtomicBool>,
}

impl Source {
    /// Capture the default sink's monitor. `runtime_dir` selects another
    /// PipeWire instance (an own desktop's private one).
    pub fn start(sender: LinkSender, runtime_dir: Option<&str>) -> Result<Source, String> {
        let mut encoder = OpusEncoder::new(96_000)?;
        let mut command = pw_cat("--record")?;
        if let Some(dir) = runtime_dir {
            command
                .env("XDG_RUNTIME_DIR", dir)
                .env_remove("PIPEWIRE_REMOTE");
        }
        command
            .args([
                "-P",
                "stream.capture.sink=true",
                "--latency",
                "20ms",
                "--media-category",
                "Capture",
                "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        configure_child(&mut command, false, true);
        let mut child = command
            .spawn()
            .map_err(|error| format!("pw-cat: {error}"))?;
        let mut stdout = child.stdout.take().ok_or("pw-cat has no output")?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        sender.send(Frame::new(Channel::Audio, kind::AUDIO_CONFIG, {
            let mut out = Out::default();
            out.u32(RATE as u32).u8(CHANNELS as u8);
            out.done()
        }));
        std::thread::Builder::new()
            .name("audio".into())
            .spawn(move || {
                let mut bytes = vec![0u8; FRAME * CHANNELS as usize * 2];
                let mut pcm = vec![0i16; FRAME * CHANNELS as usize];
                let mut sequence = 0u32;
                while !stopped.load(Ordering::Relaxed) {
                    if stdout.read_exact(&mut bytes).is_err() {
                        break;
                    }
                    for (sample, pair) in pcm.iter_mut().zip(bytes.chunks_exact(2)) {
                        *sample = i16::from_le_bytes([pair[0], pair[1]]);
                    }
                    sequence = sequence.wrapping_add(1);
                    if is_silent(&pcm) {
                        continue;
                    }
                    // Audio must not pile up behind a slow link: drop when
                    // more than ~200 ms is already queued.
                    if sender.queued_bytes(Channel::Audio) > 10 * 400 {
                        continue;
                    }
                    let Ok(packet) = encoder.encode(&pcm) else {
                        break;
                    };
                    let mut out = Out::with_capacity(packet.len() + 4);
                    out.u32(sequence).bytes(&packet);
                    if !sender.send(Frame::new(Channel::Audio, kind::AUDIO_PACKET, out.done())) {
                        break;
                    }
                }
            })
            .map_err(|error| error.to_string())?;
        Ok(Source { child, stop })
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        crate::util::stop_child(&mut self.child, Duration::from_millis(500));
    }
}

/// Client side: decode packets and play them, keeping at most ~250 ms
/// buffered so a burst after a network stall does not add lasting delay.
enum Output {
    PipeWire(Child),
    /// Tests: raw PCM to a file (NIRUREMOTE_AUDIO_OUT), so an end-to-end
    /// test never plays sound on the machine it runs on.
    File(std::fs::File),
}

pub struct Player {
    output: Output,
    decoder: OpusDecoder,
    buffered_until: Instant,
    last_sequence: Option<u32>,
}

impl Player {
    pub fn new() -> Result<Player, String> {
        let decoder = OpusDecoder::new()?;
        if let Some(path) = std::env::var_os("NIRUREMOTE_AUDIO_OUT") {
            let file = std::fs::File::create(path).map_err(|error| error.to_string())?;
            return Ok(Player {
                output: Output::File(file),
                decoder,
                buffered_until: Instant::now(),
                last_sequence: None,
            });
        }
        let mut command = pw_cat("--playback")?;
        command
            .args(["--latency", "40ms", "--media-role", "Communication", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_child(&mut command, false, true);
        let child = command
            .spawn()
            .map_err(|error| format!("pw-cat: {error}"))?;
        Ok(Player {
            output: Output::PipeWire(child),
            decoder,
            buffered_until: Instant::now(),
            last_sequence: None,
        })
    }

    pub fn play(&mut self, payload: &[u8]) {
        if payload.len() < 4 {
            return;
        }
        let sequence = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
        if self
            .last_sequence
            .is_some_and(|last| (sequence.wrapping_sub(last) as i32) <= 0)
        {
            return;
        }
        self.last_sequence = Some(sequence);
        let now = Instant::now();
        let ahead = self.buffered_until.saturating_duration_since(now);
        if ahead > Duration::from_millis(250) {
            return;
        }
        let Ok(pcm) = self.decoder.decode(&payload[4..]) else {
            return;
        };
        let mut bytes = Vec::with_capacity(pcm.len() * 2);
        for sample in &pcm {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        match &mut self.output {
            Output::PipeWire(child) => {
                if let Some(stdin) = child.stdin.as_mut() {
                    let _ = stdin.write_all(&bytes);
                }
            }
            Output::File(file) => {
                let _ = file.write_all(&bytes);
            }
        }
        let length =
            Duration::from_micros(pcm.len() as u64 / CHANNELS as u64 * 1_000_000 / RATE as u64);
        self.buffered_until = self.buffered_until.max(now) + length;
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        if let Output::PipeWire(child) = &mut self.output {
            drop(child.stdin.take());
            crate::util::stop_child(child, Duration::from_millis(300));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_is_detected() {
        assert!(is_silent(&[0, 1, -2, 2]));
        assert!(!is_silent(&[0, 0, 300, 0]));
    }

    #[test]
    fn opus_round_trip_when_available() {
        let Ok(mut encoder) = OpusEncoder::new(64_000) else {
            eprintln!("libopus not installed; skipped");
            return;
        };
        let mut decoder = OpusDecoder::new().unwrap();
        let mut pcm = vec![0i16; FRAME * 2];
        for (index, sample) in pcm.iter_mut().enumerate() {
            *sample = ((index as f32 / 20.0).sin() * 8000.0) as i16;
        }
        let mut total = 0;
        for _ in 0..5 {
            let packet = encoder.encode(&pcm).unwrap();
            assert!(!packet.is_empty() && packet.len() < 1500);
            total += decoder.decode(&packet).unwrap().len();
        }
        assert_eq!(total, FRAME * 2 * 5);
    }
}
