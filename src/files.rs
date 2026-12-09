//! File transfer to the host: drag and drop onto the viewer, or
//! `niruremote send TARGET FILE...`. Files land in
//! `~/Downloads/niruremote/` on the host, written as `NAME.part` and renamed
//! when complete; the person at the host gets a notification. A cancelled
//! or broken transfer leaves no partial file behind.
//!
//! The sender keeps at most [`WINDOW`] bytes unacknowledged, so a transfer
//! never queues so much data ahead of key presses that input lags.

use crate::link::{self, LinkSender};
use crate::proto::{self, Channel, FileOffer, FileResult, Frame, In, kind};
use crate::util::{home_dir, human_size, sanitize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub const WINDOW: u64 = 512 * 1024;
const PROGRESS_EVERY: u64 = 128 * 1024;

pub fn target_dir() -> PathBuf {
    let downloads = std::env::var_os("XDG_DOWNLOAD_DIR")
        .map(PathBuf::from)
        .or_else(user_dirs_download)
        .unwrap_or_else(|| home_dir().join("Downloads"));
    downloads.join("niruremote")
}

/// XDG_DOWNLOAD_DIR from `~/.config/user-dirs.dirs` (a localized name).
fn user_dirs_download() -> Option<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home_dir().join(".config"));
    let text = std::fs::read_to_string(config.join("user-dirs.dirs")).ok()?;
    parse_user_dirs(&text, &home_dir())
}

fn parse_user_dirs(text: &str, home: &std::path::Path) -> Option<PathBuf> {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("XDG_DOWNLOAD_DIR="))?;
    let value = line["XDG_DOWNLOAD_DIR=".len()..].trim_matches('"');
    let path = if let Some(rest) = value.strip_prefix("$HOME") {
        home.join(rest.trim_start_matches('/'))
    } else {
        PathBuf::from(value)
    };
    // Never the home directory itself, and only absolute paths.
    (path.is_absolute() && path != home).then_some(path)
}

/// A file name from the other side, made safe: the last path component,
/// no control characters, no leading dots, never empty.
pub fn safe_name(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = last
        .chars()
        .filter(|character| !character.is_control())
        .collect::<String>()
        .trim()
        .trim_start_matches('.')
        .to_string();
    let cleaned: String = cleaned.chars().take(200).collect();
    if cleaned.is_empty() {
        "file".into()
    } else {
        cleaned
    }
}

/// `name`, or `name (2)`, `name (3)`... that does not exist in `dir`.
pub fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() && !dir.join(format!("{name}.part")).exists() {
        return candidate;
    }
    let (stem, extension) = match name.rfind('.') {
        Some(dot) if dot > 0 => (&name[..dot], &name[dot..]),
        _ => (name, ""),
    };
    for number in 2..10_000 {
        let candidate = dir.join(format!("{stem} ({number}){extension}"));
        let part = dir.join(format!("{stem} ({number}){extension}.part"));
        if !candidate.exists() && !part.exists() {
            return candidate;
        }
    }
    dir.join(format!("{stem}-{}{extension}", crate::util::now_secs()))
}

fn free_bytes(dir: &Path) -> Option<u64> {
    let path = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()).ok()?;
    let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut stats) } != 0 {
        return None;
    }
    Some(stats.f_bavail as u64 * stats.f_frsize as u64)
}

struct Incoming {
    name: String,
    size: u64,
    received: u64,
    last_progress: u64,
    final_path: PathBuf,
    part_path: PathBuf,
    file: File,
}

/// Host side of transfers.
pub struct Receiver {
    sender: LinkSender,
    from: String,
    incoming: HashMap<u32, Incoming>,
}

impl Receiver {
    pub fn new(sender: LinkSender, from: String) -> Receiver {
        Receiver {
            sender,
            from,
            incoming: HashMap::new(),
        }
    }

    fn result(&self, id: u32, outcome: Result<String, String>) {
        let result = match outcome {
            Ok(path) => FileResult {
                id,
                ok: true,
                path: Some(path),
                error: None,
            },
            Err(error) => FileResult {
                id,
                ok: false,
                path: None,
                error: Some(error),
            },
        };
        self.sender
            .send(Frame::json(Channel::Files, kind::FILE_RESULT, &result));
    }

    pub fn handle(&mut self, frame: &Frame) {
        match frame.kind {
            kind::FILE_OFFER => {
                let Ok(offer) = frame.parse_json::<FileOffer>() else {
                    return;
                };
                match self.accept(&offer) {
                    Ok(incoming) => {
                        self.incoming.insert(offer.id, incoming);
                        self.sender
                            .send(proto::file_id_frame(kind::FILE_PROGRESS, offer.id, 0));
                    }
                    Err(error) => self.result(offer.id, Err(error)),
                }
            }
            kind::FILE_CHUNK => {
                let mut input = In::new(&frame.payload);
                let Ok(id) = input.u32() else {
                    return;
                };
                let data = input.rest();
                let failed = match self.incoming.get_mut(&id) {
                    None => return,
                    Some(incoming) => {
                        incoming.received += data.len() as u64;
                        if incoming.received > incoming.size {
                            Some("more data than announced".to_string())
                        } else if let Err(error) = incoming.file.write_all(data) {
                            Some(format!("write failed: {error}"))
                        } else {
                            if incoming.received - incoming.last_progress >= PROGRESS_EVERY {
                                incoming.last_progress = incoming.received;
                                self.sender.send(proto::file_id_frame(
                                    kind::FILE_PROGRESS,
                                    id,
                                    incoming.received,
                                ));
                            }
                            None
                        }
                    }
                };
                if let Some(error) = failed {
                    self.drop_incoming(id);
                    self.result(id, Err(error));
                }
            }
            kind::FILE_END => {
                let mut input = In::new(&frame.payload);
                let Ok(id) = input.u32() else {
                    return;
                };
                let Some(incoming) = self.incoming.remove(&id) else {
                    return;
                };
                let outcome = self.finish(incoming);
                self.result(id, outcome);
            }
            kind::FILE_CANCEL => {
                let mut input = In::new(&frame.payload);
                if let Ok(id) = input.u32() {
                    if self.drop_incoming(id) {
                        self.result(id, Err("cancelled".into()));
                    }
                }
            }
            _ => {}
        }
    }

    fn accept(&self, offer: &FileOffer) -> Result<Incoming, String> {
        let dir = target_dir();
        fs::create_dir_all(&dir).map_err(|error| format!("{}: {error}", dir.display()))?;
        if let Some(free) = free_bytes(&dir) {
            if free < offer.size.saturating_add(64 * 1024 * 1024) {
                return Err(format!(
                    "not enough space on the host ({} free, {} needed)",
                    human_size(free),
                    human_size(offer.size)
                ));
            }
        }
        let name = safe_name(&offer.name);
        let final_path = unique_path(&dir, &name);
        let part_path = PathBuf::from(format!("{}.part", final_path.display()));
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&part_path)
            .map_err(|error| format!("{}: {error}", part_path.display()))?;
        Ok(Incoming {
            name,
            size: offer.size,
            received: 0,
            last_progress: 0,
            final_path,
            part_path,
            file,
        })
    }

    fn finish(&self, mut incoming: Incoming) -> Result<String, String> {
        if incoming.received != incoming.size {
            let _ = fs::remove_file(&incoming.part_path);
            return Err(format!(
                "incomplete: {} of {}",
                human_size(incoming.received),
                human_size(incoming.size)
            ));
        }
        incoming
            .file
            .flush()
            .and_then(|_| incoming.file.sync_all())
            .map_err(|error| error.to_string())?;
        fs::rename(&incoming.part_path, &incoming.final_path).map_err(|error| error.to_string())?;
        let shown = incoming
            .final_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or(incoming.name.clone());
        let body = format!(
            "Received {} ({}) from {} in Downloads/niruremote",
            sanitize(&shown),
            human_size(incoming.size),
            self.from
        );
        std::thread::spawn(move || crate::agent::notify(&body));
        Ok(incoming.final_path.display().to_string())
    }

    fn drop_incoming(&mut self, id: u32) -> bool {
        match self.incoming.remove(&id) {
            Some(incoming) => {
                drop(incoming.file);
                let _ = fs::remove_file(&incoming.part_path);
                true
            }
            None => false,
        }
    }

    /// The connection ended: remove partial files.
    pub fn abort_all(&mut self) {
        let ids: Vec<u32> = self.incoming.keys().copied().collect();
        for id in ids {
            self.drop_incoming(id);
        }
    }
}

/// `serve --stdio` in files mode (`niruremote send`): no screen at all.
pub fn serve_transfer(mut input: File, output: File, _hello: &proto::Hello) -> Result<(), String> {
    let (sender, writer) = link::spawn_writer(output, || {});
    sender.send(Frame::json(
        Channel::Control,
        kind::WELCOME,
        &proto::Welcome {
            host_version: env!("CARGO_PKG_VERSION").into(),
            hostname: crate::util::hostname(),
            kind: "files".into(),
            ..Default::default()
        },
    ));
    let mut receiver = Receiver::new(sender.clone(), crate::agent::ssh_source());
    while let Ok(Some(frame)) = proto::read_frame(&mut input) {
        match (frame.channel, frame.kind) {
            (Channel::Files, _) => receiver.handle(&frame),
            (Channel::Control, kind::PING) => {
                sender.send(Frame::new(Channel::Control, kind::PONG, frame.payload));
            }
            (Channel::Control, kind::BYE) => break,
            _ => {}
        }
    }
    receiver.abort_all();
    sender.close();
    let _ = writer.join();
    Ok(())
}

/// Client side: one outgoing file.
pub struct Outgoing {
    pub id: u32,
    pub name: String,
    pub size: u64,
    pub sent: u64,
    pub acked: u64,
    file: File,
    pub done: Option<Result<String, String>>,
}

impl Outgoing {
    pub fn open(id: u32, path: &Path) -> Result<Outgoing, String> {
        let file = File::open(path).map_err(|error| format!("{}: {error}", path.display()))?;
        let metadata = file.metadata().map_err(|error| error.to_string())?;
        if !metadata.is_file() {
            return Err(format!("{} is not a regular file", path.display()));
        }
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into());
        Ok(Outgoing {
            id,
            name,
            size: metadata.len(),
            sent: 0,
            acked: 0,
            file,
            done: None,
        })
    }

    pub fn offer(&self) -> Frame {
        Frame::json(
            Channel::Files,
            kind::FILE_OFFER,
            &FileOffer {
                id: self.id,
                name: self.name.clone(),
                size: self.size,
            },
        )
    }

    /// Queue chunks while the window allows. Returns false when all data
    /// has been queued (the end marker included).
    pub fn pump(&mut self, sender: &LinkSender) -> Result<bool, String> {
        if self.done.is_some() {
            return Ok(false);
        }
        let mut buffer = vec![0u8; proto::FILE_CHUNK];
        while self.sent < self.size && self.sent - self.acked < WINDOW {
            let want = ((self.size - self.sent) as usize).min(buffer.len());
            self.file
                .read_exact(&mut buffer[..want])
                .map_err(|error| format!("read {}: {error}", self.name))?;
            sender.send(proto::file_chunk(self.id, &buffer[..want]));
            self.sent += want as u64;
        }
        if self.sent >= self.size {
            if self.sent == self.size {
                sender.send(proto::file_id_frame(kind::FILE_END, self.id, self.size));
                self.sent += 1; // marks "end sent"
            }
            return Ok(false);
        }
        Ok(true)
    }

    pub fn cancel(&mut self, sender: &LinkSender) {
        if self.done.is_none() {
            sender.send(proto::file_id_frame(kind::FILE_CANCEL, self.id, 0));
            self.done = Some(Err("cancelled".into()));
        }
    }

    pub fn progress(&self) -> f32 {
        if self.size == 0 {
            1.0
        } else {
            self.acked as f32 / self.size as f32
        }
    }
}

/// Parse FILE_PROGRESS (id, bytes).
pub fn parse_progress(payload: &[u8]) -> Option<(u32, u64)> {
    let mut input = In::new(payload);
    Some((input.u32().ok()?, input.u64().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_download_dir_from_user_dirs() {
        let home = std::path::Path::new("/home/u");
        let text =
            "# comment\nXDG_DESKTOP_DIR=\"$HOME/Desktop\"\nXDG_DOWNLOAD_DIR=\"$HOME/Hämtningar\"\n";
        assert_eq!(
            parse_user_dirs(text, home),
            Some(PathBuf::from("/home/u/Hämtningar"))
        );
        assert_eq!(parse_user_dirs("XDG_DOWNLOAD_DIR=\"$HOME/\"", home), None);
        assert_eq!(parse_user_dirs("XDG_DOWNLOAD_DIR=\"rel\"", home), None);
        assert_eq!(parse_user_dirs("", home), None);
    }

    #[test]
    fn hostile_names_are_made_safe() {
        assert_eq!(safe_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_name("C:\\Users\\x\\report.pdf"), "report.pdf");
        assert_eq!(safe_name(".bashrc"), "bashrc");
        assert_eq!(safe_name("a\nb\u{1b}[31m.txt"), "ab[31m.txt");
        assert_eq!(safe_name(""), "file");
        assert_eq!(safe_name("/"), "file");
        assert_eq!(safe_name(".."), "file");
    }

    #[test]
    fn unique_names_do_not_overwrite() {
        let dir = std::env::temp_dir().join(format!("niruremote-files-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.txt"), b"x").unwrap();
        fs::write(dir.join("a (2).txt.part"), b"x").unwrap();
        assert_eq!(unique_path(&dir, "a.txt"), dir.join("a (3).txt"));
        assert_eq!(unique_path(&dir, "b"), dir.join("b"));
        fs::write(dir.join("b"), b"x").unwrap();
        assert_eq!(unique_path(&dir, "b"), dir.join("b (2)"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn transfer_round_trip_and_cancel() {
        let home = std::env::temp_dir().join(format!("niruremote-recv-{}", std::process::id()));
        fs::create_dir_all(&home).unwrap();
        unsafe {
            std::env::set_var("XDG_DOWNLOAD_DIR", &home);
            std::env::set_var("NIRUREMOTE_NOTIFY", "off");
        }
        let source = home.join("source.bin");
        let data: Vec<u8> = (0..300_000u32).map(|value| (value % 251) as u8).collect();
        fs::write(&source, &data).unwrap();

        // Host side writes its answers into a buffer.
        let (to_client, _writer) = link::spawn_writer(Vec::<u8>::new(), || {});
        let mut receiver = Receiver::new(to_client, "test".into());
        // Client side queues frames into another buffer we replay.
        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        struct Tap(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl Write for Tap {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (to_host, writer) = link::spawn_writer(Tap(captured.clone()), || {});
        let mut outgoing = Outgoing::open(7, &source).unwrap();
        to_host.send(outgoing.offer());
        while outgoing.pump(&to_host).unwrap() {
            outgoing.acked = outgoing.sent; // pretend the host acknowledged
        }
        to_host.close();
        writer.join().unwrap();
        let bytes = captured.lock().unwrap().clone();
        let mut reader = std::io::Cursor::new(bytes);
        while let Some(frame) = proto::read_frame(&mut reader).unwrap() {
            receiver.handle(&frame);
        }
        let written = fs::read(target_dir().join("source.bin")).unwrap();
        assert_eq!(written, data);

        // A cancelled transfer leaves nothing behind.
        receiver.handle(&Frame::json(
            Channel::Files,
            kind::FILE_OFFER,
            &FileOffer {
                id: 8,
                name: "half.bin".into(),
                size: 10,
            },
        ));
        receiver.handle(&proto::file_chunk(8, b"12345"));
        assert!(target_dir().join("half.bin.part").exists());
        receiver.handle(&proto::file_id_frame(kind::FILE_CANCEL, 8, 0));
        assert!(!target_dir().join("half.bin.part").exists());
        assert!(!target_dir().join("half.bin").exists());
        fs::remove_dir_all(&home).unwrap();
    }
}
