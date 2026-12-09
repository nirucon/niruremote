//! `niruremote serve --stdio`: one protocol v2 session on the SSH channel's
//! stdin/stdout. Run by the client as a fixed remote command; never listens
//! on anything.
//!
//! Threads: the main loop (capture, encode, refine, cursor), a reader
//! (client frames; injects input directly), the link writer, and optional
//! audio and clipboard workers. The main loop sleeps in `poll` on the X
//! connection and an eventfd; its only deadlines are the next frame while
//! damage is pending, the refinement of regions that just went still, and
//! the dead-path watchdog. A still screen therefore costs nothing.

use crate::adapt::Controller;
use crate::capture::{Capture, X11Capture};
use crate::codec::{self, VideoEncoder};
use crate::convert::{Yuv420, bgrx_to_i420};
use crate::events;
use crate::inject::Injector;
use crate::link::{self, LinkSender};
use crate::proto::{
    self, Ack, CODEC_H264, Channel, CursorPos, Frame, HostStats, InputEvent, Refine, Status,
    VideoConfig, VideoFrame, Welcome, kind,
};
use crate::tiles::Tiles;
use crate::util::{now_secs, runtime_dir, sanitize};
use crate::wake::{self, Waker};
use crate::{agent, audio, clipboard, desktop, files, gate, lossless, session};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::Write;
use std::os::fd::FromRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub enum HostEvent {
    Ack(Ack, Instant),
    KeyRequest,
    Resize(u32, u32),
    Settings(proto::Settings),
    Closed(String),
    Signal,
}

/// A record of a served session, for `niruremote host sessions`, the bar
/// indicator and the privacy module.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HostSession {
    pub id: String,
    pub pid: u32,
    pub from: String,
    pub client: String,
    pub kind: String,
    pub protocol: String,
    pub started: u64,
    #[serde(default)]
    pub monitor: Option<String>,
    /// The own desktop (kind=desktop) this session shows, or for a
    /// detached desktop (pid 0) the desktop itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
    /// False only for a detached own desktop that waits for a client.
    #[serde(default = "yes")]
    pub attached: bool,
}

fn yes() -> bool {
    true
}

pub fn record_path(pid: u32) -> PathBuf {
    runtime_dir().join(format!("session-{pid}.json"))
}

fn idle_limit() -> Duration {
    let seconds = std::env::var("NIRUREMOTE_IDLE_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|seconds| (2..=600).contains(seconds))
        .unwrap_or(30);
    Duration::from_secs(seconds)
}

/// Keep the protocol stream clean: the link gets a private copy of the
/// original stdout, and fd 1 becomes stderr so that a stray print from a
/// library can never corrupt a frame.
fn take_stdio() -> Result<(File, File), String> {
    let out = unsafe { libc::dup(1) };
    if out < 0 {
        return Err(format!("dup: {}", std::io::Error::last_os_error()));
    }
    unsafe {
        libc::fcntl(out, libc::F_SETFD, libc::FD_CLOEXEC);
        libc::dup2(2, 1);
    }
    let input = unsafe { File::from_raw_fd(0) };
    let output = unsafe { File::from_raw_fd(out) };
    Ok((input, output))
}

fn send_error(output: &mut File, message: &str) {
    let _ = proto::write_frame(
        output,
        &Frame::new(Channel::Control, kind::ERROR, message.as_bytes().to_vec()),
    );
    let _ = output.flush();
}

pub fn serve_stdio() -> Result<(), String> {
    let (mut input, mut output) = take_stdio()?;
    let (min, max) =
        proto::read_client_preamble(&mut input).map_err(|error| format!("preamble: {error}"))?;
    let chosen = proto::negotiate(min, max).unwrap_or(0);
    output
        .write_all(&proto::host_preamble(chosen))
        .and_then(|_| output.flush())
        .map_err(|error| error.to_string())?;
    if chosen == 0 {
        return Err(format!(
            "client speaks protocol {min}..{max}, this host {}..{}",
            proto::VERSION_MIN,
            proto::VERSION_MAX
        ));
    }
    let hello = match proto::read_frame(&mut input) {
        Ok(Some(frame)) if frame.channel == Channel::Control && frame.kind == kind::HELLO => {
            frame.parse_json::<proto::Hello>()?
        }
        _ => return Err("the client did not say hello".into()),
    };
    if hello.mode.as_deref() == Some("files") {
        return files::serve_transfer(input, output, &hello);
    }
    match run_session(&mut input, &mut output, &hello) {
        Ok(()) => Ok(()),
        Err(SessionError::BeforeStart(message)) => {
            send_error(&mut output, &message);
            Err(message)
        }
        Err(SessionError::Ended(message)) => Err(message),
    }
}

enum SessionError {
    BeforeStart(String),
    Ended(String),
}

struct Display {
    display: String,
    auth: Option<String>,
    desktop: Option<desktop::Desktop>,
}

fn open_display(hello: &proto::Hello) -> Result<Display, String> {
    match hello.kind.as_str() {
        "desktop" => {
            let desktop = desktop::start_or_attach(hello.size)?;
            Ok(Display {
                display: desktop.display.clone(),
                auth: desktop.xauthority.clone(),
                desktop: Some(desktop),
            })
        }
        _ => {
            let found = session::discover();
            if found.session_type == "wayland" {
                return Err("the session is Wayland; NIRUREMOTE shares X11 sessions".into());
            }
            let display = found
                .display
                .filter(|_| found.session_type == "x11")
                .ok_or_else(|| "no active X11 desktop session on this machine".to_string())?;
            Ok(Display {
                display,
                auth: found.auth_file,
                desktop: None,
            })
        }
    }
}

/// The PipeWire runtime directory of an own desktop (None: the user's).
fn audio_dir(target: &Display) -> Option<&str> {
    target
        .desktop
        .as_ref()
        .and_then(|desktop| desktop.audio.as_ref())
        .and_then(|audio| audio.runtime_dir.as_deref())
}

fn run_session(
    input: &mut File,
    output: &mut File,
    hello: &proto::Hello,
) -> Result<(), SessionError> {
    let before = SessionError::BeforeStart;
    let target = open_display(hello).map_err(before)?;
    // Set before any thread exists.
    unsafe {
        std::env::set_var("DISPLAY", &target.display);
        if let Some(auth) = &target.auth {
            std::env::set_var("XAUTHORITY", auth);
        }
    }
    let mut capture =
        X11Capture::open(&target.display, hello.monitor.as_deref()).map_err(before)?;
    let (width, height) = capture.size();
    let mut controller = Controller::new(
        std::env::var("NIRUREMOTE_MAX_KBPS")
            .ok()
            .and_then(|value| value.parse::<u32>().ok())
            .map(|kbps| kbps * 1000)
            .unwrap_or(crate::adapt::MAX_BPS / 2),
        30,
    );
    let mut encoder = codec::new_encoder(
        (width + 1) & !1,
        (height + 1) & !1,
        controller.target_bps(),
        controller.fps(),
    )
    .map_err(before)?;
    let injector = Injector::open(&target.display, capture.origin()).map_err(before)?;

    let waker = Waker::new().map_err(before)?;
    let writer_output = output
        .try_clone()
        .map_err(|error| before(error.to_string()))?;
    let fail_waker = waker.clone();
    let (sender, writer) = link::spawn_writer(writer_output, move || fail_waker.wake());

    let session_id = format!("{}-{}", std::process::id(), now_secs());
    let locker = session::screen_locker();
    let welcome = Welcome {
        host_version: env!("CARGO_PKG_VERSION").into(),
        hostname: crate::util::hostname(),
        kind: if target.desktop.is_some() {
            "desktop".into()
        } else {
            "screen".into()
        },
        width,
        height,
        monitors: capture.monitors(),
        codec: "h264".into(),
        encoder: encoder.name(),
        audio: audio::available(),
        locker: locker.clone(),
        session_id: session_id.clone(),
        resizable: target
            .desktop
            .as_ref()
            .is_some_and(|desktop| desktop.resizable),
    };
    sender.send(Frame::json(Channel::Control, kind::WELCOME, &welcome));
    sender.send(Frame::new(
        Channel::Video,
        kind::VIDEO_CONFIG,
        VideoConfig {
            width,
            height,
            codec: CODEC_H264,
        }
        .encode(),
    ));

    // Record and announce the session.
    let from = agent::ssh_source();
    let record = HostSession {
        id: session_id.clone(),
        pid: std::process::id(),
        from: from.clone(),
        client: sanitize(&hello.client_name),
        kind: welcome.kind.clone(),
        protocol: "v2".into(),
        started: now_secs(),
        monitor: hello.monitor.clone(),
        desktop: target.desktop.as_ref().map(|desktop| desktop.id.clone()),
        size: Some(format!("{width}x{height}")),
        attached: true,
    };
    let _ = crate::util::ensure_private_dir(&runtime_dir());
    let _ = crate::util::write_json(&record_path(record.pid), &record);
    let who = if record.client.is_empty() {
        from.clone()
    } else {
        format!("{} ({from})", record.client)
    };
    agent::log_line(&format!("v2 session {session_id} started from {who}"));
    {
        let body = format!("Remote session started from {who}");
        std::thread::spawn(move || agent::notify(&body));
    }

    // An own desktop whose lock on detach could not be confirmed fails
    // closed: nothing of it is captured, shown or touched until the
    // account password has passed the gate.
    let mut first_id = 1;
    if let Some(desktop) = target
        .desktop
        .as_ref()
        .filter(|desktop| desktop.needs_gate())
    {
        agent::log_line(&format!(
            "v2 session {session_id}: desktop {} was not confirmed locked; password gate",
            desktop.id
        ));
        match gate::run(
            input,
            &sender,
            encoder.as_mut(),
            width,
            height,
            desktop,
            capture.connection(),
        ) {
            Ok(next) => {
                agent::log_line(&format!("v2 session {session_id}: password gate passed"));
                first_id = next;
            }
            Err(reason) => {
                sender.send(Frame::new(Channel::Control, kind::BYE, Vec::new()));
                sender.close();
                let _ = writer.join();
                desktop::detach(desktop);
                let _ = std::fs::remove_file(record_path(std::process::id()));
                agent::log_line(&format!(
                    "v2 session {session_id} from {who} ended: {reason}"
                ));
                agent::notify(&format!("Remote session from {who} ended"));
                return Err(SessionError::Ended(reason));
            }
        }
    }

    // Reader thread.
    let (events_tx, events_rx) = mpsc::channel::<HostEvent>();
    let last_rx = Arc::new(AtomicU64::new(0));
    let started = Instant::now();
    let focused = Arc::new(AtomicBool::new(false));
    let clip =
        clipboard::HostClipboard::start(&target.display, sender.clone(), Arc::clone(&focused));
    let audio_source: Arc<Mutex<Option<audio::Source>>> = Arc::new(Mutex::new(None));
    if hello.audio {
        *audio_source.lock().unwrap() =
            audio::Source::start(sender.clone(), audio_dir(&target)).ok();
    }
    {
        let mut input = input
            .try_clone()
            .map_err(|error| SessionError::Ended(error.to_string()))?;
        let sender = sender.clone();
        let waker = waker.clone();
        let events_tx = events_tx.clone();
        let last_rx = Arc::clone(&last_rx);
        let focused = Arc::clone(&focused);
        let clip = clip.clone();
        let mut injector = injector;
        std::thread::Builder::new()
            .name("reader".into())
            .spawn(move || {
                let mut files = files::Receiver::new(sender.clone(), who_for_files());
                let reason = loop {
                    let frame = match proto::read_frame(&mut input) {
                        Ok(Some(frame)) => frame,
                        Ok(None) => break "the viewer closed the connection".to_string(),
                        Err(error) => break format!("connection lost: {error}"),
                    };
                    last_rx.store(started.elapsed().as_millis() as u64, Ordering::Relaxed);
                    let event = match (frame.channel, frame.kind) {
                        (Channel::Input, _) => {
                            if let Ok(event) = InputEvent::from_frame(&frame) {
                                injector.apply(event);
                            }
                            None
                        }
                        (Channel::Control, kind::PING) => {
                            sender.send(Frame::new(Channel::Control, kind::PONG, frame.payload));
                            None
                        }
                        (Channel::Control, kind::BYE) => {
                            break "the viewer disconnected".to_string();
                        }
                        (Channel::Control, kind::FOCUS) => {
                            let on = frame.payload.first().copied().unwrap_or(0) != 0;
                            focused.store(on, Ordering::SeqCst);
                            if !on {
                                injector.apply(InputEvent::ReleaseAll);
                            }
                            if let Some(clip) = &clip {
                                clip.focus_changed(on);
                            }
                            None
                        }
                        (Channel::Control, kind::RESIZE) => {
                            let mut reader = proto::In::new(&frame.payload);
                            match (reader.u32(), reader.u32()) {
                                (Ok(w), Ok(h)) => Some(HostEvent::Resize(w, h)),
                                _ => None,
                            }
                        }
                        (Channel::Control, kind::SETTINGS) => {
                            frame.parse_json().ok().map(HostEvent::Settings)
                        }
                        (Channel::Video, kind::VIDEO_ACK) => Ack::decode(&frame.payload)
                            .ok()
                            .map(|ack| HostEvent::Ack(ack, Instant::now())),
                        (Channel::Video, kind::VIDEO_KEY_REQUEST) => Some(HostEvent::KeyRequest),
                        (Channel::Clipboard, kind::CLIP_DATA) => {
                            if let (Some(clip), Ok((mime, data))) =
                                (&clip, proto::parse_clip(&frame.payload))
                            {
                                clip.set(mime, data);
                            }
                            None
                        }
                        (Channel::Files, _) => {
                            files.handle(&frame);
                            None
                        }
                        _ => None,
                    };
                    if let Some(event) = event {
                        if events_tx.send(event).is_err() {
                            return;
                        }
                        waker.wake();
                    }
                };
                files.abort_all();
                drop(injector);
                let _ = events_tx.send(HostEvent::Closed(reason));
                waker.wake();
            })
            .map_err(|error| SessionError::Ended(error.to_string()))?;
    }
    {
        let (signal_tx, signal_rx) = mpsc::channel();
        if events::watch_signals(signal_tx).is_ok() {
            let events_tx = events_tx.clone();
            let waker = waker.clone();
            std::thread::spawn(move || {
                while signal_rx.recv().is_ok() {
                    let _ = events_tx.send(HostEvent::Signal);
                    waker.wake();
                }
            });
        }
    }
    drop(events_tx);

    let mut stream = Stream {
        capture: &mut capture,
        encoder: &mut encoder,
        controller: &mut controller,
        sender: &sender,
        picture: Yuv420::new(width, height),
        tiles: Tiles::new(width, height, Instant::now()),
        next_id: first_id,
        force_key: true,
        stats: Stats::default(),
        locker,
        last_locker_check: Instant::now(),
        refine_not_before: Instant::now(),
        cursor: None,
    };
    let result = stream.run(
        &events_rx,
        &waker,
        &last_rx,
        started,
        &target,
        &audio_source,
        hello,
    );

    // Tear down.
    drop(audio_source.lock().unwrap().take());
    if let Some(clip) = clip {
        clip.stop();
    }
    sender.send(Frame::new(Channel::Control, kind::BYE, Vec::new()));
    sender.close();
    let _ = writer.join();
    if let Some(desktop) = &target.desktop {
        desktop::detach(desktop);
    }
    let _ = std::fs::remove_file(record_path(std::process::id()));
    let reason = result
        .as_ref()
        .err()
        .cloned()
        .unwrap_or_else(|| "the viewer disconnected".into());
    agent::log_line(&format!(
        "v2 session {session_id} from {who} ended: {reason}"
    ));
    agent::notify(&format!("Remote session from {who} ended"));
    result.map_err(SessionError::Ended)
}

fn who_for_files() -> String {
    agent::ssh_source()
}

#[derive(Default)]
struct Stats {
    window_start: Option<Instant>,
    frames: u32,
    video_bytes: u64,
    refine_bytes: u64,
    encode_time: Duration,
    grab_time: Duration,
}

struct Stream<'a> {
    capture: &'a mut X11Capture,
    encoder: &'a mut Box<dyn VideoEncoder>,
    controller: &'a mut Controller,
    sender: &'a LinkSender,
    picture: Yuv420,
    tiles: Tiles,
    next_id: u32,
    force_key: bool,
    stats: Stats,
    locker: Option<String>,
    last_locker_check: Instant,
    /// Refinement is paced to the target bitrate: no refine before this.
    refine_not_before: Instant,
    cursor: Option<(i32, i32, bool)>,
}

impl Stream<'_> {
    #[allow(clippy::too_many_arguments)]
    fn run(
        &mut self,
        events_rx: &Receiver<HostEvent>,
        waker: &Waker,
        last_rx: &AtomicU64,
        started: Instant,
        target: &Display,
        audio_source: &Arc<Mutex<Option<audio::Source>>>,
        hello: &proto::Hello,
    ) -> Result<(), String> {
        let limit = idle_limit();
        let mut damage_pending = true;
        let mut pointer_pending = true;
        let mut shape_pending = true;
        let mut next_frame_at = Instant::now();
        let mut next_pointer_at = Instant::now();
        let mut next_stats_at: Option<Instant> = None;
        loop {
            if self.sender.failed() {
                return Err("the connection to the viewer broke".into());
            }
            let now = Instant::now();
            let events = self.capture.poll_events()?;
            damage_pending |= events.damage;
            pointer_pending |= events.pointer_moved;
            shape_pending |= events.cursor_shape;
            if events.screen_changed {
                self.reconfigure(hello.monitor.as_deref(), &target.display)?;
                damage_pending = true;
            }
            loop {
                match events_rx.try_recv() {
                    Ok(HostEvent::Ack(ack, at)) => self.controller.on_ack(
                        ack.id,
                        at.checked_sub(Duration::from_micros(ack.hold_us as u64))
                            .unwrap_or(at),
                    ),
                    Ok(HostEvent::KeyRequest) => {
                        self.force_key = true;
                        self.controller.reset_in_flight();
                    }
                    Ok(HostEvent::Resize(w, h)) => {
                        if let Some(desktop) = &target.desktop {
                            desktop::resize(desktop, w, h);
                        }
                    }
                    Ok(HostEvent::Settings(settings)) => {
                        if let Some(on) = settings.audio {
                            let mut source = audio_source.lock().unwrap();
                            if on && source.is_none() {
                                *source =
                                    audio::Source::start(self.sender.clone(), audio_dir(target))
                                        .ok();
                            } else if !on {
                                source.take();
                            }
                        }
                    }
                    Ok(HostEvent::Closed(reason)) => {
                        return if reason.contains("disconnected") || reason.contains("closed") {
                            Ok(())
                        } else {
                            Err(reason)
                        };
                    }
                    Ok(HostEvent::Signal) => return Err("stopped on this machine".into()),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                }
            }
            let idle = started
                .elapsed()
                .saturating_sub(Duration::from_millis(last_rx.load(Ordering::Relaxed)));
            if idle >= limit {
                return Err(format!(
                    "no traffic from the viewer for {} s; the connection was lost",
                    limit.as_secs()
                ));
            }

            if shape_pending {
                shape_pending = false;
                if let Some(shape) = self.capture.cursor_shape()? {
                    self.sender.send(Frame::new(
                        Channel::Cursor,
                        kind::CURSOR_SHAPE,
                        shape.encode(),
                    ));
                }
            }
            if pointer_pending && now >= next_pointer_at {
                pointer_pending = false;
                next_pointer_at = now + Duration::from_millis(16);
                let position = self.capture.pointer()?;
                if self.cursor != Some(position) {
                    self.cursor = Some(position);
                    let message = CursorPos {
                        x: position.0,
                        y: position.1,
                        visible: position.2,
                    };
                    self.sender.send(Frame::new(
                        Channel::Cursor,
                        kind::CURSOR_POS,
                        message.encode(),
                    ));
                }
            }

            if (damage_pending || self.force_key)
                && now >= next_frame_at
                && self.controller.can_send()
            {
                damage_pending = false;
                if self.send_frame(now)? {
                    next_frame_at = now + self.controller.frame_interval();
                    next_stats_at.get_or_insert(now + Duration::from_secs(1));
                }
            }
            if !damage_pending
                && now >= self.refine_not_before
                && self.tiles.next_refine_at().is_some_and(|at| at <= now)
            {
                // At most 100 ms worth of the target rate per round, so the
                // lossless pass never builds a queue that delays video and
                // input; the rest follows 100 ms later.
                let budget = (self.controller.target_bps() as u64 / 80).max(16_384);
                let mut sent = 0;
                while sent < budget && self.controller.can_send() {
                    match self.send_refine(now) {
                        Some(bytes) => sent += bytes as u64,
                        None => break,
                    }
                }
                if self.tiles.next_refine_at().is_some_and(|at| at <= now) {
                    self.refine_not_before = now + Duration::from_millis(100);
                }
                next_stats_at.get_or_insert(now + Duration::from_secs(1));
            }
            if next_stats_at.is_some_and(|at| now >= at) {
                next_stats_at = self.send_stats(now).then(|| now + Duration::from_secs(1));
            }

            // Events that arrived while we made requests are already queued
            // inside the connection: handle them before sleeping.
            let queued = self.capture.poll_events()?;
            damage_pending |= queued.damage;
            pointer_pending |= queued.pointer_moved;
            shape_pending |= queued.cursor_shape;
            if queued.screen_changed {
                self.reconfigure(hello.monitor.as_deref(), &target.display)?;
                damage_pending = true;
            }
            if shape_pending {
                continue;
            }

            let window_open = self.controller.in_flight_bytes() == 0
                || self.controller.in_flight_bytes() < self.controller.window_bytes();
            let watchdog = Instant::now() + limit.saturating_sub(idle);
            let deadline = wake::earliest(&[
                Some(watchdog),
                ((damage_pending || self.force_key) && window_open).then_some(next_frame_at),
                (!damage_pending && window_open)
                    .then(|| self.tiles.next_refine_at())
                    .flatten()
                    .map(|at| at.max(self.refine_not_before)),
                pointer_pending.then_some(next_pointer_at),
                next_stats_at,
            ]);
            wake::wait(&[self.capture.fd(), waker.fd()], deadline);
            waker.drain();
        }
    }

    /// Capture the damage, encode and send one frame. False when nothing
    /// in the streamed area changed.
    fn send_frame(&mut self, now: Instant) -> Result<bool, String> {
        let grab_start = Instant::now();
        let rects = self.capture.take_damage()?;
        if !rects.is_empty() {
            self.capture.grab(&rects)?;
        }
        self.stats.grab_time += grab_start.elapsed();
        let (width, height) = self.capture.size();
        for rect in &rects {
            self.tiles.damage(*rect, now);
        }
        if !self.tiles.has_video_dirty() && !self.force_key {
            return Ok(false);
        }
        let dirty = self.tiles.take_video_dirty();
        {
            let (frame, stride) = self.capture.frame();
            for rect in &dirty {
                bgrx_to_i420(frame, stride, width, height, *rect, &mut self.picture);
            }
        }
        self.check_locker(now);
        let encode_start = Instant::now();
        self.encoder
            .set_rate(self.controller.target_bps(), self.controller.fps());
        let encoded = self.encoder.encode(&self.picture, self.force_key)?;
        self.stats.encode_time += encode_start.elapsed();
        self.force_key = false;
        if encoded.data.is_empty() {
            return Ok(false);
        }
        let id = self.take_id();
        let frame = VideoFrame {
            id,
            flags: if encoded.key { proto::FRAME_KEY } else { 0 },
            captured_ms: crate::util::monotonic_ms(),
            dirty,
            data: encoded.data,
        };
        let payload = frame.encode();
        self.controller.on_sent(id, payload.len(), Instant::now());
        self.stats.frames += 1;
        self.stats.video_bytes += payload.len() as u64;
        self.sender
            .send(Frame::new(Channel::Video, kind::VIDEO_FRAME, payload));
        Ok(true)
    }

    /// Send one lossless patch; its size, or None when nothing is due.
    fn send_refine(&mut self, now: Instant) -> Option<usize> {
        let rects = self.tiles.take_refine(now, 8, 1);
        let rect = rects.first()?;
        let (frame, stride) = self.capture.frame();
        let data = lossless::encode(frame, stride, *rect);
        let id = self.take_id();
        let payload = Refine {
            id,
            rect: *rect,
            data,
        }
        .encode();
        self.controller
            .on_sent_refine(id, payload.len(), Instant::now());
        self.stats.refine_bytes += payload.len() as u64;
        let bytes = payload.len();
        self.sender
            .send(Frame::new(Channel::Video, kind::VIDEO_REFINE, payload));
        Some(bytes)
    }

    fn take_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        id
    }

    fn check_locker(&mut self, now: Instant) {
        if now.duration_since(self.last_locker_check) < Duration::from_secs(3) {
            return;
        }
        self.last_locker_check = now;
        let locker = session::screen_locker();
        if locker != self.locker {
            self.locker = locker.clone();
            self.sender.send(Frame::json(
                Channel::Control,
                kind::STATUS,
                &Status {
                    locker,
                    message: None,
                },
            ));
        }
    }

    /// Returns whether anything was sent in the last second (stats keep
    /// coming only while there is traffic).
    fn send_stats(&mut self, now: Instant) -> bool {
        let start = self
            .stats
            .window_start
            .unwrap_or(now - Duration::from_secs(1));
        let seconds = now.duration_since(start).as_secs_f32().max(0.25);
        let active = self.stats.frames > 0 || self.stats.refine_bytes > 0;
        let snapshot = self.controller.snapshot();
        let stats = HostStats {
            fps: self.stats.frames as f32 / seconds,
            kbps: (self.stats.video_bytes as f32 * 8.0 / 1000.0 / seconds) as u32,
            target_kbps: snapshot.target_bps / 1000,
            encoder: self.encoder.name(),
            encode_ms: if self.stats.frames > 0 {
                self.stats.encode_time.as_secs_f32() * 1000.0 / self.stats.frames as f32
            } else {
                0.0
            },
            refine_kbps: (self.stats.refine_bytes as f32 * 8.0 / 1000.0 / seconds) as u32,
        };
        if let Some(path) = std::env::var_os("NIRUREMOTE_TRACE_FILE") {
            use std::io::Write as _;
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                let _ = writeln!(
                    file,
                    "fps={:.1} kbps={} refine_kbps={} target_kbps={} encode_ms={:.1} grab_ms={:.1} base_rtt_ms={} in_flight={} window={}",
                    stats.fps,
                    stats.kbps,
                    stats.refine_kbps,
                    stats.target_kbps,
                    stats.encode_ms,
                    self.stats.grab_time.as_secs_f32() * 1000.0 / self.stats.frames.max(1) as f32,
                    self.controller.base_rtt().map_or(0, |rtt| rtt.as_millis()),
                    self.controller.in_flight_bytes(),
                    self.controller.window_bytes()
                );
            }
        }
        self.sender
            .send(Frame::json(Channel::Stats, kind::STATS, &stats));
        self.stats = Stats {
            window_start: Some(now),
            ..Stats::default()
        };
        active
    }

    fn reconfigure(&mut self, monitor: Option<&str>, display: &str) -> Result<(), String> {
        let capture = X11Capture::open(display, monitor)?;
        *self.capture = capture;
        let (width, height) = self.capture.size();
        *self.encoder = codec::new_encoder(
            (width + 1) & !1,
            (height + 1) & !1,
            self.controller.target_bps(),
            self.controller.fps(),
        )?;
        self.picture = Yuv420::new(width, height);
        self.tiles = Tiles::new(width, height, Instant::now());
        self.force_key = true;
        self.controller.reset_in_flight();
        self.sender.discard(Channel::Video);
        self.sender.send(Frame::new(
            Channel::Video,
            kind::VIDEO_CONFIG,
            VideoConfig {
                width,
                height,
                codec: CODEC_H264,
            }
            .encode(),
        ));
        Ok(())
    }
}

/// Live v2 sessions on this machine; stale records are removed.
pub fn host_sessions() -> Vec<HostSession> {
    let mut sessions = Vec::new();
    let Ok(entries) = std::fs::read_dir(runtime_dir()) else {
        return sessions;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_record = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("session-") && name.ends_with(".json"));
        if !is_record {
            continue;
        }
        let Some(value) = crate::util::read_json::<serde_json::Value>(&path) else {
            continue;
        };
        if let Ok(session) = serde_json::from_value::<HostSession>(value.clone()) {
            if crate::util::process_matches(session.pid, "niruremote") {
                sessions.push(session);
            } else {
                let _ = std::fs::remove_file(&path);
            }
        } else if let Ok(old) = serde_json::from_value::<agent::SessionRecord>(value) {
            // A 0.2-style x11vnc session.
            if crate::util::process_matches(old.pid, "niruremote") {
                sessions.push(HostSession {
                    id: format!("{}-{}", old.pid, old.started_at),
                    pid: old.pid,
                    from: old.from,
                    client: String::new(),
                    kind: "screen".into(),
                    protocol: "vnc".into(),
                    started: old.started_at,
                    monitor: None,
                    desktop: None,
                    size: None,
                    attached: true,
                });
            }
        }
    }
    // Own desktops without a client right now (they keep running, like
    // tmux); attached ones are already listed through their session.
    for desktop in crate::desktop::list().unwrap_or_default() {
        if sessions
            .iter()
            .any(|session| session.desktop.as_deref() == Some(desktop.id.as_str()))
        {
            continue;
        }
        sessions.push(HostSession {
            id: format!("desktop-{}", sanitize(&desktop.id)),
            pid: 0,
            from: String::new(),
            client: String::new(),
            kind: "desktop".into(),
            protocol: "v2".into(),
            started: desktop
                .started
                .as_str()
                .and_then(crate::util::parse_rfc3339)
                .or_else(|| desktop.started.as_u64())
                .unwrap_or(0),
            monitor: None,
            desktop: Some(sanitize(&desktop.id)),
            size: Some(sanitize(&desktop.size)),
            attached: desktop.attached,
        });
    }
    sessions.sort_by_key(|session| session.started);
    sessions
}

/// `niruremote host disconnect ID|all`. Ends client connections; an own
/// desktop keeps running detached (stop it with `niruremote-desktop stop`).
pub fn host_disconnect(which: &str) -> Result<usize, String> {
    let sessions = host_sessions();
    let chosen: Vec<&HostSession> = sessions
        .iter()
        .filter(|session| session.pid != 0)
        .filter(|session| which == "all" || session.id == which || session.pid.to_string() == which)
        .collect();
    if chosen.is_empty() {
        return Err(format!("no connected host session {}", sanitize(which)));
    }
    for session in &chosen {
        unsafe {
            libc::kill(session.pid as i32, libc::SIGTERM);
        }
    }
    Ok(chosen.len())
}
