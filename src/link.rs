//! The send side of a protocol v2 link: one writer thread, per-priority
//! queues, and byte counters. Producers never block on the network; the
//! writer always sends the most urgent queued frame next, so a key press
//! never waits behind queued video or file chunks (only behind the one frame
//! already on the wire).

use crate::proto::{Channel, Frame, PRIORITIES};
use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

#[derive(Default)]
struct Queues {
    queues: [VecDeque<Frame>; PRIORITIES],
    queued_bytes: [usize; PRIORITIES],
    closed: bool,
}

type SentHook = Box<dyn Fn(&Frame) + Send>;

struct Shared {
    state: Mutex<Queues>,
    ready: Condvar,
    sent_bytes: AtomicU64,
    failed: AtomicBool,
    /// Called after each frame of a watched channel left our buffers.
    on_sent: Mutex<Option<SentHook>>,
}

#[derive(Clone)]
pub struct LinkSender {
    shared: Arc<Shared>,
}

impl LinkSender {
    /// Queue a frame. Returns false once the link has failed or closed.
    pub fn send(&self, frame: Frame) -> bool {
        if self.shared.failed.load(Ordering::Relaxed) {
            return false;
        }
        let priority = frame.channel.priority();
        let mut state = self.shared.state.lock().unwrap();
        if state.closed {
            return false;
        }
        state.queued_bytes[priority] += frame.wire_len();
        state.queues[priority].push_back(frame);
        drop(state);
        self.shared.ready.notify_one();
        true
    }

    /// Bytes waiting in our own queue for this channel's priority.
    pub fn queued_bytes(&self, channel: Channel) -> usize {
        self.shared.state.lock().unwrap().queued_bytes[channel.priority()]
    }

    /// Drop queued frames of one channel (for example stale video after a
    /// resize). Frames already on the wire are not affected.
    pub fn discard(&self, channel: Channel) {
        let priority = channel.priority();
        let mut state = self.shared.state.lock().unwrap();
        state.queues[priority].retain(|frame| frame.channel != channel);
        state.queued_bytes[priority] = state.queues[priority].iter().map(Frame::wire_len).sum();
    }

    pub fn sent_bytes(&self) -> u64 {
        self.shared.sent_bytes.load(Ordering::Relaxed)
    }

    pub fn failed(&self) -> bool {
        self.shared.failed.load(Ordering::Relaxed)
    }

    pub fn set_on_sent(&self, callback: Box<dyn Fn(&Frame) + Send>) {
        *self.shared.on_sent.lock().unwrap() = Some(callback);
    }

    /// Send what is queued, then stop the writer.
    pub fn close(&self) {
        self.shared.state.lock().unwrap().closed = true;
        self.shared.ready.notify_all();
    }
}

/// Start the writer thread. `on_fail` runs once if a write fails (the other
/// side went away).
pub fn spawn_writer<W: Write + Send + 'static>(
    mut writer: W,
    on_fail: impl FnOnce() + Send + 'static,
) -> (LinkSender, JoinHandle<()>) {
    let shared = Arc::new(Shared {
        state: Mutex::new(Queues::default()),
        ready: Condvar::new(),
        sent_bytes: AtomicU64::new(0),
        failed: AtomicBool::new(false),
        on_sent: Mutex::new(None),
    });
    let sender = LinkSender {
        shared: Arc::clone(&shared),
    };
    let handle = std::thread::Builder::new()
        .name("link-writer".into())
        .spawn(move || {
            let mut buffer: Vec<u8> = Vec::with_capacity(256 * 1024);
            let mut on_fail = Some(on_fail);
            loop {
                let mut batch: Vec<Frame> = Vec::new();
                {
                    let mut state = shared.state.lock().unwrap();
                    loop {
                        if state.queues.iter().any(|queue| !queue.is_empty()) {
                            break;
                        }
                        if state.closed {
                            let _ = writer.flush();
                            return;
                        }
                        state = shared.ready.wait(state).unwrap();
                    }
                    // Take the most urgent frame; small urgent frames that
                    // follow it go in the same write.
                    let mut budget = 64 * 1024usize;
                    for priority in 0..PRIORITIES {
                        while let Some(frame) = state.queues[priority].front() {
                            if !batch.is_empty() && frame.wire_len() > budget {
                                break;
                            }
                            let frame = state.queues[priority].pop_front().unwrap();
                            state.queued_bytes[priority] -= frame.wire_len();
                            budget = budget.saturating_sub(frame.wire_len());
                            batch.push(frame);
                            if budget == 0 {
                                break;
                            }
                        }
                        if !batch.is_empty() && priority >= 1 {
                            break;
                        }
                    }
                }
                buffer.clear();
                for frame in &batch {
                    frame.encode_into(&mut buffer);
                }
                let result = writer.write_all(&buffer).and_then(|_| writer.flush());
                if result.is_err() {
                    shared.failed.store(true, Ordering::SeqCst);
                    shared.state.lock().unwrap().closed = true;
                    if let Some(on_fail) = on_fail.take() {
                        on_fail();
                    }
                    return;
                }
                shared
                    .sent_bytes
                    .fetch_add(buffer.len() as u64, Ordering::Relaxed);
                if let Some(callback) = shared.on_sent.lock().unwrap().as_ref() {
                    for frame in &batch {
                        callback(frame);
                    }
                }
            }
        })
        .expect("writer thread");
    (sender, handle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{kind, read_frame};
    use std::io::Cursor;
    use std::sync::mpsc;

    /// A writer that blocks until the test lets it go, to observe ordering.
    struct Gate {
        out: Arc<Mutex<Vec<u8>>>,
        go: mpsc::Receiver<()>,
    }
    impl Write for Gate {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            let _ = self.go.recv();
            self.out.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn urgent_frames_overtake_queued_bulk() {
        let out = Arc::new(Mutex::new(Vec::new()));
        let (go_tx, go_rx) = mpsc::channel();
        let (sender, handle) = spawn_writer(
            Gate {
                out: Arc::clone(&out),
                go: go_rx,
            },
            || {},
        );
        // The first video frame gets picked up and blocks in write().
        sender.send(Frame::new(
            Channel::Video,
            kind::VIDEO_FRAME,
            vec![1; 70_000],
        ));
        std::thread::sleep(std::time::Duration::from_millis(50));
        for _ in 0..3 {
            sender.send(Frame::new(
                Channel::Files,
                kind::FILE_CHUNK,
                vec![2; 70_000],
            ));
        }
        sender.send(Frame::new(
            Channel::Video,
            kind::VIDEO_FRAME,
            vec![3; 70_000],
        ));
        sender.send(Frame::new(Channel::Input, kind::KEY, vec![38, 1]));
        assert!(sender.queued_bytes(Channel::Files) > 200_000);
        sender.close();
        for _ in 0..64 {
            let _ = go_tx.send(());
        }
        drop(go_tx);
        handle.join().unwrap();
        let bytes = out.lock().unwrap().clone();
        let mut reader = Cursor::new(bytes);
        let mut order = Vec::new();
        while let Some(frame) = read_frame(&mut reader).unwrap() {
            order.push(frame.channel);
        }
        assert_eq!(
            order,
            vec![
                Channel::Video,
                Channel::Input,
                Channel::Video,
                Channel::Files,
                Channel::Files,
                Channel::Files
            ]
        );
    }

    #[test]
    fn failure_is_reported_once() {
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (tx, rx) = mpsc::channel();
        let (sender, handle) = spawn_writer(Broken, move || {
            let _ = tx.send(());
        });
        sender.send(Frame::new(Channel::Control, kind::PING, vec![0; 8]));
        handle.join().unwrap();
        assert!(rx.try_recv().is_ok());
        assert!(sender.failed());
        assert!(!sender.send(Frame::new(Channel::Control, kind::PING, vec![0; 8])));
    }
}
