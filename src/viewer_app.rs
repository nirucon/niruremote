//! `niruremote-viewer`: the native viewer window for protocol v2.
//!
//! Started by `niruremote connect`. It runs the SSH child itself
//! (`ssh HOST niruremote serve --stdio`), decodes video on a network
//! thread into a framebuffer, and the UI thread copies only changed
//! rectangles to the X server (MIT-SHM) and scales them to the window with
//! XRender (server side, bilinear), so the client CPU does no scaling.
//!
//! Keys while the viewer has focus go to the remote machine, window
//! manager shortcuts included (the keyboard is grabbed). Viewer commands
//! use Ctrl+Alt+Shift so they never collide with normal shortcuts:
//!
//! | Key | Action |
//! |---|---|
//! | Ctrl+Alt+Shift+Escape | release the keyboard to this machine (click the viewer to grab again) |
//! | Ctrl+Alt+Shift+S | link-health overlay (round trip, fps, kbit/s, codec) |
//! | Ctrl+Alt+Shift+F | fullscreen |
//! | Ctrl+Alt+Shift+A | sound on/off |
//! | Ctrl+Alt+Shift+X | cancel file transfers |
//! | Ctrl+Alt+Shift+Q | disconnect |
//! | Super+Escape | lock this machine (never sent to the remote) |

use crate::clipboard as clip_rules;
use crate::codec::{self, VideoDecoder};
use crate::convert::i420_to_xrgb;
use crate::files::{self, Outgoing};
use crate::link::{self, LinkSender};
use crate::proto::{
    self, Ack, Channel, CursorPos, CursorShape, Frame, HostStats, InputEvent, Rect, Refine, Status,
    VideoConfig, VideoFrame, Welcome, kind,
};
use crate::util::{configure_child, human_size, now_secs, runtime_dir, sanitize};
use crate::wake::{self, Waker};
use nirukit::x::{Kind as WinKind, Spec, X};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::render::{self, ConnectionExt as _, PictOp};
use x11rb::protocol::shm::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{self, ConnectionExt as _, ImageFormat, KeyButMask};

const PING_EVERY: Duration = Duration::from_secs(10);
const VIEWER_CLASS: &str = "niruremote-viewer";

#[derive(Clone, Debug, Default)]
pub struct Args {
    pub host: String,
    pub name: String,
    pub kind: String,
    pub monitor: Option<String>,
    pub audio: Option<bool>,
    pub local: bool,
    pub timeout: u64,
    pub view_only: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        kind: "screen".into(),
        timeout: 5,
        ..Args::default()
    };
    let mut iter = std::env::args().skip(1);
    while let Some(argument) = iter.next() {
        let mut value = || {
            iter.next()
                .ok_or_else(|| format!("{argument} needs a value"))
        };
        match argument.as_str() {
            "--host" => args.host = value()?,
            "--name" => args.name = value()?,
            "--kind" => args.kind = value()?,
            "--monitor" => args.monitor = Some(value()?),
            "--audio" => args.audio = Some(value()? == "on"),
            "--timeout" => args.timeout = value()?.parse().map_err(|_| "bad --timeout")?,
            "--local" => args.local = true,
            "--view-only" => args.view_only = true,
            "--version" => {
                println!("niruremote-viewer {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "--help" | "-h" => {
                println!(
                    "niruremote-viewer --host HOST [--name NAME] [--kind screen|desktop] [--monitor N|all] [--audio on|off]\n\
                     Normally started by `niruremote connect`."
                );
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if args.host.is_empty() && !args.local {
        return Err("--host is required".into());
    }
    if !args.local && !crate::util::is_valid_host(&args.host) {
        return Err("invalid host name".into());
    }
    if args.kind != "screen" && args.kind != "desktop" {
        return Err("--kind is screen or desktop".into());
    }
    if args.name.is_empty() {
        args.name = args.host.split('.').next().unwrap_or("remote").to_string();
    }
    Ok(args)
}

pub fn main() -> i32 {
    nirukit::app::init(VIEWER_CLASS);
    let args = match parse_args() {
        Ok(args) => args,
        Err(error) => {
            eprintln!("niruremote-viewer: {error}");
            return 2;
        }
    };
    match run(args) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("niruremote-viewer: {error}");
            1
        }
    }
}

// ---------------------------------------------------------------------------
// Client session records (`niruremote sessions`).

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct SessionStats {
    pub rtt_ms: u32,
    pub fps: f32,
    pub kbps: u32,
    pub codec: String,
    pub loss: f32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ClientSession {
    pub id: String,
    pub pid: u32,
    pub target: String,
    pub name: String,
    pub kind: String,
    pub protocol: String,
    pub started: u64,
    pub stats: SessionStats,
}

pub fn client_record_path(pid: u32) -> PathBuf {
    runtime_dir().join(format!("client-{pid}.json"))
}

// ---------------------------------------------------------------------------
// Network side.

#[derive(Default)]
struct Picture {
    width: u32,
    height: u32,
    /// 0x00RRGGBB, `width` per row.
    pixels: Vec<u32>,
    dirty: Vec<Rect>,
    /// Size changed: the UI must reallocate.
    resized: bool,
    /// Host capture time (monotonic ms) of the newest frame not shown yet.
    captured_ms: Option<u64>,
}

#[derive(Default)]
struct NetState {
    welcome: Option<Welcome>,
    status: Status,
    host_stats: HostStats,
    rtt_ms: Option<u32>,
    frames_shown: u32,
    bytes_in: u64,
    decoder: String,
    cursor_shapes: Vec<CursorShape>,
    cursor_pos: Option<CursorPos>,
    clip_in: Option<(String, Vec<u8>)>,
    file_progress: Vec<(u32, u64)>,
    file_results: Vec<proto::FileResult>,
    ended: Option<String>,
    error: Option<String>,
    last_frame_at: Option<Instant>,
}

struct Shared {
    picture: Mutex<Picture>,
    net: Mutex<NetState>,
}

/// Spawn the SSH child (or a local `serve`) with piped stdio.
fn spawn_transport(args: &Args) -> Result<Child, String> {
    let mut command = if args.local {
        let exe = std::env::current_exe().map_err(|error| error.to_string())?;
        let exe = exe.with_file_name("niruremote");
        let mut command = Command::new(exe);
        command.args(["serve", "--stdio"]);
        command
    } else {
        crate::ssh::serve_command(&args.host, Duration::from_secs(args.timeout))
            .map_err(|error| error.detail)?
    };
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_child(&mut command, false, true);
    command
        .spawn()
        .map_err(|error| format!("could not start ssh: {error}"))
}

fn send_hello(sender: &LinkSender, args: &Args, size: (u32, u32)) {
    let hello = proto::Hello {
        client_version: env!("CARGO_PKG_VERSION").into(),
        kind: args.kind.clone(),
        monitor: args.monitor.clone(),
        codecs: vec!["h264".into()],
        size: Some(size),
        audio: args.audio.unwrap_or(args.kind == "desktop"),
        mode: None,
        client_name: crate::util::hostname(),
    };
    sender.send(Frame::json(Channel::Control, kind::HELLO, &hello));
}

#[allow(clippy::too_many_arguments)]
fn net_thread(
    mut reader: std::process::ChildStdout,
    sender: LinkSender,
    shared: Arc<Shared>,
    waker: Waker,
    audio_on: Arc<std::sync::atomic::AtomicBool>,
) {
    use std::sync::atomic::Ordering;
    let finish = |reason: Option<String>, error: Option<String>| {
        let mut net = shared.net.lock().unwrap();
        if net.ended.is_none() && net.error.is_none() {
            net.ended = reason;
            net.error = error;
        }
        drop(net);
        waker.wake();
    };
    match proto::read_host_preamble(&mut reader) {
        Ok((0, _)) => {
            finish(
                None,
                Some("the host does not speak a protocol version this viewer knows".into()),
            );
            return;
        }
        Ok(_) => {}
        Err(error) => {
            let text = error.to_string();
            finish(
                None,
                Some(if text.is_empty() {
                    "the host closed the connection".into()
                } else {
                    sanitize(&text)
                }),
            );
            return;
        }
    }
    let mut decoder: Option<Box<dyn VideoDecoder>> = None;
    let mut need_key = false;
    let mut player: Option<crate::audio::Player> = None;
    // A separate reader takes frames off the connection as they arrive, so
    // the time a frame waits behind decoding is measured (and reported in
    // its acknowledgement) instead of looking like network delay.
    let (frames_tx, frames_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        loop {
            let result = proto::read_frame(&mut reader);
            let end = !matches!(result, Ok(Some(_)));
            if frames_tx.send((result, Instant::now())).is_err() || end {
                return;
            }
        }
    });
    loop {
        let Ok((result, received)) = frames_rx.recv() else {
            finish(Some("the connection closed".into()), None);
            return;
        };
        let hold_us = received.elapsed().as_micros().min(u32::MAX as u128) as u32;
        let frame = match result {
            Ok(Some(frame)) => frame,
            Ok(None) => {
                finish(Some("the connection closed".into()), None);
                return;
            }
            Err(error) => {
                finish(None, Some(format!("connection lost: {error}")));
                return;
            }
        };
        shared.net.lock().unwrap().bytes_in += frame.wire_len() as u64;
        let mut wake = true;
        match (frame.channel, frame.kind) {
            (Channel::Control, kind::WELCOME) => {
                if let Ok(welcome) = frame.parse_json::<Welcome>() {
                    let mut net = shared.net.lock().unwrap();
                    net.status.locker = welcome.locker.clone();
                    net.welcome = Some(welcome);
                }
            }
            (Channel::Control, kind::ERROR) => {
                finish(
                    None,
                    Some(sanitize(&String::from_utf8_lossy(&frame.payload))),
                );
                return;
            }
            (Channel::Control, kind::BYE) => {
                finish(Some("the host ended the session".into()), None);
                return;
            }
            (Channel::Control, kind::PONG) => {
                if let Ok(sent) = proto::u64_payload(&frame.payload) {
                    let rtt = crate::util::monotonic_ms().saturating_sub(sent) as u32;
                    shared.net.lock().unwrap().rtt_ms = Some(rtt);
                }
            }
            (Channel::Control, kind::STATUS) => {
                if let Ok(status) = frame.parse_json::<Status>() {
                    shared.net.lock().unwrap().status = status;
                }
            }
            (Channel::Stats, kind::STATS) => {
                if let Ok(stats) = frame.parse_json::<HostStats>() {
                    shared.net.lock().unwrap().host_stats = stats;
                }
            }
            (Channel::Video, kind::VIDEO_CONFIG) => {
                let Ok(config) = VideoConfig::decode(&frame.payload) else {
                    continue;
                };
                match codec::new_decoder(config.width, config.height) {
                    Ok(new) => {
                        shared.net.lock().unwrap().decoder = new.name();
                        decoder = Some(new);
                    }
                    Err(error) => {
                        finish(None, Some(format!("no video decoder: {error}")));
                        return;
                    }
                }
                need_key = false;
                let mut picture = shared.picture.lock().unwrap();
                picture.width = config.width;
                picture.height = config.height;
                picture.pixels = vec![0; (config.width * config.height) as usize];
                picture.dirty = vec![Rect::new(0, 0, config.width, config.height)];
                picture.resized = true;
            }
            (Channel::Video, kind::VIDEO_FRAME) => {
                let Ok(video) = VideoFrame::decode(&frame.payload) else {
                    continue;
                };
                sender.send(Frame::new(
                    Channel::Video,
                    kind::VIDEO_ACK,
                    Ack {
                        id: video.id,
                        bytes: frame.payload.len() as u32,
                        hold_us,
                    }
                    .encode(),
                ));
                let key = video.flags & proto::FRAME_KEY != 0;
                if need_key && !key {
                    continue;
                }
                let Some(active) = decoder.as_mut() else {
                    continue;
                };
                let hardware = active.name() != "openh264";
                let decoded = match active.decode(&video.data) {
                    Ok(decoded) => decoded,
                    Err(_) if hardware => {
                        // Hardware decode failed: software for the rest of
                        // the session, from the next key frame.
                        if let Ok(software) = codec::soft::Decoder::new() {
                            decoder = Some(Box::new(software));
                            shared.net.lock().unwrap().decoder = "openh264".into();
                        }
                        need_key = true;
                        sender.send(Frame::new(
                            Channel::Video,
                            kind::VIDEO_KEY_REQUEST,
                            Vec::new(),
                        ));
                        continue;
                    }
                    Err(_) => {
                        need_key = true;
                        sender.send(Frame::new(
                            Channel::Video,
                            kind::VIDEO_KEY_REQUEST,
                            Vec::new(),
                        ));
                        continue;
                    }
                };
                need_key = false;
                let Some(planes) = decoded else {
                    continue;
                };
                let mut picture = shared.picture.lock().unwrap();
                let width = picture.width.min(planes.width);
                let height = picture.height.min(planes.height);
                let stride = picture.width as usize;
                let bounds = Rect::new(0, 0, width, height);
                for rect in &video.dirty {
                    let Some(rect) = rect.intersect(&bounds) else {
                        continue;
                    };
                    i420_to_xrgb(
                        planes.y,
                        planes.u,
                        planes.v,
                        planes.y_stride,
                        planes.uv_stride,
                        rect,
                        &mut picture.pixels,
                        stride,
                    );
                    picture.dirty.push(rect);
                }
                picture.captured_ms = Some(video.captured_ms);
                drop(picture);
                let mut net = shared.net.lock().unwrap();
                net.frames_shown += 1;
                net.last_frame_at = Some(Instant::now());
            }
            (Channel::Video, kind::VIDEO_REFINE) => {
                let Ok(refine) = Refine::decode(&frame.payload) else {
                    continue;
                };
                sender.send(Frame::new(
                    Channel::Video,
                    kind::VIDEO_ACK,
                    Ack {
                        id: refine.id,
                        bytes: frame.payload.len() as u32,
                        hold_us,
                    }
                    .encode(),
                ));
                let mut picture = shared.picture.lock().unwrap();
                let bounds = Rect::new(0, 0, picture.width, picture.height);
                if refine.rect.intersect(&bounds) != Some(refine.rect) {
                    continue;
                }
                let Ok(pixels) = crate::lossless::decode(&refine.data, refine.rect) else {
                    continue;
                };
                let stride = picture.width as usize;
                let width = refine.rect.w as usize;
                for (row, line) in pixels.chunks_exact(width).enumerate() {
                    let start = (refine.rect.y as usize + row) * stride + refine.rect.x as usize;
                    picture.pixels[start..start + width].copy_from_slice(line);
                }
                picture.dirty.push(refine.rect);
            }
            (Channel::Cursor, kind::CURSOR_SHAPE) => {
                if let Ok(shape) = CursorShape::decode(&frame.payload) {
                    shared.net.lock().unwrap().cursor_shapes.push(shape);
                }
            }
            (Channel::Cursor, kind::CURSOR_POS) => {
                if let Ok(position) = CursorPos::decode(&frame.payload) {
                    shared.net.lock().unwrap().cursor_pos = Some(position);
                }
            }
            (Channel::Audio, kind::AUDIO_PACKET) => {
                wake = false;
                if audio_on.load(Ordering::Relaxed) {
                    if player.is_none() {
                        player = crate::audio::Player::new().ok();
                    }
                    if let Some(player) = player.as_mut() {
                        player.play(&frame.payload);
                    }
                } else {
                    player = None;
                }
            }
            (Channel::Clipboard, kind::CLIP_DATA) => {
                if let Ok(data) = proto::parse_clip(&frame.payload) {
                    shared.net.lock().unwrap().clip_in = Some(data);
                }
            }
            (Channel::Files, kind::FILE_PROGRESS) => {
                if let Some(progress) = files::parse_progress(&frame.payload) {
                    shared.net.lock().unwrap().file_progress.push(progress);
                }
            }
            (Channel::Files, kind::FILE_RESULT) => {
                if let Ok(result) = frame.parse_json::<proto::FileResult>() {
                    shared.net.lock().unwrap().file_results.push(result);
                }
            }
            _ => wake = false,
        }
        if wake {
            waker.wake();
        }
    }
}

// ---------------------------------------------------------------------------
// UI side.

struct Surface {
    width: u32,
    height: u32,
    seg: shm::Seg,
    addr: *mut u8,
    size: usize,
    pixmap: xproto::Pixmap,
    gc: xproto::Gcontext,
    source: render::Picture,
    scale: f64,
    offset: (i32, i32),
}

struct Render {
    window_picture: render::Picture,
    rgb_format: render::Pictformat,
    argb_format: render::Pictformat,
}

fn find_formats(
    x: &X,
) -> Result<(render::Pictformat, render::Pictformat, render::Pictformat), String> {
    let reply = render::query_pict_formats(&x.c)
        .map_err(|error| error.to_string())?
        .reply()
        .map_err(|error| error.to_string())?;
    let direct = |depth: u8, alpha: bool| {
        reply
            .formats
            .iter()
            .find(|format| {
                format.depth == depth
                    && format.type_ == render::PictType::DIRECT
                    && format.direct.red_mask == 0xff
                    && format.direct.red_shift == 16
                    && format.direct.blue_shift == 0
                    && (format.direct.alpha_mask != 0) == alpha
            })
            .map(|format| format.id)
    };
    let rgb = direct(24, false).ok_or("no 24-bit RENDER format")?;
    let argb = direct(32, true).ok_or("no ARGB32 RENDER format")?;
    let visual = x.c.setup().roots[x.screen_no()].root_visual;
    let window = reply
        .screens
        .iter()
        .flat_map(|screen| screen.depths.iter())
        .flat_map(|depth| depth.visuals.iter())
        .find(|entry| entry.visual == visual)
        .map(|entry| entry.format)
        .unwrap_or(rgb);
    Ok((rgb, argb, window))
}

fn fixed(value: f64) -> render::Fixed {
    (value * 65536.0).round() as render::Fixed
}

impl Surface {
    fn new(x: &X, render: &Render, width: u32, height: u32) -> Result<Surface, String> {
        let size = (width * height * 4).max(4) as usize;
        let name = c"niruremote-view";
        let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err("memfd".into());
        }
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        if unsafe { libc::ftruncate(fd, size as libc::off_t) } != 0 {
            return Err("ftruncate".into());
        }
        let addr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if addr == libc::MAP_FAILED {
            return Err("mmap".into());
        }
        let seg = x.c.generate_id().map_err(|error| error.to_string())?;
        x.c.shm_attach_fd(seg, owned, true)
            .map_err(|error| error.to_string())?
            .check()
            .map_err(|error| format!("MIT-SHM: {error}"))?;
        let pixmap = x.c.generate_id().map_err(|error| error.to_string())?;
        x.c.create_pixmap(24, pixmap, x.win, width.max(1) as u16, height.max(1) as u16)
            .map_err(|error| error.to_string())?;
        let gc = x.c.generate_id().map_err(|error| error.to_string())?;
        x.c.create_gc(
            gc,
            pixmap,
            &xproto::CreateGCAux::new().graphics_exposures(0),
        )
        .map_err(|error| error.to_string())?;
        let source = x.c.generate_id().map_err(|error| error.to_string())?;
        x.c.render_create_picture(
            source,
            pixmap,
            render.rgb_format,
            &render::CreatePictureAux::new().repeat(render::Repeat::PAD),
        )
        .map_err(|error| error.to_string())?;
        Ok(Surface {
            width,
            height,
            seg,
            addr: addr.cast(),
            size,
            pixmap,
            gc,
            source,
            scale: 1.0,
            offset: (0, 0),
        })
    }

    fn destroy(&mut self, x: &X) {
        let _ = x.c.render_free_picture(self.source);
        let _ = x.c.free_gc(self.gc);
        let _ = x.c.free_pixmap(self.pixmap);
        let _ = x.c.shm_detach(self.seg);
        unsafe {
            libc::munmap(self.addr.cast(), self.size);
        }
    }

    /// Fit the picture into the window, keeping its aspect ratio.
    fn layout(&mut self, x: &X, window: (u32, u32)) {
        let scale_x = window.0 as f64 / self.width.max(1) as f64;
        let scale_y = window.1 as f64 / self.height.max(1) as f64;
        let scale = scale_x.min(scale_y);
        let scale = if (scale - 1.0).abs() < 0.002 {
            1.0
        } else {
            scale
        };
        self.scale = scale;
        let shown = (
            (self.width as f64 * scale).round() as i32,
            (self.height as f64 * scale).round() as i32,
        );
        self.offset = (
            (window.0 as i32 - shown.0) / 2,
            (window.1 as i32 - shown.1) / 2,
        );
        let inverse = 1.0 / scale;
        let transform = render::Transform {
            matrix11: fixed(inverse),
            matrix12: 0,
            matrix13: 0,
            matrix21: 0,
            matrix22: fixed(inverse),
            matrix23: 0,
            matrix31: 0,
            matrix32: 0,
            matrix33: fixed(1.0),
        };
        let _ = x.c.render_set_picture_transform(self.source, transform);
        let filter: &[u8] = if scale == 1.0 {
            b"nearest"
        } else {
            b"bilinear"
        };
        let _ = x.c.render_set_picture_filter(self.source, filter, &[]);
    }

    /// Window rectangle covering source rectangle `rect`.
    fn to_window(&self, rect: Rect) -> (i32, i32, i32, i32) {
        let x0 = (self.offset.0 as f64 + rect.x as f64 * self.scale).floor() as i32 - 1;
        let y0 = (self.offset.1 as f64 + rect.y as f64 * self.scale).floor() as i32 - 1;
        let x1 = (self.offset.0 as f64 + rect.right() as f64 * self.scale).ceil() as i32 + 1;
        let y1 = (self.offset.1 as f64 + rect.bottom() as f64 * self.scale).ceil() as i32 + 1;
        let shown_w = (self.width as f64 * self.scale).round() as i32;
        let shown_h = (self.height as f64 * self.scale).round() as i32;
        let x0 = x0.max(self.offset.0);
        let y0 = y0.max(self.offset.1);
        let x1 = x1.min(self.offset.0 + shown_w);
        let y1 = y1.min(self.offset.1 + shown_h);
        (x0, y0, (x1 - x0).max(0), (y1 - y0).max(0))
    }

    /// Window point to source pixel.
    fn to_source(&self, wx: i32, wy: i32) -> (i32, i32) {
        let sx = ((wx - self.offset.0) as f64 / self.scale).floor() as i32;
        let sy = ((wy - self.offset.1) as f64 / self.scale).floor() as i32;
        (
            sx.clamp(0, self.width as i32 - 1),
            sy.clamp(0, self.height as i32 - 1),
        )
    }
}

struct Ui {
    x: X,
    render: Render,
    surface: Option<Surface>,
    window: (u32, u32),
    theme: nirukit::theme::Theme,
    text: Option<nirukit::text::Text>,
    scale: f32,
    sender: LinkSender,
    shared: Arc<Shared>,
    args: Args,
    focused: bool,
    grabbed: bool,
    released_by_user: bool,
    overlay: bool,
    fullscreen: bool,
    audio_on: Arc<std::sync::atomic::AtomicBool>,
    cursors: HashMap<u32, xproto::Cursor>,
    last_motion: Option<(i32, i32)>,
    pending_motion: Option<(i32, i32)>,
    next_motion_at: Instant,
    outgoing: Vec<Outgoing>,
    next_file_id: u32,
    dnd: nirukit::xdnd::Target,
    clip_last_hash: u64,
    clip_waiting_targets: bool,
    clip_reading: Option<&'static str>,
    toast: Option<(String, Instant)>,
    stats_shown: Option<(u32, u32, u32)>,
    resize_due: Option<Instant>,
    last_sent_size: (u32, u32),
    session: ClientSession,
    last_record_write: Option<Instant>,
}

fn initial_size(x: &X, kind: &str) -> (u32, u32) {
    let (width, height) = x.screen_size();
    let (width, height) = (width.max(640) as u32, height.max(480) as u32);
    if kind == "desktop" {
        ((width * 4 / 5) & !1, (height * 4 / 5) & !1)
    } else {
        (width * 3 / 4, height * 3 / 4)
    }
}

fn run(args: Args) -> Result<(), String> {
    crate::util::ensure_ssh_agent_env();
    let title = format!("{} ({})", sanitize(&args.name), args.kind);
    let mut x = X::open(&Spec {
        pos: (0, 0),
        size: (960, 600),
        min: (320, 200),
        title: &title,
        class: VIEWER_CLASS,
        kind: WinKind::Normal,
    })
    .map_err(|error| format!("cannot open a window: {error}"))?;
    let size = initial_size(&x, &args.kind);
    x.move_resize(None, size.0, size.1);
    x.c.change_window_attributes(
        x.win,
        &xproto::ChangeWindowAttributesAux::new()
            .event_mask(
                xproto::EventMask::KEY_PRESS
                    | xproto::EventMask::KEY_RELEASE
                    | xproto::EventMask::BUTTON_PRESS
                    | xproto::EventMask::BUTTON_RELEASE
                    | xproto::EventMask::POINTER_MOTION
                    | xproto::EventMask::ENTER_WINDOW
                    | xproto::EventMask::LEAVE_WINDOW
                    | xproto::EventMask::FOCUS_CHANGE
                    | xproto::EventMask::EXPOSURE
                    | xproto::EventMask::STRUCTURE_NOTIFY
                    | xproto::EventMask::PROPERTY_CHANGE,
            )
            .background_pixel(0),
    )
    .map_err(|error| error.to_string())?;
    x.set_xdnd_aware(x.win).map_err(|error| error.to_string())?;
    watch_clipboard(&mut x);
    x.map().map_err(|error| error.to_string())?;
    let theme = nirukit::theme::load(x.root_theme().as_deref());
    let scale = nirukit::look::detect_scale(&x.c, x.screen_no());
    nirukit::look::set_scale(scale);
    let text = nirukit::look::sans()
        .or_else(|_| nirukit::look::mono())
        .ok();
    let (rgb, argb, window_format) = find_formats(&x)?;
    let window_picture = x.c.generate_id().map_err(|error| error.to_string())?;
    x.c.render_create_picture(
        window_picture,
        x.win,
        window_format,
        &render::CreatePictureAux::new(),
    )
    .map_err(|error| error.to_string())?;

    let waker = Waker::new()?;
    let mut child = spawn_transport(&args)?;
    let stdin = child.stdin.take().ok_or("ssh has no stdin")?;
    let stdout = child.stdout.take().ok_or("ssh has no stdout")?;
    let stderr = child.stderr.take();
    let stderr_text = Arc::new(Mutex::new(String::new()));
    if let Some(mut stderr) = stderr {
        let text = Arc::clone(&stderr_text);
        std::thread::spawn(move || {
            use std::io::Read;
            let mut buffer = [0u8; 4096];
            while let Ok(count) = stderr.read(&mut buffer) {
                if count == 0 {
                    break;
                }
                let mut text = text.lock().unwrap();
                if text.len() < 8192 {
                    text.push_str(&String::from_utf8_lossy(&buffer[..count]));
                }
            }
        });
    }
    let mut stdin = stdin;
    stdin
        .write_all(&proto::client_preamble())
        .map_err(|error| error.to_string())?;
    let fail = waker.clone();
    let (sender, writer) = link::spawn_writer(stdin, move || fail.wake());
    send_hello(&sender, &args, size);

    let shared = Arc::new(Shared {
        picture: Mutex::new(Picture::default()),
        net: Mutex::new(NetState::default()),
    });
    let audio_on = Arc::new(std::sync::atomic::AtomicBool::new(
        args.audio.unwrap_or(args.kind == "desktop"),
    ));
    {
        let sender = sender.clone();
        let shared = Arc::clone(&shared);
        let waker = waker.clone();
        let audio_on = Arc::clone(&audio_on);
        std::thread::Builder::new()
            .name("net".into())
            .spawn(move || net_thread(stdout, sender, shared, waker, audio_on))
            .map_err(|error| error.to_string())?;
    }
    let (signal_tx, signal_rx) = std::sync::mpsc::channel();
    let signalled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    if crate::events::watch_signals(signal_tx).is_ok() {
        let waker = waker.clone();
        let signalled = Arc::clone(&signalled);
        std::thread::spawn(move || {
            while signal_rx.recv().is_ok() {
                signalled.store(true, std::sync::atomic::Ordering::SeqCst);
                waker.wake();
            }
        });
    }

    let session = ClientSession {
        id: format!("{}-{}", std::process::id(), now_secs()),
        pid: std::process::id(),
        target: if args.local {
            "localhost".into()
        } else {
            args.host.clone()
        },
        name: args.name.clone(),
        kind: args.kind.clone(),
        protocol: "nirux".into(),
        started: now_secs(),
        stats: SessionStats::default(),
    };
    let _ = crate::util::ensure_private_dir(&runtime_dir());
    let _ = crate::util::write_json(&client_record_path(session.pid), &session);

    let mut ui = Ui {
        x,
        render: Render {
            window_picture,
            rgb_format: rgb,
            argb_format: argb,
        },
        surface: None,
        window: size,
        theme,
        text,
        scale,
        sender: sender.clone(),
        shared: Arc::clone(&shared),
        args,
        focused: false,
        grabbed: false,
        released_by_user: false,
        overlay: false,
        fullscreen: false,
        audio_on,
        cursors: HashMap::new(),
        last_motion: None,
        pending_motion: None,
        next_motion_at: Instant::now(),
        outgoing: Vec::new(),
        next_file_id: 1,
        dnd: nirukit::xdnd::Target::new(),
        clip_last_hash: 0,
        clip_waiting_targets: false,
        clip_reading: None,
        toast: None,
        stats_shown: None,
        resize_due: None,
        last_sent_size: size,
        session,
        last_record_write: None,
    };
    let result = ui.run(&waker, &signalled, &mut child, &stderr_text);
    sender.send(Frame::new(Channel::Control, kind::BYE, Vec::new()));
    sender.close();
    let _ = writer.join();
    crate::util::stop_child(&mut child, Duration::from_secs(2));
    let _ = std::fs::remove_file(client_record_path(std::process::id()));
    result
}

/// Ask XFixes to report every new owner of this machine's CLIPBOARD, so a
/// copy made while the viewer already has focus reaches the host too (until
/// 0.3.1 only focusing the viewer offered the clipboard). Without XFixes the
/// clipboard is still offered on focus.
fn watch_clipboard(x: &mut X) {
    use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
    let ok =
        x.c.xfixes_query_version(5, 0)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some();
    if ok {
        let clipboard = x.ext().clipboard;
        let _ = x.c.xfixes_select_selection_input(
            x.win,
            clipboard,
            SelectionEventMask::SET_SELECTION_OWNER,
        );
    }
}

fn keysym_is(keysym: u32, ascii: u8) -> bool {
    keysym == ascii as u32 || keysym == ascii.to_ascii_uppercase() as u32
}

const XK_ESCAPE: u32 = 0xff1b;

impl Ui {
    fn run(
        &mut self,
        waker: &Waker,
        signalled: &std::sync::atomic::AtomicBool,
        child: &mut Child,
        stderr_text: &Mutex<String>,
    ) -> Result<(), String> {
        let mut next_ping = Instant::now() + Duration::from_secs(2);
        let mut ended_at: Option<Instant> = None;
        self.paint_message(&format!("Connecting to {}…", sanitize(&self.args.name)));
        loop {
            if signalled.load(std::sync::atomic::Ordering::SeqCst) {
                return Ok(());
            }
            loop {
                let event = match self.x.c.poll_for_event() {
                    Ok(Some(event)) => event,
                    Ok(None) => break,
                    Err(error) => return Err(format!("X connection: {error}")),
                };
                if !self.event(event)? {
                    return Ok(());
                }
            }
            let now = Instant::now();
            if ended_at.is_none() {
                let (ended, error) = {
                    let net = self.shared.net.lock().unwrap();
                    (net.ended.clone(), net.error.clone())
                };
                if ended.is_some() || error.is_some() || self.sender.failed() {
                    let _ = child.try_wait();
                    let mut message = error
                        .or(ended)
                        .unwrap_or_else(|| "the connection closed".into());
                    let ssh = stderr_text.lock().unwrap().trim().to_string();
                    if !ssh.is_empty() && !message.contains(&ssh) {
                        let last = ssh.lines().last().unwrap_or("").to_string();
                        message = format!("{message}: {}", sanitize(&last));
                    }
                    eprintln!("niruremote-viewer: {message}");
                    self.ungrab();
                    self.paint_message(&format!("Disconnected. {message}"));
                    ended_at = Some(now);
                }
            }
            if let Some(at) = ended_at {
                if now.duration_since(at) > Duration::from_secs(8) {
                    return Ok(());
                }
            } else {
                self.update(now)?;
                if now >= next_ping {
                    self.sender.send(proto::ping(crate::util::monotonic_ms()));
                    next_ping = now + PING_EVERY;
                }
            }
            let _ = self.x.c.flush();
            let deadline = wake::earliest(&[
                ended_at.map(|at| at + Duration::from_secs(8)),
                ended_at.is_none().then_some(next_ping),
                self.pending_motion.map(|_| self.next_motion_at),
                self.toast.as_ref().map(|(_, until)| *until),
                self.resize_due,
                self.stats_tick(),
            ]);
            wake::wait(&[self.x.c.stream().as_raw_fd(), waker.fd()], deadline);
            waker.drain();
        }
    }

    /// While the overlay is up and frames flow, redraw it once a second.
    fn stats_tick(&self) -> Option<Instant> {
        let net = self.shared.net.lock().unwrap();
        let recent = net
            .last_frame_at
            .is_some_and(|at| at.elapsed() < Duration::from_secs(2));
        (recent || !self.outgoing.is_empty()).then(|| Instant::now() + Duration::from_secs(1))
    }

    /// Bring the window up to date with what the network thread produced.
    fn update(&mut self, now: Instant) -> Result<(), String> {
        // New video size.
        let resized = {
            let mut picture = self.shared.picture.lock().unwrap();
            std::mem::replace(&mut picture.resized, false)
                .then_some((picture.width, picture.height))
        };
        if let Some((width, height)) = resized {
            if let Some(mut old) = self.surface.take() {
                old.destroy(&self.x);
            }
            let mut surface = Surface::new(&self.x, &self.render, width, height)?;
            surface.layout(&self.x, self.window);
            self.surface = Some(surface);
            self.fill_borders();
        }
        self.blit();
        self.apply_net_updates(now);
        if let Some(due) = self.resize_due {
            if now >= due {
                self.resize_due = None;
                let size = self.window;
                if size != self.last_sent_size && self.args.kind == "desktop" {
                    self.last_sent_size = size;
                    let mut out = proto::Out::default();
                    out.u32(size.0 & !1).u32(size.1 & !1);
                    self.sender
                        .send(Frame::new(Channel::Control, kind::RESIZE, out.done()));
                }
            }
        }
        if let Some((x, y)) = self.pending_motion {
            if now >= self.next_motion_at {
                self.pending_motion = None;
                self.send_motion(x, y, now);
            }
        }
        self.pump_files();
        if self.toast.as_ref().is_some_and(|(_, until)| now >= *until) {
            self.toast = None;
            self.full_repaint();
        }
        self.draw_overlays(now);
        self.write_record(now);
        Ok(())
    }

    fn blit(&mut self) {
        let Some(surface) = self.surface.as_ref() else {
            return;
        };
        let captured;
        let dirty = {
            let mut picture = self.shared.picture.lock().unwrap();
            if picture.dirty.is_empty()
                || picture.width != surface.width
                || picture.height != surface.height
            {
                return;
            }
            let dirty = std::mem::take(&mut picture.dirty);
            captured = picture.captured_ms.take();
            let stride = picture.width as usize;
            let target = unsafe {
                std::slice::from_raw_parts_mut(surface.addr.cast::<u32>(), surface.size / 4)
            };
            for rect in &dirty {
                for row in rect.y as usize..rect.bottom() as usize {
                    let start = row * stride + rect.x as usize;
                    let end = start + rect.w as usize;
                    target[start..end].copy_from_slice(&picture.pixels[start..end]);
                }
            }
            dirty
        };
        let merged = merge_rects(dirty);
        for rect in &merged {
            let _ = self.x.c.shm_put_image(
                surface.pixmap,
                surface.gc,
                surface.width as u16,
                surface.height as u16,
                rect.x as u16,
                rect.y as u16,
                rect.w as u16,
                rect.h as u16,
                rect.x as i16,
                rect.y as i16,
                24,
                ImageFormat::Z_PIXMAP.into(),
                false,
                surface.seg,
                0,
            );
        }
        for rect in &merged {
            let (x, y, w, h) = surface.to_window(*rect);
            if w > 0 && h > 0 {
                let _ = self.x.c.render_composite(
                    PictOp::SRC,
                    surface.source,
                    x11rb::NONE,
                    self.render.window_picture,
                    (x - surface.offset.0) as i16,
                    (y - surface.offset.1) as i16,
                    0,
                    0,
                    x as i16,
                    y as i16,
                    w as u16,
                    h as u16,
                );
            }
        }
        // The server must have read the segment before the next copy.
        let _ = self.x.sync();
        // Capture-to-screen time; only meaningful when host and viewer
        // share a clock (tests on one machine).
        if let Some(captured) = captured {
            if std::env::var_os("NIRUREMOTE_TRACE").is_some() {
                let latency = crate::util::monotonic_ms().saturating_sub(captured);
                eprintln!("trace latency_ms={latency}");
            }
        }
        if self.overlay {
            self.stats_shown = None;
        }
    }

    fn full_repaint(&mut self) {
        let Some(surface) = self.surface.as_ref() else {
            return;
        };
        let rect = Rect::new(0, 0, surface.width, surface.height);
        let (x, y, w, h) = surface.to_window(rect);
        let _ = self.x.c.render_composite(
            PictOp::SRC,
            surface.source,
            x11rb::NONE,
            self.render.window_picture,
            (x - surface.offset.0) as i16,
            (y - surface.offset.1) as i16,
            0,
            0,
            x as i16,
            y as i16,
            w as u16,
            h as u16,
        );
        self.fill_borders();
        self.stats_shown = None;
    }

    fn fill_borders(&self) {
        let Some(surface) = self.surface.as_ref() else {
            return;
        };
        let background = self.theme.palette.background;
        let color = render::Color {
            red: (((background >> 16) & 0xff) * 257) as u16,
            green: (((background >> 8) & 0xff) * 257) as u16,
            blue: ((background & 0xff) * 257) as u16,
            alpha: 0xffff,
        };
        let shown_w = (surface.width as f64 * surface.scale).round() as i32;
        let shown_h = (surface.height as f64 * surface.scale).round() as i32;
        let (ox, oy) = surface.offset;
        let (ww, wh) = (self.window.0 as i32, self.window.1 as i32);
        let bars = [
            (0, 0, ww, oy),
            (0, oy + shown_h, ww, wh - oy - shown_h),
            (0, oy, ox, shown_h),
            (ox + shown_w, oy, ww - ox - shown_w, shown_h),
        ];
        let rectangles: Vec<xproto::Rectangle> = bars
            .iter()
            .filter(|bar| bar.2 > 0 && bar.3 > 0)
            .map(|bar| xproto::Rectangle {
                x: bar.0 as i16,
                y: bar.1 as i16,
                width: bar.2 as u16,
                height: bar.3 as u16,
            })
            .collect();
        if !rectangles.is_empty() {
            let _ = self.x.c.render_fill_rectangles(
                PictOp::SRC,
                self.render.window_picture,
                color,
                &rectangles,
            );
        }
    }

    fn apply_net_updates(&mut self, now: Instant) {
        let (shapes, clip, progress, results) = {
            let mut net = self.shared.net.lock().unwrap();
            (
                std::mem::take(&mut net.cursor_shapes),
                net.clip_in.take(),
                std::mem::take(&mut net.file_progress),
                std::mem::take(&mut net.file_results),
            )
        };
        for shape in shapes {
            self.set_cursor(&shape);
        }
        if let Some((mime, data)) = clip {
            self.clip_from_host(&mime, data);
        }
        for (id, bytes) in progress {
            if let Some(file) = self.outgoing.iter_mut().find(|file| file.id == id) {
                file.acked = bytes;
            }
        }
        for result in results {
            if let Some(index) = self.outgoing.iter().position(|file| file.id == result.id) {
                let file = self.outgoing.remove(index);
                let message = if result.ok {
                    format!("Sent {} ({})", file.name, human_size(file.size))
                } else {
                    format!(
                        "{} was not sent: {}",
                        file.name,
                        sanitize(result.error.as_deref().unwrap_or("failed"))
                    )
                };
                self.show_toast(message, now);
            }
        }
    }

    fn show_toast(&mut self, message: String, now: Instant) {
        self.toast = Some((message, now + Duration::from_secs(4)));
        self.stats_shown = None;
    }

    fn set_cursor(&mut self, shape: &CursorShape) {
        if shape.width == 0 || shape.height == 0 {
            return;
        }
        let cursor = if let Some(cursor) = self.cursors.get(&shape.serial) {
            *cursor
        } else {
            let Ok(cursor) = self.make_cursor(shape) else {
                return;
            };
            if self.cursors.len() > 64 {
                for (_, old) in self.cursors.drain() {
                    let _ = self.x.c.free_cursor(old);
                }
            }
            self.cursors.insert(shape.serial, cursor);
            cursor
        };
        let _ = self.x.c.change_window_attributes(
            self.x.win,
            &xproto::ChangeWindowAttributesAux::new().cursor(cursor),
        );
    }

    fn make_cursor(&self, shape: &CursorShape) -> Result<xproto::Cursor, String> {
        let c = &self.x.c;
        let pixmap = c.generate_id().map_err(|error| error.to_string())?;
        c.create_pixmap(32, pixmap, self.x.win, shape.width, shape.height)
            .map_err(|error| error.to_string())?;
        let gc = c.generate_id().map_err(|error| error.to_string())?;
        c.create_gc(gc, pixmap, &xproto::CreateGCAux::new())
            .map_err(|error| error.to_string())?;
        let mut bytes = Vec::with_capacity(shape.pixels.len() * 4);
        for pixel in &shape.pixels {
            bytes.extend_from_slice(&pixel.to_le_bytes());
        }
        c.put_image(
            ImageFormat::Z_PIXMAP,
            pixmap,
            gc,
            shape.width,
            shape.height,
            0,
            0,
            0,
            32,
            &bytes,
        )
        .map_err(|error| error.to_string())?;
        let picture = c.generate_id().map_err(|error| error.to_string())?;
        c.render_create_picture(
            picture,
            pixmap,
            self.render.argb_format,
            &render::CreatePictureAux::new(),
        )
        .map_err(|error| error.to_string())?;
        let cursor = c.generate_id().map_err(|error| error.to_string())?;
        c.render_create_cursor(cursor, picture, shape.xhot, shape.yhot)
            .map_err(|error| error.to_string())?;
        let _ = c.render_free_picture(picture);
        let _ = c.free_gc(gc);
        let _ = c.free_pixmap(pixmap);
        Ok(cursor)
    }

    // -- drawing of messages and overlays (nirukit look) --------------------

    fn paint_message(&mut self, message: &str) {
        let (w, h) = (self.window.0 as i32, self.window.1 as i32);
        let palette = self.theme.palette.clone();
        let Some(text) = self.text.as_mut() else {
            return;
        };
        let size = text.size(self.theme.font_px.max(13.0) * self.scale);
        let line_h = size.ascent + size.ascent / 2 + 8;
        let lines = text.wrap(message, size, (w - 80).max(100));
        let box_h = (lines.len() as i32 * line_h + 40).min(h);
        let box_w = (w - 40).clamp(100, 900);
        let rect = nirukit::canvas::Rect::new((w - box_w) / 2, (h - box_h) / 2, box_w, box_h);
        let mut tiles = Vec::new();
        X::tiles(nirukit::canvas::Rect::new(0, 0, w, h), &mut tiles);
        for tile in tiles {
            let mut canvas = self.x.canvas();
            canvas.set_tile(tile);
            canvas.fill(tile, palette.background);
            nirukit::look::card(&mut canvas, rect, &palette);
            for (index, line) in lines.iter().enumerate() {
                text.draw(
                    &mut canvas,
                    rect.x + 20,
                    rect.y + 20 + index as i32 * line_h,
                    line,
                    size,
                    palette.foreground,
                );
            }
            let _ = self.x.present(&canvas, 0);
            let _ = self.x.sync();
        }
    }

    fn draw_overlays(&mut self, now: Instant) {
        let net_info = {
            let net = self.shared.net.lock().unwrap();
            (
                net.rtt_ms.unwrap_or(0),
                net.host_stats.clone(),
                net.decoder.clone(),
                net.status.locker.clone(),
            )
        };
        let (rtt, stats, decoder, locker) = net_info;
        self.session.stats = SessionStats {
            rtt_ms: rtt,
            fps: (stats.fps * 10.0).round() / 10.0,
            kbps: stats.kbps + stats.refine_kbps,
            codec: format!("h264 {}/{}", stats.encoder, decoder),
            loss: 0.0,
        };
        let mut lines: Vec<String> = Vec::new();
        if self.overlay {
            lines.push(format!(
                "{} ms · {:.0} fps · {} kbit/s",
                rtt,
                stats.fps,
                stats.kbps + stats.refine_kbps
            ));
            lines.push(format!(
                "target {} kbit/s · h264 {} → {}",
                stats.target_kbps, stats.encoder, decoder
            ));
            if stats.encode_ms > 0.0 {
                lines.push(format!("encode {:.1} ms", stats.encode_ms));
            }
            if let Some(locker) = &locker {
                lines.push(format!("remote screen locked ({})", sanitize(locker)));
            }
            if !self.grabbed {
                lines.push("keys stay on this machine".into());
            }
        }
        for file in &self.outgoing {
            lines.push(format!(
                "Sending {} · {} · {:.0} % (Ctrl+Alt+Shift+X cancels)",
                file.name,
                human_size(file.size),
                file.progress() * 100.0
            ));
        }
        if let Some((toast, until)) = &self.toast {
            if now < *until {
                lines.push(toast.clone());
            }
        }
        let signature = (
            lines.iter().map(|line| line.len() as u32).sum::<u32>(),
            rtt / 10 + stats.kbps,
            lines.len() as u32,
        );
        if lines.is_empty() || self.stats_shown == Some(signature) {
            return;
        }
        self.stats_shown = Some(signature);
        let palette = self.theme.palette.clone();
        let Some(text) = self.text.as_mut() else {
            return;
        };
        let size = text.size((self.theme.font_px.max(12.0) - 1.0) * self.scale);
        let line_h = size.ascent + size.ascent / 2 + 4;
        let width = lines
            .iter()
            .map(|line| text.width(line, size))
            .max()
            .unwrap_or(0)
            + 24;
        let height = lines.len() as i32 * line_h + 16;
        let w = (self.window.0 as i32).min(width);
        let rect = nirukit::canvas::Rect::new(self.window.0 as i32 - w - 8, 8, w, height);
        // Repaint the video under the old box first.
        if let Some(surface) = self.surface.as_ref() {
            let (sx, sy) = surface.to_source(rect.x, rect.y);
            let (ex, ey) = surface.to_source(rect.right(), rect.bottom());
            let _ = (sx, sy, ex, ey);
        }
        let mut canvas = self.x.canvas();
        if (rect.w * rect.h) as usize > canvas.capacity() {
            return;
        }
        canvas.set_tile(rect);
        canvas.fill(rect, palette.surface);
        canvas.frame(rect, palette.border, 1);
        for (index, line) in lines.iter().enumerate() {
            text.draw(
                &mut canvas,
                rect.x + 12,
                rect.y + 8 + index as i32 * line_h,
                line,
                size,
                palette.foreground,
            );
        }
        let _ = self.x.present(&canvas, 0);
        let _ = self.x.sync();
    }

    fn write_record(&mut self, now: Instant) {
        if self
            .last_record_write
            .is_some_and(|at| now.duration_since(at) < Duration::from_secs(1))
        {
            return;
        }
        let path = client_record_path(self.session.pid);
        let previous: Option<ClientSession> = crate::util::read_json(&path);
        if previous.as_ref() != Some(&self.session) {
            let _ = crate::util::write_json(&path, &self.session);
            self.last_record_write = Some(now);
        }
    }

    // -- input --------------------------------------------------------------

    fn grab(&mut self) {
        if self.grabbed || self.released_by_user || self.args.view_only {
            return;
        }
        let reply = self
            .x
            .c
            .grab_keyboard(
                true,
                self.x.win,
                x11rb::CURRENT_TIME,
                xproto::GrabMode::ASYNC,
                xproto::GrabMode::ASYNC,
            )
            .ok()
            .and_then(|cookie| cookie.reply().ok());
        self.grabbed = reply.is_some_and(|reply| reply.status == xproto::GrabStatus::SUCCESS);
    }

    fn ungrab(&mut self) {
        if self.grabbed {
            let _ = self.x.c.ungrab_keyboard(x11rb::CURRENT_TIME);
            self.grabbed = false;
        }
    }

    fn send_input(&self, event: InputEvent) {
        if !self.args.view_only {
            self.sender.send(event.to_frame());
        }
    }

    fn send_motion(&mut self, wx: i32, wy: i32, now: Instant) {
        let Some(surface) = self.surface.as_ref() else {
            return;
        };
        let (x, y) = surface.to_source(wx, wy);
        if self.last_motion == Some((x, y)) {
            return;
        }
        self.last_motion = Some((x, y));
        self.next_motion_at = now + Duration::from_millis(8);
        self.send_input(InputEvent::Motion { x, y });
    }

    /// Handle one X event; false ends the viewer.
    fn event(&mut self, event: Event) -> Result<bool, String> {
        if let Some(drop) = self.dnd.handle(&mut self.x, &event) {
            self.drop_event(drop);
            return Ok(true);
        }
        if let Event::SelectionRequest(request) = &event {
            if !self.x.serve(request) {
                let _ = self.x.answer_offer(request, &nirukit::clip::Offer::new());
            }
            return Ok(true);
        }
        if self.x.serve_incr(&event) {
            return Ok(true);
        }
        if let Some(received) = self.x.receive(&event, None) {
            if let nirukit::clip::Recv::Done(received) = received {
                self.clip_received(received);
            }
            return Ok(true);
        }
        match event {
            Event::ClientMessage(message) => {
                if message.type_ == self.x.atoms.wm_protocols
                    && message.data.as_data32()[0] == self.x.atoms.wm_delete
                {
                    return Ok(false);
                }
            }
            Event::DestroyNotify(_) => return Ok(false),
            Event::Expose(expose) => {
                if expose.count == 0 {
                    if self.surface.is_some() {
                        self.full_repaint();
                    } else {
                        let message = format!("Connecting to {}…", sanitize(&self.args.name));
                        self.paint_message(&message);
                    }
                }
            }
            Event::ConfigureNotify(configure) => {
                let size = (configure.width as u32, configure.height as u32);
                if size != self.window {
                    self.window = size;
                    if let Some(surface) = self.surface.as_mut() {
                        surface.layout(&self.x, size);
                    }
                    self.full_repaint();
                    if self.args.kind == "desktop" {
                        self.resize_due = Some(Instant::now() + Duration::from_millis(400));
                    }
                }
            }
            Event::FocusIn(focus) => {
                if focus.mode == xproto::NotifyMode::GRAB
                    || focus.mode == xproto::NotifyMode::UNGRAB
                {
                    return Ok(true);
                }
                self.focused = true;
                self.grab();
                self.sender
                    .send(Frame::new(Channel::Control, kind::FOCUS, vec![1]));
                self.clip_to_host_start();
            }
            Event::XfixesSelectionNotify(notify) => {
                // Something on this machine copied: offer it now if the
                // viewer has focus (else at the next focus, as before).
                if notify.selection == self.x.ext().clipboard
                    && notify.owner != self.x.win
                    && self.focused
                {
                    self.clip_to_host_start();
                }
            }
            Event::FocusOut(focus) => {
                if focus.mode == xproto::NotifyMode::GRAB
                    || focus.mode == xproto::NotifyMode::UNGRAB
                {
                    return Ok(true);
                }
                self.focused = false;
                self.ungrab();
                self.send_input(InputEvent::ReleaseAll);
                self.sender
                    .send(Frame::new(Channel::Control, kind::FOCUS, vec![0]));
            }
            Event::KeyPress(key) | Event::KeyRelease(key) => {
                let down = key.response_type & 0x7f == xproto::KEY_PRESS_EVENT;
                let keysym = self.x.keysym(key.detail, key.state);
                let ctrl_alt_shift = KeyButMask::CONTROL | KeyButMask::MOD1 | KeyButMask::SHIFT;
                if key.state.contains(ctrl_alt_shift) {
                    if down {
                        return Ok(self.command(keysym));
                    }
                    if keysym == XK_ESCAPE || b"sfaqx".iter().any(|c| keysym_is(keysym, *c)) {
                        return Ok(true);
                    }
                }
                if keysym == XK_ESCAPE && key.state.contains(KeyButMask::MOD4) {
                    if down {
                        self.lock_local();
                    }
                    return Ok(true);
                }
                self.send_input(InputEvent::Key {
                    keycode: key.detail,
                    down,
                });
            }
            Event::ButtonPress(button) | Event::ButtonRelease(button) => {
                let down = button.response_type & 0x7f == xproto::BUTTON_PRESS_EVENT;
                if down && self.released_by_user {
                    self.released_by_user = false;
                    self.grab();
                }
                self.send_motion(button.event_x as i32, button.event_y as i32, Instant::now());
                self.send_input(InputEvent::Button {
                    button: button.detail,
                    down,
                });
            }
            Event::MotionNotify(motion) => {
                let now = Instant::now();
                if now >= self.next_motion_at {
                    self.send_motion(motion.event_x as i32, motion.event_y as i32, now);
                } else {
                    self.pending_motion = Some((motion.event_x as i32, motion.event_y as i32));
                }
            }
            _ => {}
        }
        Ok(true)
    }

    /// A Ctrl+Alt+Shift command. False ends the viewer.
    fn command(&mut self, keysym: u32) -> bool {
        let now = Instant::now();
        if keysym == XK_ESCAPE {
            if self.grabbed {
                self.ungrab();
                self.released_by_user = true;
                self.send_input(InputEvent::ReleaseAll);
                self.show_toast(
                    "Keys stay on this machine; click the viewer to send them again".into(),
                    now,
                );
            } else {
                self.released_by_user = false;
                self.grab();
                self.show_toast("Keys go to the remote machine".into(), now);
            }
        } else if keysym_is(keysym, b's') {
            self.overlay = !self.overlay;
            self.stats_shown = None;
            if !self.overlay {
                self.full_repaint();
            }
        } else if keysym_is(keysym, b'f') {
            self.fullscreen = !self.fullscreen;
            let _ = self.x.set_fullscreen(self.fullscreen);
        } else if keysym_is(keysym, b'a') {
            let on = !self.audio_on.load(std::sync::atomic::Ordering::Relaxed);
            self.audio_on
                .store(on, std::sync::atomic::Ordering::Relaxed);
            self.sender.send(Frame::json(
                Channel::Control,
                kind::SETTINGS,
                &proto::Settings { audio: Some(on) },
            ));
            self.show_toast(
                if on {
                    "Sound on".into()
                } else {
                    "Sound off".into()
                },
                now,
            );
        } else if keysym_is(keysym, b'x') {
            for file in &mut self.outgoing {
                file.cancel(&self.sender);
            }
        } else if keysym_is(keysym, b'q') {
            return false;
        }
        true
    }

    fn lock_local(&mut self) {
        self.ungrab();
        self.send_input(InputEvent::ReleaseAll);
        for command in [&["niructl", "lock"][..], &["loginctl", "lock-session"][..]] {
            if let Some(binary) = crate::util::find_in_path(command[0]) {
                let _ = Command::new(binary)
                    .args(&command[1..])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
                return;
            }
        }
    }

    // -- files --------------------------------------------------------------

    fn drop_event(&mut self, event: nirukit::xdnd::DropEv) {
        use nirukit::xdnd::DropEv;
        let ext = self.x.ext();
        match event {
            DropEv::Enter { .. } | DropEv::Leave => {}
            DropEv::Position { action, .. } => {
                let accept = self.dnd.offers(ext.uri_list) && !self.args.view_only;
                self.dnd.status(
                    &mut self.x,
                    accept,
                    false,
                    if accept { ext.xdnd_copy } else { action },
                );
            }
            DropEv::Drop { time } => {
                if self.dnd.offers(ext.uri_list) {
                    self.dnd.fetch(&mut self.x, ext.uri_list, time);
                } else {
                    self.dnd.finish(&mut self.x, false, 0);
                }
            }
            DropEv::Data { data, .. } => {
                let paths = data
                    .map(|data| nirukit::clip::parse_uri_list(&data).0)
                    .unwrap_or_default();
                let ok = !paths.is_empty();
                for path in paths {
                    self.start_file(&path);
                }
                self.dnd.finish(&mut self.x, ok, ext.xdnd_copy);
            }
        }
    }

    fn start_file(&mut self, path: &std::path::Path) {
        let id = self.next_file_id;
        self.next_file_id += 1;
        match Outgoing::open(id, path) {
            Ok(file) => {
                self.sender.send(file.offer());
                self.outgoing.push(file);
            }
            Err(error) => self.show_toast(error, Instant::now()),
        }
    }

    fn pump_files(&mut self) {
        let mut failed = Vec::new();
        for file in &mut self.outgoing {
            if let Err(error) = file.pump(&self.sender) {
                file.cancel(&self.sender);
                failed.push(error);
            }
        }
        self.outgoing
            .retain(|file| !matches!(file.done, Some(Err(_))));
        for error in failed {
            self.show_toast(error, Instant::now());
        }
    }

    // -- clipboard -----------------------------------------------------------

    /// The viewer got focus: offer this machine's clipboard to the host (if
    /// it changed and is not a password manager's).
    fn clip_to_host_start(&mut self) {
        if self.args.view_only {
            return;
        }
        let ext = self.x.ext();
        if self.x.owns(ext.clipboard) {
            return;
        }
        self.clip_waiting_targets = true;
        let _ = self
            .x
            .request_selection(ext.clipboard, ext.targets, x11rb::CURRENT_TIME);
    }

    fn clip_received(&mut self, received: nirukit::clip::Received) {
        let ext = self.x.ext();
        let Some(data) = received.data else {
            self.clip_waiting_targets = false;
            self.clip_reading = None;
            return;
        };
        if received.target == ext.targets && self.clip_waiting_targets {
            self.clip_waiting_targets = false;
            let atoms: Vec<u32> = data
                .chunks_exact(4)
                .map(|chunk| u32::from_ne_bytes(chunk.try_into().unwrap()))
                .collect();
            let names: Vec<String> = atoms
                .iter()
                .map(|atom| {
                    self.x
                        .c
                        .get_atom_name(*atom)
                        .ok()
                        .and_then(|cookie| cookie.reply().ok())
                        .map(|reply| String::from_utf8_lossy(&reply.name).into_owned())
                        .unwrap_or_default()
                })
                .collect();
            if let Some((target, mime)) = clip_rules::choose(&names) {
                let atom = atoms[names.iter().position(|name| name == target).unwrap()];
                self.clip_reading = Some(mime);
                let _ = self
                    .x
                    .request_selection(ext.clipboard, atom, x11rb::CURRENT_TIME);
            }
            return;
        }
        let Some(mime) = self.clip_reading.take() else {
            return;
        };
        if data.is_empty() || data.len() > clip_rules::MAX_BYTES {
            return;
        }
        let digest = hash(&data);
        if digest == self.clip_last_hash {
            return;
        }
        self.clip_last_hash = digest;
        self.sender.send(proto::clip_frame(mime, &data));
    }

    fn clip_from_host(&mut self, mime: &str, data: Vec<u8>) {
        if !self.focused {
            return;
        }
        self.clip_last_hash = hash(&data);
        let ext = self.x.ext();
        let offer = if mime == clip_rules::MIME_PNG {
            nirukit::clip::Offer::png(&ext, data)
        } else {
            nirukit::clip::Offer::text(&ext, &String::from_utf8_lossy(&data))
        };
        let _ = self.x.own_selection(ext.clipboard, offer);
    }
}

fn hash(data: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    data.hash(&mut hasher);
    hasher.finish()
}

/// Merge overlapping or touching rectangles (few rectangles; simple).
pub fn merge_rects(mut rects: Vec<Rect>) -> Vec<Rect> {
    let mut merged = true;
    while merged && rects.len() > 1 {
        merged = false;
        'outer: for i in 0..rects.len() {
            for j in i + 1..rects.len() {
                let a = rects[i];
                let b = rects[j];
                let union = a.union(&b);
                if union.area() <= a.area() + b.area() {
                    rects[i] = union;
                    rects.swap_remove(j);
                    merged = true;
                    break 'outer;
                }
            }
        }
    }
    if rects.len() > 32 {
        let bounds = rects
            .iter()
            .fold(Rect::default(), |acc, rect| acc.union(rect));
        return vec![bounds];
    }
    rects
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rects_merge_when_cheaper() {
        let merged = merge_rects(vec![
            Rect::new(0, 0, 64, 64),
            Rect::new(64, 0, 64, 64),
            Rect::new(500, 500, 10, 10),
        ]);
        assert_eq!(merged.len(), 2);
        assert!(merged.contains(&Rect::new(0, 0, 128, 64)));
        let same = merge_rects(vec![Rect::new(0, 0, 10, 10), Rect::new(0, 0, 10, 10)]);
        assert_eq!(same, vec![Rect::new(0, 0, 10, 10)]);
    }
}
