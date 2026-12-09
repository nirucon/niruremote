//! Protocol v2: framed channels over the SSH channel's stdin/stdout.
//!
//! The byte stream starts with a preamble in each direction:
//!
//! ```text
//! client -> host   "NRP" 0x02  min:u16  max:u16      (versions the client speaks)
//! host -> client   "NRP" 0x02  chosen:u16            (0 = no common version)
//! ```
//!
//! The client skips anything before the host's magic (a noisy shell start-up
//! file must not break a session), up to [`PREAMBLE_SCAN`] bytes. After the
//! preamble both directions carry frames:
//!
//! ```text
//! channel:u8  kind:u8  length:u32 (little endian)  payload[length]
//! ```
//!
//! Control messages carry JSON; the hot paths (video, input, cursor, audio,
//! acknowledgements) carry small fixed binary layouts, all little endian.

use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};

pub const MAGIC: [u8; 4] = *b"NRP\x02";
pub const VERSION_MIN: u16 = 2;
pub const VERSION_MAX: u16 = 2;
/// Largest payload accepted from the other side.
pub const MAX_PAYLOAD: usize = 32 * 1024 * 1024;
/// Bytes of shell noise tolerated before the host's magic.
pub const PREAMBLE_SCAN: usize = 64 * 1024;
pub const HEADER_LEN: usize = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum Channel {
    Control = 0,
    Video = 1,
    Input = 2,
    Cursor = 3,
    Audio = 4,
    Clipboard = 5,
    Files = 6,
    Stats = 7,
}

impl Channel {
    pub fn from_u8(value: u8) -> Option<Channel> {
        Some(match value {
            0 => Channel::Control,
            1 => Channel::Video,
            2 => Channel::Input,
            3 => Channel::Cursor,
            4 => Channel::Audio,
            5 => Channel::Clipboard,
            6 => Channel::Files,
            7 => Channel::Stats,
            _ => return None,
        })
    }

    /// Send priority, lower first. Input and cursor must never wait behind
    /// a key frame or a file chunk that is already queued.
    pub fn priority(self) -> usize {
        match self {
            Channel::Control | Channel::Input | Channel::Cursor => 0,
            Channel::Audio => 1,
            Channel::Stats | Channel::Clipboard => 2,
            Channel::Video => 3,
            Channel::Files => 4,
        }
    }
}

pub const PRIORITIES: usize = 5;

/// Message kinds per channel.
pub mod kind {
    // Control
    pub const HELLO: u8 = 1;
    pub const WELCOME: u8 = 2;
    pub const ERROR: u8 = 3;
    pub const PING: u8 = 4;
    pub const PONG: u8 = 5;
    pub const BYE: u8 = 6;
    pub const RESIZE: u8 = 7;
    pub const FOCUS: u8 = 8;
    pub const STATUS: u8 = 9;
    pub const SETTINGS: u8 = 10;
    // Video
    pub const VIDEO_CONFIG: u8 = 1;
    pub const VIDEO_FRAME: u8 = 2;
    pub const VIDEO_REFINE: u8 = 3;
    pub const VIDEO_ACK: u8 = 4;
    pub const VIDEO_KEY_REQUEST: u8 = 5;
    // Input
    pub const KEY: u8 = 1;
    pub const BUTTON: u8 = 2;
    pub const MOTION: u8 = 3;
    pub const RELEASE_ALL: u8 = 4;
    // Cursor
    pub const CURSOR_SHAPE: u8 = 1;
    pub const CURSOR_USE: u8 = 2;
    pub const CURSOR_POS: u8 = 3;
    // Audio
    pub const AUDIO_CONFIG: u8 = 1;
    pub const AUDIO_PACKET: u8 = 2;
    // Clipboard
    pub const CLIP_DATA: u8 = 1;
    // Files
    pub const FILE_OFFER: u8 = 1;
    pub const FILE_CHUNK: u8 = 2;
    pub const FILE_END: u8 = 3;
    pub const FILE_CANCEL: u8 = 4;
    pub const FILE_RESULT: u8 = 5;
    pub const FILE_PROGRESS: u8 = 6;
    // Stats
    pub const STATS: u8 = 1;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub channel: Channel,
    pub kind: u8,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn new(channel: Channel, kind: u8, payload: Vec<u8>) -> Frame {
        Frame {
            channel,
            kind,
            payload,
        }
    }

    pub fn json<T: Serialize>(channel: Channel, kind: u8, value: &T) -> Frame {
        Frame::new(
            channel,
            kind,
            serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec()),
        )
    }

    pub fn parse_json<T: for<'a> Deserialize<'a>>(&self) -> Result<T, String> {
        serde_json::from_slice(&self.payload).map_err(|error| {
            format!(
                "bad message on channel {:?} kind {}: {error}",
                self.channel, self.kind
            )
        })
    }

    pub fn encode_into(&self, out: &mut Vec<u8>) {
        out.push(self.channel as u8);
        out.push(self.kind);
        out.extend_from_slice(&(self.payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.payload);
    }

    pub fn wire_len(&self) -> usize {
        HEADER_LEN + self.payload.len()
    }
}

pub fn write_frame<W: Write>(writer: &mut W, frame: &Frame) -> io::Result<()> {
    let mut header = [0u8; HEADER_LEN];
    header[0] = frame.channel as u8;
    header[1] = frame.kind;
    header[2..6].copy_from_slice(&(frame.payload.len() as u32).to_le_bytes());
    writer.write_all(&header)?;
    writer.write_all(&frame.payload)
}

/// Read one frame. `Ok(None)` is a clean end of stream between frames.
pub fn read_frame<R: Read>(reader: &mut R) -> io::Result<Option<Frame>> {
    let mut header = [0u8; HEADER_LEN];
    let mut filled = 0;
    while filled < HEADER_LEN {
        match reader.read(&mut header[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "stream ended inside a frame header",
                ));
            }
            Ok(count) => filled += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    let channel = Channel::from_u8(header[0]).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unknown channel {}", header[0]),
        )
    })?;
    let length = u32::from_le_bytes([header[2], header[3], header[4], header[5]]) as usize;
    if length > MAX_PAYLOAD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame of {length} bytes exceeds the limit"),
        ));
    }
    let mut payload = vec![0u8; length];
    reader.read_exact(&mut payload)?;
    Ok(Some(Frame {
        channel,
        kind: header[1],
        payload,
    }))
}

pub fn client_preamble() -> [u8; 8] {
    let mut bytes = [0u8; 8];
    bytes[..4].copy_from_slice(&MAGIC);
    bytes[4..6].copy_from_slice(&VERSION_MIN.to_le_bytes());
    bytes[6..8].copy_from_slice(&VERSION_MAX.to_le_bytes());
    bytes
}

/// The version both sides speak, or `None`.
pub fn negotiate(client_min: u16, client_max: u16) -> Option<u16> {
    let low = client_min.max(VERSION_MIN);
    let high = client_max.min(VERSION_MAX);
    (low <= high).then_some(high)
}

/// Host side: read the client's preamble (it must come first, no noise).
pub fn read_client_preamble<R: Read>(reader: &mut R) -> io::Result<(u16, u16)> {
    let mut bytes = [0u8; 8];
    reader.read_exact(&mut bytes)?;
    if bytes[..4] != MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a NIRUREMOTE v2 client",
        ));
    }
    Ok((
        u16::from_le_bytes([bytes[4], bytes[5]]),
        u16::from_le_bytes([bytes[6], bytes[7]]),
    ))
}

pub fn host_preamble(chosen: u16) -> [u8; 6] {
    let mut bytes = [0u8; 6];
    bytes[..4].copy_from_slice(&MAGIC);
    bytes[4..6].copy_from_slice(&chosen.to_le_bytes());
    bytes
}

/// Client side: skip up to [`PREAMBLE_SCAN`] bytes of noise, then read the
/// host's magic and chosen version. Returns the version and the noise seen.
pub fn read_host_preamble<R: Read>(reader: &mut R) -> io::Result<(u16, Vec<u8>)> {
    let mut noise = Vec::new();
    let mut window = [0u8; 4];
    let mut seen = 0usize;
    let mut byte = [0u8; 1];
    loop {
        match reader.read(&mut byte) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    String::from_utf8_lossy(&noise).trim().to_string(),
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
        window.rotate_left(1);
        window[3] = byte[0];
        seen += 1;
        if seen >= 4 && window == MAGIC {
            noise.truncate(noise.len().saturating_sub(3));
            let mut version = [0u8; 2];
            reader.read_exact(&mut version)?;
            return Ok((u16::from_le_bytes(version), noise));
        }
        noise.push(byte[0]);
        if seen > PREAMBLE_SCAN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the host did not answer with the NIRUREMOTE v2 preamble",
            ));
        }
    }
}

// ---------------------------------------------------------------------------
// Control messages (JSON).

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Hello {
    pub client_version: String,
    /// `screen` (the real session) or `desktop` (a private headless session).
    pub kind: String,
    /// `None`/`"all"` for every monitor, or an index from the welcome list.
    #[serde(default)]
    pub monitor: Option<String>,
    /// Codecs the client can decode, best first: `h264`.
    pub codecs: Vec<String>,
    /// Viewer size in pixels, used by desktop sessions.
    #[serde(default)]
    pub size: Option<(u32, u32)>,
    #[serde(default)]
    pub audio: bool,
    /// Only `files`: a `niruremote send` transfer without video.
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub client_name: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct MonitorInfo {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Welcome {
    pub host_version: String,
    pub hostname: String,
    pub kind: String,
    pub width: u32,
    pub height: u32,
    pub monitors: Vec<MonitorInfo>,
    pub codec: String,
    pub encoder: String,
    pub audio: bool,
    #[serde(default)]
    pub locker: Option<String>,
    pub session_id: String,
    #[serde(default)]
    pub resizable: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Status {
    #[serde(default)]
    pub locker: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Settings {
    #[serde(default)]
    pub audio: Option<bool>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct HostStats {
    pub fps: f32,
    pub kbps: u32,
    pub target_kbps: u32,
    pub encoder: String,
    pub encode_ms: f32,
    pub refine_kbps: u32,
}

// ---------------------------------------------------------------------------
// Binary payloads.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub fn new(x: u32, y: u32, w: u32, h: u32) -> Rect {
        Rect { x, y, w, h }
    }
    pub fn is_empty(&self) -> bool {
        self.w == 0 || self.h == 0
    }
    pub fn right(&self) -> u32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> u32 {
        self.y + self.h
    }
    pub fn intersect(&self, other: &Rect) -> Option<Rect> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        (right > x && bottom > y).then(|| Rect::new(x, y, right - x, bottom - y))
    }
    pub fn union(&self, other: &Rect) -> Rect {
        if self.is_empty() {
            return *other;
        }
        if other.is_empty() {
            return *self;
        }
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        Rect::new(
            x,
            y,
            self.right().max(other.right()) - x,
            self.bottom().max(other.bottom()) - y,
        )
    }
    pub fn area(&self) -> u64 {
        self.w as u64 * self.h as u64
    }
}

/// A little-endian byte writer.
#[derive(Default)]
pub struct Out(pub Vec<u8>);

impl Out {
    pub fn with_capacity(capacity: usize) -> Out {
        Out(Vec::with_capacity(capacity))
    }
    pub fn u8(&mut self, value: u8) -> &mut Self {
        self.0.push(value);
        self
    }
    pub fn u16(&mut self, value: u16) -> &mut Self {
        self.0.extend_from_slice(&value.to_le_bytes());
        self
    }
    pub fn u32(&mut self, value: u32) -> &mut Self {
        self.0.extend_from_slice(&value.to_le_bytes());
        self
    }
    pub fn i32(&mut self, value: i32) -> &mut Self {
        self.0.extend_from_slice(&value.to_le_bytes());
        self
    }
    pub fn u64(&mut self, value: u64) -> &mut Self {
        self.0.extend_from_slice(&value.to_le_bytes());
        self
    }
    pub fn rect(&mut self, rect: &Rect) -> &mut Self {
        self.u32(rect.x).u32(rect.y).u32(rect.w).u32(rect.h)
    }
    pub fn bytes(&mut self, bytes: &[u8]) -> &mut Self {
        self.0.extend_from_slice(bytes);
        self
    }
    pub fn done(self) -> Vec<u8> {
        self.0
    }
}

/// A little-endian byte reader that reports truncation as an error.
pub struct In<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> In<'a> {
    pub fn new(data: &'a [u8]) -> In<'a> {
        In { data, at: 0 }
    }
    fn take(&mut self, count: usize) -> Result<&'a [u8], String> {
        if self.data.len() - self.at < count {
            return Err("truncated message".into());
        }
        let slice = &self.data[self.at..self.at + count];
        self.at += count;
        Ok(slice)
    }
    pub fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }
    pub fn u16(&mut self) -> Result<u16, String> {
        let bytes = self.take(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }
    pub fn u32(&mut self) -> Result<u32, String> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
    }
    pub fn i32(&mut self) -> Result<i32, String> {
        let bytes = self.take(4)?;
        Ok(i32::from_le_bytes(bytes.try_into().unwrap()))
    }
    pub fn u64(&mut self) -> Result<u64, String> {
        let bytes = self.take(8)?;
        Ok(u64::from_le_bytes(bytes.try_into().unwrap()))
    }
    pub fn rect(&mut self) -> Result<Rect, String> {
        Ok(Rect::new(
            self.u32()?,
            self.u32()?,
            self.u32()?,
            self.u32()?,
        ))
    }
    pub fn rest(&mut self) -> &'a [u8] {
        let slice = &self.data[self.at..];
        self.at = self.data.len();
        slice
    }
    pub fn bytes(&mut self, count: usize) -> Result<&'a [u8], String> {
        self.take(count)
    }
}

pub const FRAME_KEY: u8 = 1;

/// One encoded video frame and the screen regions it changed. The viewer
/// drops sharp (refined) pixels inside `dirty` before showing the frame.
#[derive(Clone, Debug, PartialEq)]
pub struct VideoFrame {
    pub id: u32,
    pub flags: u8,
    /// Host monotonic milliseconds at capture.
    pub captured_ms: u64,
    pub dirty: Vec<Rect>,
    pub data: Vec<u8>,
}

impl VideoFrame {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Out::with_capacity(32 + self.dirty.len() * 16 + self.data.len());
        out.u32(self.id)
            .u8(self.flags)
            .u64(self.captured_ms)
            .u32(self.dirty.len() as u32);
        for rect in &self.dirty {
            out.rect(rect);
        }
        out.bytes(&self.data);
        out.done()
    }

    pub fn decode(payload: &[u8]) -> Result<VideoFrame, String> {
        let mut input = In::new(payload);
        let id = input.u32()?;
        let flags = input.u8()?;
        let captured_ms = input.u64()?;
        let count = input.u32()? as usize;
        if count > 1 << 20 {
            return Err("too many dirty rectangles".into());
        }
        let mut dirty = Vec::with_capacity(count);
        for _ in 0..count {
            dirty.push(input.rect()?);
        }
        Ok(VideoFrame {
            id,
            flags,
            captured_ms,
            dirty,
            data: input.rest().to_vec(),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoConfig {
    pub width: u32,
    pub height: u32,
    pub codec: u8,
}

pub const CODEC_H264: u8 = 1;

impl VideoConfig {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Out::default();
        out.u32(self.width).u32(self.height).u8(self.codec);
        out.done()
    }
    pub fn decode(payload: &[u8]) -> Result<VideoConfig, String> {
        let mut input = In::new(payload);
        Ok(VideoConfig {
            width: input.u32()?,
            height: input.u32()?,
            codec: input.u8()?,
        })
    }
}

/// A lossless patch: exact pixels for a region that stopped changing.
#[derive(Clone, Debug, PartialEq)]
pub struct Refine {
    /// Shares the id space of video frames; acknowledged the same way.
    pub id: u32,
    pub rect: Rect,
    /// Compressed with [`crate::lossless`].
    pub data: Vec<u8>,
}

impl Refine {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Out::with_capacity(16 + self.data.len());
        out.u32(self.id).rect(&self.rect).bytes(&self.data);
        out.done()
    }
    pub fn decode(payload: &[u8]) -> Result<Refine, String> {
        let mut input = In::new(payload);
        let id = input.u32()?;
        let rect = input.rect()?;
        Ok(Refine {
            id,
            rect,
            data: input.rest().to_vec(),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ack {
    pub id: u32,
    pub bytes: u32,
    /// Microseconds the frame waited in the viewer between arriving and
    /// this acknowledgement (behind decoding of earlier frames). The host
    /// subtracts it to see the network's own delay.
    pub hold_us: u32,
}

impl Ack {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Out::default();
        out.u32(self.id).u32(self.bytes).u32(self.hold_us);
        out.done()
    }
    pub fn decode(payload: &[u8]) -> Result<Ack, String> {
        let mut input = In::new(payload);
        Ok(Ack {
            id: input.u32()?,
            bytes: input.u32()?,
            hold_us: input.u32().unwrap_or(0),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputEvent {
    /// X keycode (evdev + 8): both ends use the same physical key.
    Key {
        keycode: u8,
        down: bool,
    },
    Button {
        button: u8,
        down: bool,
    },
    /// Absolute position in streamed-image pixels.
    Motion {
        x: i32,
        y: i32,
    },
    ReleaseAll,
}

impl InputEvent {
    pub fn to_frame(&self) -> Frame {
        match *self {
            InputEvent::Key { keycode, down } => {
                Frame::new(Channel::Input, kind::KEY, vec![keycode, down as u8])
            }
            InputEvent::Button { button, down } => {
                Frame::new(Channel::Input, kind::BUTTON, vec![button, down as u8])
            }
            InputEvent::Motion { x, y } => {
                let mut out = Out::default();
                out.i32(x).i32(y);
                Frame::new(Channel::Input, kind::MOTION, out.done())
            }
            InputEvent::ReleaseAll => Frame::new(Channel::Input, kind::RELEASE_ALL, Vec::new()),
        }
    }

    pub fn from_frame(frame: &Frame) -> Result<InputEvent, String> {
        let mut input = In::new(&frame.payload);
        Ok(match frame.kind {
            kind::KEY => InputEvent::Key {
                keycode: input.u8()?,
                down: input.u8()? != 0,
            },
            kind::BUTTON => InputEvent::Button {
                button: input.u8()?,
                down: input.u8()? != 0,
            },
            kind::MOTION => InputEvent::Motion {
                x: input.i32()?,
                y: input.i32()?,
            },
            kind::RELEASE_ALL => InputEvent::ReleaseAll,
            other => return Err(format!("unknown input kind {other}")),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CursorShape {
    pub serial: u32,
    pub xhot: u16,
    pub yhot: u16,
    pub width: u16,
    pub height: u16,
    /// Premultiplied ARGB, one u32 per pixel.
    pub pixels: Vec<u32>,
}

impl CursorShape {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Out::with_capacity(12 + self.pixels.len() * 4);
        out.u32(self.serial)
            .u16(self.xhot)
            .u16(self.yhot)
            .u16(self.width)
            .u16(self.height);
        for pixel in &self.pixels {
            out.u32(*pixel);
        }
        out.done()
    }
    pub fn decode(payload: &[u8]) -> Result<CursorShape, String> {
        let mut input = In::new(payload);
        let serial = input.u32()?;
        let xhot = input.u16()?;
        let yhot = input.u16()?;
        let width = input.u16()?;
        let height = input.u16()?;
        if width as usize * height as usize > 256 * 256 {
            return Err("cursor too large".into());
        }
        let mut pixels = Vec::with_capacity(width as usize * height as usize);
        for _ in 0..width as usize * height as usize {
            pixels.push(input.u32()?);
        }
        Ok(CursorShape {
            serial,
            xhot,
            yhot,
            width,
            height,
            pixels,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorPos {
    pub x: i32,
    pub y: i32,
    pub visible: bool,
}

impl CursorPos {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Out::default();
        out.i32(self.x).i32(self.y).u8(self.visible as u8);
        out.done()
    }
    pub fn decode(payload: &[u8]) -> Result<CursorPos, String> {
        let mut input = In::new(payload);
        Ok(CursorPos {
            x: input.i32()?,
            y: input.i32()?,
            visible: input.u8()? != 0,
        })
    }
}

pub fn ping(millis: u64) -> Frame {
    Frame::new(Channel::Control, kind::PING, millis.to_le_bytes().to_vec())
}

pub fn u64_payload(payload: &[u8]) -> Result<u64, String> {
    In::new(payload).u64()
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct FileOffer {
    pub id: u32,
    pub name: String,
    pub size: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct FileResult {
    pub id: u32,
    pub ok: bool,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

/// Files are cut into chunks of this size so that input and video can go
/// between them.
pub const FILE_CHUNK: usize = 64 * 1024;

pub fn file_chunk(id: u32, data: &[u8]) -> Frame {
    let mut out = Out::with_capacity(4 + data.len());
    out.u32(id).bytes(data);
    Frame::new(Channel::Files, kind::FILE_CHUNK, out.done())
}

pub fn file_id_frame(kind: u8, id: u32, value: u64) -> Frame {
    let mut out = Out::default();
    out.u32(id).u64(value);
    Frame::new(Channel::Files, kind, out.done())
}

/// Clipboard payload: MIME type then bytes.
pub fn clip_frame(mime: &str, data: &[u8]) -> Frame {
    let mut out = Out::with_capacity(2 + mime.len() + data.len());
    out.u16(mime.len() as u16)
        .bytes(mime.as_bytes())
        .bytes(data);
    Frame::new(Channel::Clipboard, kind::CLIP_DATA, out.done())
}

pub fn parse_clip(payload: &[u8]) -> Result<(String, Vec<u8>), String> {
    let mut input = In::new(payload);
    let length = input.u16()? as usize;
    let mime = String::from_utf8(input.bytes(length)?.to_vec()).map_err(|_| "bad mime")?;
    Ok((mime, input.rest().to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn frames_round_trip() {
        let frames = vec![
            Frame::new(Channel::Control, kind::PING, 7u64.to_le_bytes().to_vec()),
            Frame::new(Channel::Video, kind::VIDEO_FRAME, vec![1; 100_000]),
            Frame::new(Channel::Files, kind::FILE_END, Vec::new()),
        ];
        let mut bytes = Vec::new();
        for frame in &frames {
            write_frame(&mut bytes, frame).unwrap();
        }
        let mut reader = Cursor::new(bytes);
        for frame in &frames {
            assert_eq!(read_frame(&mut reader).unwrap().as_ref(), Some(frame));
        }
        assert_eq!(read_frame(&mut reader).unwrap(), None);
    }

    #[test]
    fn encode_into_matches_write_frame() {
        let frame = Frame::new(Channel::Audio, kind::AUDIO_PACKET, vec![9, 8, 7]);
        let mut a = Vec::new();
        write_frame(&mut a, &frame).unwrap();
        let mut b = Vec::new();
        frame.encode_into(&mut b);
        assert_eq!(a, b);
        assert_eq!(frame.wire_len(), a.len());
    }

    #[test]
    fn truncated_and_hostile_frames_fail() {
        let mut bytes = Vec::new();
        write_frame(
            &mut bytes,
            &Frame::new(Channel::Video, kind::VIDEO_FRAME, vec![0; 10]),
        )
        .unwrap();
        bytes.truncate(bytes.len() - 1);
        assert!(read_frame(&mut Cursor::new(bytes)).is_err());
        // Header cut in the middle.
        assert!(read_frame(&mut Cursor::new(vec![1u8, 2, 3])).is_err());
        // Unknown channel.
        assert!(read_frame(&mut Cursor::new(vec![99u8, 1, 0, 0, 0, 0])).is_err());
        // Oversized length never allocates.
        let mut big = vec![1u8, 2];
        big.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(read_frame(&mut Cursor::new(big)).is_err());
    }

    #[test]
    fn version_negotiation() {
        assert_eq!(negotiate(2, 2), Some(2));
        assert_eq!(negotiate(1, 5), Some(VERSION_MAX));
        assert_eq!(negotiate(3, 9), None);
        assert_eq!(negotiate(0, 1), None);
        let mut reader = Cursor::new(client_preamble().to_vec());
        assert_eq!(read_client_preamble(&mut reader).unwrap(), (2, 2));
        assert!(read_client_preamble(&mut Cursor::new(b"SSH-2.0-".to_vec())).is_err());
    }

    #[test]
    fn host_preamble_skips_shell_noise() {
        let mut bytes = b"Welcome to void!\nNRP".to_vec();
        bytes.extend_from_slice(&host_preamble(2));
        bytes.extend_from_slice(b"rest");
        let mut reader = Cursor::new(bytes);
        let (version, noise) = read_host_preamble(&mut reader).unwrap();
        assert_eq!(version, 2);
        assert_eq!(noise, b"Welcome to void!\nNRP");
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b"rest");
    }

    #[test]
    fn host_preamble_reports_the_error_text_on_eof() {
        let mut reader = Cursor::new(b"niruremote: unknown command: serve\n".to_vec());
        let error = read_host_preamble(&mut reader).unwrap_err();
        assert!(error.to_string().contains("unknown command"));
    }

    #[test]
    fn video_frame_round_trip() {
        let frame = VideoFrame {
            id: 42,
            flags: FRAME_KEY,
            captured_ms: 123_456_789,
            dirty: vec![Rect::new(0, 0, 64, 64), Rect::new(64, 128, 640, 32)],
            data: vec![0, 0, 0, 1, 0x67, 1, 2, 3],
        };
        assert_eq!(VideoFrame::decode(&frame.encode()).unwrap(), frame);
        assert!(VideoFrame::decode(&frame.encode()[..10]).is_err());
    }

    #[test]
    fn small_messages_round_trip() {
        for event in [
            InputEvent::Key {
                keycode: 38,
                down: true,
            },
            InputEvent::Button {
                button: 4,
                down: false,
            },
            InputEvent::Motion { x: -5, y: 1080 },
            InputEvent::ReleaseAll,
        ] {
            assert_eq!(InputEvent::from_frame(&event.to_frame()).unwrap(), event);
        }
        let shape = CursorShape {
            serial: 3,
            xhot: 1,
            yhot: 2,
            width: 2,
            height: 2,
            pixels: vec![1, 2, 3, 0xff00_00ff],
        };
        assert_eq!(CursorShape::decode(&shape.encode()).unwrap(), shape);
        let position = CursorPos {
            x: 10,
            y: -1,
            visible: true,
        };
        assert_eq!(CursorPos::decode(&position.encode()).unwrap(), position);
        let ack = Ack {
            id: 9,
            bytes: 1000,
            hold_us: 1500,
        };
        assert_eq!(Ack::decode(&ack.encode()).unwrap(), ack);
        let refine = Refine {
            id: 4,
            rect: Rect::new(1, 2, 3, 4),
            data: vec![5, 6],
        };
        assert_eq!(Refine::decode(&refine.encode()).unwrap(), refine);
        let config = VideoConfig {
            width: 1920,
            height: 1080,
            codec: CODEC_H264,
        };
        assert_eq!(VideoConfig::decode(&config.encode()).unwrap(), config);
        let clip = clip_frame("text/plain;charset=utf-8", b"hej");
        assert_eq!(
            parse_clip(&clip.payload).unwrap(),
            ("text/plain;charset=utf-8".to_string(), b"hej".to_vec())
        );
    }

    #[test]
    fn json_messages_round_trip() {
        let hello = Hello {
            client_version: "0.3.0".into(),
            kind: "screen".into(),
            monitor: Some("all".into()),
            codecs: vec!["h264".into()],
            size: Some((1280, 800)),
            audio: false,
            mode: None,
            client_name: "othala".into(),
        };
        let frame = Frame::json(Channel::Control, kind::HELLO, &hello);
        assert_eq!(frame.parse_json::<Hello>().unwrap(), hello);
        // Unknown fields from a newer peer are ignored.
        let newer =
            br#"{"client_version":"0.4.0","kind":"screen","codecs":["av1","h264"],"future":1}"#;
        let frame = Frame::new(Channel::Control, kind::HELLO, newer.to_vec());
        assert_eq!(frame.parse_json::<Hello>().unwrap().codecs[1], "h264");
    }

    #[test]
    fn rect_math() {
        let a = Rect::new(0, 0, 10, 10);
        let b = Rect::new(5, 5, 10, 10);
        assert_eq!(a.intersect(&b), Some(Rect::new(5, 5, 5, 5)));
        assert_eq!(a.union(&b), Rect::new(0, 0, 15, 15));
        assert_eq!(a.intersect(&Rect::new(10, 0, 5, 5)), None);
        assert_eq!(Rect::default().union(&b), b);
    }

    #[test]
    fn input_outranks_video_and_files() {
        assert!(Channel::Input.priority() < Channel::Video.priority());
        assert!(Channel::Cursor.priority() < Channel::Files.priority());
        assert!(Channel::Audio.priority() < Channel::Video.priority());
        assert!(Channel::Files.priority() < PRIORITIES);
    }
}
